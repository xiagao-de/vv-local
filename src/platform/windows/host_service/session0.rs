//! Windows Session 0 dual-process runtime base:
//! - Opt-in gate (`%ProgramData%\Farwing\host\session0-core`)
//! - Lock-free `WTSSESSION_CHANGE` event bridge from SCM into service supervisors
//! - Anonymous shared-memory ring buffer + auto-reset wake Event (`DuplicateHandle`-only)
//! - Strict SDDL (`SYSTEM` + Service SID) control pipe helpers
//! - Session 0 `host-core` (`LocalService` + Service SID) entry point

use super::{
    install,
    pipe::{Handle, Pipe},
    process, vault,
};
use crate::features::host::session0::{
    protocol::{
        AgentToCore, CoreToAgent, ServiceToCore, SessionChangeReason, decode_message,
        encode_message,
    },
    ring_buffer::{
        RawRingReader, RawRingWriter, ReadOutcome, RingFrameRef, RingStats, WriteOutcome,
        init_memory, required_total_bytes,
    },
};
use anyhow::{Context, Result, ensure};
use crossbeam_queue::ArrayQueue;
use std::ptr::NonNull;
use std::sync::{
    LazyLock, OnceLock,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;
use windows::{
    Win32::{
        Foundation::*,
        System::{Memory::*, Threading::*},
    },
    core::PCWSTR,
};

/// Whether the experimental Session 0 dual-process architecture is enabled on this host.
/// Default is `false` until Phase 5 cutover so existing behavior stays 100% intact.
#[allow(dead_code)]
pub(crate) fn enabled() -> bool {
    vault::root()
        .map(|root| root.join("session0-core").is_file())
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// SCM `SERVICE_CONTROL_SESSIONCHANGE` (`WTSSESSION_CHANGE`) event bridge
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SessionEvent {
    pub sequence: u64,
    pub session_id: u32,
    pub reason: SessionChangeReason,
}

struct SessionEventHub {
    seq: AtomicU64,
    queue: ArrayQueue<SessionEvent>,
    wake_event: Handle,
}

// `wake_event` is an OS event handle signaled/waited from multiple threads.
unsafe impl Sync for SessionEventHub {}
unsafe impl Send for SessionEventHub {}

static SESSION_EVENTS: OnceLock<SessionEventHub> = OnceLock::new();

fn event_hub() -> Option<&'static SessionEventHub> {
    if let Some(hub) = SESSION_EVENTS.get() {
        return Some(hub);
    }
    let event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }.ok()?;
    let _ = SESSION_EVENTS.set(SessionEventHub {
        seq: AtomicU64::new(0),
        queue: ArrayQueue::new(64),
        wake_event: Handle(event),
    });
    SESSION_EVENTS.get()
}

/// Called from the SCM `RegisterServiceCtrlHandlerExW` callback on
/// `SERVICE_CONTROL_SESSIONCHANGE`. Must never block or take a contended mutex.
pub(crate) fn notify_session_change(wts_event: u32, session_id: u32) {
    crate::platform::windows::desktop_state::invalidate_active_session_cache();
    if let Some(hub) = event_hub() {
        let sequence = hub.seq.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = hub.queue.force_push(SessionEvent {
            sequence,
            session_id,
            reason: SessionChangeReason::from_wts_event(wts_event),
        });
        unsafe {
            let _ = SetEvent(hub.wake_event.0);
        }
    }
}

/// Wait up to `timeout` for a `WTSSESSION_CHANGE` notification (returns `true` if signaled).
pub(crate) fn wait_session_change(timeout: Duration) -> bool {
    let Some(hub) = event_hub() else {
        std::thread::sleep(timeout);
        return false;
    };
    if !hub.queue.is_empty() {
        return true;
    }
    let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
    unsafe { WaitForSingleObject(hub.wake_event.0, millis) == WAIT_OBJECT_0 }
}

/// Drain any queued `WTSSESSION_CHANGE` notifications.
#[allow(dead_code)]
pub(crate) fn drain_session_events() -> Vec<SessionEvent> {
    let Some(hub) = event_hub() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    while let Some(ev) = hub.queue.pop() {
        out.push(ev);
    }
    out
}

// ---------------------------------------------------------------------------
// Anonymous Shared-Memory RingBuffer + Wake Event (`DuplicateHandle`-only)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub(crate) struct DuplicatedRingHandles {
    pub shm_handle: u64,
    pub frame_event_handle: u64,
    pub total_bytes: u64,
}

/// Owned anonymous shared-memory ring buffer allocated by Session 0 `FarwingHostService`.
/// Never uses a named kernel object; handles are delivered exclusively via `DuplicateHandle`.
#[allow(dead_code)]
pub(crate) struct SharedRingShm {
    mapping: Handle,
    frame_event: Handle,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    total_bytes: usize,
}

unsafe impl Send for SharedRingShm {}

#[allow(dead_code)]
impl SharedRingShm {
    pub(crate) fn create(data_capacity: usize, generation: u64) -> Result<Self> {
        let total_bytes = required_total_bytes(data_capacity)?;
        let size_high = (total_bytes as u64 >> 32) as u32;
        let size_low = (total_bytes as u64 & 0xffff_ffff) as u32;
        let mapping = Handle(unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                size_high,
                size_low,
                PCWSTR::null(),
            )?
        });
        let view =
            unsafe { MapViewOfFile(mapping.0, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, total_bytes) };
        if view.Value.is_null() {
            return Err(windows::core::Error::from_thread().into());
        }
        let base = NonNull::new(view.Value.cast::<u8>())
            .context("MapViewOfFile returned null view address")?;
        if let Err(err) = unsafe { init_memory(base, total_bytes, generation) } {
            unsafe {
                let _ = UnmapViewOfFile(view);
            }
            return Err(err.into());
        }
        let frame_event = Handle(unsafe { CreateEventW(None, false, false, PCWSTR::null())? });
        Ok(Self {
            mapping,
            frame_event,
            view,
            total_bytes,
        })
    }

    /// Duplicate both anonymous handles into `target_pid` with least-privilege access rights.
    pub(crate) fn duplicate_into(&self, target_pid: u32) -> Result<DuplicatedRingHandles> {
        let target = Handle(unsafe { OpenProcess(PROCESS_DUP_HANDLE, false, target_pid)? });
        let current = unsafe { GetCurrentProcess() };
        let mut dup_shm = HANDLE::default();
        unsafe {
            DuplicateHandle(
                current,
                self.mapping.0,
                target.0,
                &mut dup_shm,
                (FILE_MAP_READ | FILE_MAP_WRITE).0,
                false,
                DUPLICATE_HANDLE_OPTIONS(0),
            )?;
        }
        let mut dup_event = HANDLE::default();
        if let Err(err) = unsafe {
            DuplicateHandle(
                current,
                self.frame_event.0,
                target.0,
                &mut dup_event,
                (EVENT_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE).0,
                false,
                DUPLICATE_HANDLE_OPTIONS(0),
            )
        } {
            // Best-effort cleanup of the already-duplicated mapping in target process.
            unsafe {
                let _ = DuplicateHandle(
                    target.0,
                    dup_shm,
                    HANDLE::default(),
                    std::ptr::null_mut(),
                    0,
                    false,
                    DUPLICATE_CLOSE_SOURCE,
                );
            }
            return Err(err.into());
        }
        Ok(DuplicatedRingHandles {
            shm_handle: dup_shm.0 as u64,
            frame_event_handle: dup_event.0 as u64,
            total_bytes: self.total_bytes as u64,
        })
    }

    /// Best-effort cleanup of handles previously duplicated into `target_pid` if delivery fails.
    pub(crate) fn revoke_duplicated(target_pid: u32, shm_handle: u64, frame_event_handle: u64) {
        let Ok(target) = unsafe { OpenProcess(PROCESS_DUP_HANDLE, false, target_pid) }.map(Handle)
        else {
            return;
        };
        for raw in [shm_handle, frame_event_handle] {
            if raw == 0 {
                continue;
            }
            unsafe {
                let _ = DuplicateHandle(
                    target.0,
                    HANDLE(raw as *mut _),
                    HANDLE::default(),
                    std::ptr::null_mut(),
                    0,
                    false,
                    DUPLICATE_CLOSE_SOURCE,
                );
            }
        }
    }
}

impl Drop for SharedRingShm {
    fn drop(&mut self) {
        if !self.view.Value.is_null() {
            unsafe {
                let _ = UnmapViewOfFile(self.view);
            }
        }
    }
}

struct MappedRingBacking {
    _mapping: Handle,
    frame_event: Handle,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    total_bytes: usize,
}

unsafe impl Send for MappedRingBacking {}

impl MappedRingBacking {
    fn open(shm_handle: u64, frame_event_handle: u64, total_bytes: usize) -> Result<Self> {
        ensure!(shm_handle != 0 && frame_event_handle != 0, "null duplicated ring handle");
        let mapping = Handle(HANDLE(shm_handle as *mut _));
        let frame_event = Handle(HANDLE(frame_event_handle as *mut _));
        let view =
            unsafe { MapViewOfFile(mapping.0, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, total_bytes) };
        if view.Value.is_null() {
            return Err(windows::core::Error::from_thread().into());
        }
        Ok(Self {
            _mapping: mapping,
            frame_event,
            view,
            total_bytes,
        })
    }

    fn base(&self) -> Result<NonNull<u8>> {
        NonNull::new(self.view.Value.cast::<u8>()).context("mapped ring view is null")
    }
}

impl Drop for MappedRingBacking {
    fn drop(&mut self) {
        if !self.view.Value.is_null() {
            unsafe {
                let _ = UnmapViewOfFile(self.view);
            }
        }
    }
}

/// Producer endpoint attached to duplicated shared memory (`session-agent` side).
#[allow(dead_code)]
pub(crate) struct MappedRingWriter {
    backing: MappedRingBacking,
    inner: RawRingWriter,
}

#[allow(dead_code)]
impl MappedRingWriter {
    pub(crate) fn attach(
        shm_handle: u64,
        frame_event_handle: u64,
        total_bytes: usize,
    ) -> Result<Self> {
        let backing = MappedRingBacking::open(shm_handle, frame_event_handle, total_bytes)?;
        let inner = unsafe { RawRingWriter::attach(backing.base()?, backing.total_bytes)? };
        Ok(Self { backing, inner })
    }

    pub(crate) fn write(&mut self, frame: &RingFrameRef<'_>) -> Result<WriteOutcome> {
        let outcome = self.inner.write(frame)?;
        if outcome == WriteOutcome::Written {
            unsafe {
                let _ = SetEvent(self.backing.frame_event.0);
            }
        }
        Ok(outcome)
    }

    pub(crate) fn take_keyframe_requested(&self) -> bool {
        self.inner.take_keyframe_requested()
    }

    pub(crate) fn stats(&self) -> RingStats {
        self.inner.stats()
    }
}

impl Drop for MappedRingWriter {
    fn drop(&mut self) {
        self.inner.close();
        unsafe {
            let _ = SetEvent(self.backing.frame_event.0);
        }
    }
}

/// Consumer endpoint attached to duplicated shared memory (Session 0 `host-core` side).
#[allow(dead_code)]
pub(crate) struct MappedRingReader {
    backing: MappedRingBacking,
    inner: RawRingReader,
}

#[allow(dead_code)]
impl MappedRingReader {
    pub(crate) fn attach(
        shm_handle: u64,
        frame_event_handle: u64,
        total_bytes: usize,
    ) -> Result<Self> {
        let backing = MappedRingBacking::open(shm_handle, frame_event_handle, total_bytes)?;
        let inner = unsafe { RawRingReader::attach(backing.base()?, backing.total_bytes)? };
        Ok(Self { backing, inner })
    }

    pub(crate) fn try_read(&mut self) -> Result<ReadOutcome> {
        Ok(self.inner.try_read()?)
    }

    pub(crate) fn wait_for_frame(&self, timeout: Duration) -> bool {
        let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        unsafe { WaitForSingleObject(self.backing.frame_event.0, millis) == WAIT_OBJECT_0 }
    }

    pub(crate) fn request_keyframe(&self) {
        self.inner.request_keyframe();
    }

    pub(crate) fn stats(&self) -> RingStats {
        self.inner.stats()
    }
}

impl Drop for MappedRingReader {
    fn drop(&mut self) {
        self.inner.close();
    }
}

// ---------------------------------------------------------------------------
// Strict SDDL Named Pipe transport (`SYSTEM` + Service SID only)
// ---------------------------------------------------------------------------

#[allow(dead_code)]
pub(crate) static SUPERVISOR_PIPE: LazyLock<String> =
    LazyLock::new(|| crate::product::pipe_name("Session0.Supervisor.v1"));

#[allow(dead_code)]
pub(crate) fn agent_pipe_name() -> String {
    format!(
        "{}{}",
        crate::product::pipe_name("Session0.Agent."),
        uuid::Uuid::new_v4()
    )
}

/// SDDL granting access strictly to `SYSTEM` and this service's own resource-manager SID.
#[allow(dead_code)]
pub(crate) fn privileged_sddl() -> Result<String> {
    Ok(format!("D:P(A;;GA;;;SY)(A;;GRGW;;;{})", vault::host_sid()?))
}

#[allow(dead_code)]
pub(crate) fn create_privileged_pipe(name: &str) -> Result<Pipe> {
    let sddl = privileged_sddl()?;
    Pipe::listener_with(name, &sddl, 1, true)
}

#[allow(dead_code)]
pub(crate) fn verify_peer(pipe: &Pipe, server: bool, expected_pid: Option<u32>) -> Result<u32> {
    let pid = pipe.peer_pid(server)?;
    if let Some(expected) = expected_pid {
        ensure!(
            pid == expected,
            "session0 pipe peer PID mismatch: expected {expected}, got {pid}"
        );
    }
    // Note: when called from LocalService (`host-core`), `OpenProcess` on SYSTEM
    // fails with ACCESS_DENIED, so callers pass `expected_pid` verified via
    // `FARWING_SERVICE_PID` or `AgentAttached.agent_pid` and rely on kernel SDDL.
    if vault::sid(std::process::id())? == "S-1-5-18" {
        process::verify_image(pid)?;
    }
    Ok(pid)
}

#[allow(dead_code)]
pub(crate) fn send_core_to_agent(
    pipe: &Pipe,
    msg: &CoreToAgent,
    permitted: impl Fn() -> bool,
) -> Result<()> {
    pipe.send_raw(encode_message(msg)?, permitted)
}

#[allow(dead_code)]
pub(crate) fn recv_core_to_agent(
    pipe: &Pipe,
    timeout: Duration,
    permitted: impl Fn() -> bool,
) -> Result<CoreToAgent> {
    let raw = pipe.receive_raw(timeout, permitted)?;
    decode_message(&raw)
}

#[allow(dead_code)]
pub(crate) fn send_agent_to_core(
    pipe: &Pipe,
    msg: &AgentToCore,
    permitted: impl Fn() -> bool,
) -> Result<()> {
    pipe.send_raw(encode_message(msg)?, permitted)
}

#[allow(dead_code)]
pub(crate) fn recv_agent_to_core(
    pipe: &Pipe,
    timeout: Duration,
    permitted: impl Fn() -> bool,
) -> Result<AgentToCore> {
    let raw = pipe.receive_raw(timeout, permitted)?;
    decode_message(&raw)
}

#[allow(dead_code)]
pub(crate) fn send_service_to_core(
    pipe: &Pipe,
    msg: &ServiceToCore,
    permitted: impl Fn() -> bool,
) -> Result<()> {
    pipe.send_raw(encode_message(msg)?, permitted)
}

#[allow(dead_code)]
pub(crate) fn recv_service_to_core(
    pipe: &Pipe,
    timeout: Duration,
    permitted: impl Fn() -> bool,
) -> Result<ServiceToCore> {
    let raw = pipe.receive_raw(timeout, permitted)?;
    decode_message(&raw)
}

// ---------------------------------------------------------------------------
// Session 0 `host-core` role entry point (Phase 1 security scaffold)
// ---------------------------------------------------------------------------

/// Entry point for `Farwing host-core --parent <service_pid>`.
/// Enforces the Session 0 dual-process security boundary:
/// - Must run in Session 0 (`ProcessIdToSessionId == 0`)
/// - Must run as `LocalService` (`S-1-5-19`) with the service's own SID (`vault::is_host_identity`)
/// - Parent must be the running `FarwingHostService`
#[cfg(feature = "desktop")]
pub(crate) fn run_host_core(parent: u32) -> Result<()> {
    ensure!(
        vault::is_host_identity()?,
        "host-core must run under the service host identity"
    );
    ensure!(
        vault::sid(std::process::id())? == "S-1-5-19",
        "host-core refuses to run with elevated SYSTEM privileges; LocalService is required"
    );
    ensure!(
        process::session(std::process::id())? == 0,
        "host-core must stay confined to Session 0"
    );
    install::verify_running(parent)?;

    let stop_name: Vec<u16> = crate::product::global_object(&format!("HostCore.Stop.{parent}"))
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let stop_event = Handle(unsafe {
        OpenEventW(
            SYNCHRONIZATION_SYNCHRONIZE,
            false,
            PCWSTR(stop_name.as_ptr()),
        )?
    });
    tracing::info!(
        pid = std::process::id(),
        parent,
        session = 0,
        "session0 host-core security scaffold started (LocalService + Service SID)"
    );
    loop {
        let wait = unsafe { WaitForSingleObject(stop_event.0, 500) };
        if wait != WAIT_TIMEOUT {
            break;
        }
    }
    tracing::info!("session0 host-core stopped");
    Ok(())
}
