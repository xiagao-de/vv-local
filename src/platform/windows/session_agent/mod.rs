//! Windows active-session media/UI agent (`session-agent`), supervisor launcher,
//! and Session 0 `host-core` client attachment.
//!
//! Architecture:
//! - `FarwingHostService` (`SYSTEM`, Session 0) spawns `session-agent` in Session N
//!   (`SYSTEM`, `TokenSessionId = N`, `TokenUIAccess = 1`, kill-on-close Job Object).
//! - Anonymous shared-memory ring buffer (`DEFAULT_DATA_CAPACITY = 16 MiB`) and wake
//!   Event handles are delivered via a one-shot `SYSTEM`-only bootstrap pipe using
//!   `DuplicateHandle` (zero named kernel objects, zero command-line handle exposure).
//! - Once `session-agent` confirms its strict-SDDL (`SYSTEM` + Service SID) control
//!   pipe is listening, `FarwingHostService` duplicates the SHM/Event handles into
//!   Session 0 `host-core` (`LocalService` + Service SID) and sends `AgentAttached`.

#[cfg(feature = "desktop")]
pub(crate) mod agent;
#[allow(dead_code)]
pub(crate) mod client;

use super::host_service::{
    pipe::Pipe,
    process::{self, Agent},
    session0::{self, SharedRingShm},
};
use crate::features::host::session0::{
    protocol::{
        PROTOCOL_VERSION, ServiceToCore, SessionAgentBootstrap, SessionAgentBootstrapAck,
        decode_message, encode_message,
    },
    ring_buffer::DEFAULT_DATA_CAPACITY,
};
use anyhow::{Context, Result, ensure};
use std::time::{Duration, Instant};

/// Read the system-wide monotonic Windows performance counter and frequency.
pub(crate) fn query_qpc() -> (i64, i64) {
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    let (mut now, mut freq) = (0i64, 0i64);
    unsafe {
        let _ = QueryPerformanceCounter(&mut now);
        let _ = QueryPerformanceFrequency(&mut freq);
    }
    (now, freq)
}

/// Convert a process-local `Instant` into system-wide QPC ticks anchored at `(now, now_qpc)`.
pub(crate) fn instant_to_qpc(at: Instant, now: Instant, now_qpc: i64, qpc_freq: i64) -> i64 {
    if qpc_freq <= 0 {
        return 0;
    }
    if at <= now {
        let nanos = now.duration_since(at).as_nanos();
        let ticks = nanos.saturating_mul(qpc_freq as u128) / 1_000_000_000;
        now_qpc.saturating_sub(ticks.min(i64::MAX as u128) as i64)
    } else {
        let nanos = at.duration_since(now).as_nanos();
        let ticks = nanos.saturating_mul(qpc_freq as u128) / 1_000_000_000;
        now_qpc.saturating_add(ticks.min(i64::MAX as u128) as i64)
    }
}

/// Owned active-session agent and its shared-memory backing managed by `FarwingHostService`.
#[allow(dead_code)]
pub(crate) struct SpawnedSessionAgent {
    pub agent: Agent,
    pub shm: SharedRingShm,
    pub attached: ServiceToCore,
}

/// Spawn and bootstrap a `session-agent` in interactive `session_id`, then prepare
/// the duplicated handles ready to hand to Session 0 `host-core` (`core_pid`).
#[allow(dead_code)]
pub(crate) fn spawn_for_session(
    session_id: u32,
    generation: u64,
    core_pid: u32,
    running: &impl Fn() -> bool,
) -> Result<SpawnedSessionAgent> {
    ensure!(
        session_id != 0 && session_id != u32::MAX,
        "cannot spawn session-agent for invalid interactive session {session_id}"
    );
    let shm = SharedRingShm::create(DEFAULT_DATA_CAPACITY, generation)
        .context("failed to create anonymous session0 ring buffer")?;
    let bootstrap_pipe_name = format!(
        "{}{}",
        crate::product::pipe_name("Session0.Bootstrap."),
        uuid::Uuid::new_v4()
    );
    let control_pipe = session0::agent_pipe_name();

    // Bootstrap pipe is strictly `SYSTEM`-only (`D:P(A;;GA;;;SY)`).
    let bootstrap_pipe = Pipe::server(&bootstrap_pipe_name, false)?;
    let agent = Agent::start_session_agent(session_id, &bootstrap_pipe_name)?;

    let started = Instant::now();
    let active = || running() && agent.alive() && started.elapsed() < Duration::from_secs(15);
    bootstrap_pipe
        .accept(active)
        .context("session-agent did not connect to bootstrap pipe")?;
    let peer_pid = bootstrap_pipe.peer_pid(true)?;
    ensure!(
        peer_pid == agent.pid,
        "session-agent bootstrap peer PID mismatch: expected {}, got {peer_pid}",
        agent.pid
    );
    process::verify_image(peer_pid)?;

    let agent_handles = shm
        .duplicate_into(agent.pid)
        .context("failed to duplicate ring handles into session-agent")?;
    let bootstrap = SessionAgentBootstrap {
        protocol_version: PROTOCOL_VERSION,
        session_id,
        generation,
        control_pipe: control_pipe.clone(),
        core_pid,
        shm_handle: agent_handles.shm_handle,
        frame_event_handle: agent_handles.frame_event_handle,
        shm_bytes: agent_handles.total_bytes,
    };
    bootstrap_pipe.send_raw(encode_message(&bootstrap)?, active)?;
    let ack_raw = bootstrap_pipe.receive_raw(Duration::from_secs(10), active)?;
    let ack: SessionAgentBootstrapAck = decode_message(&ack_raw)?;
    ensure!(
        ack.ok,
        "session-agent bootstrap rejected: {}",
        ack.error.as_deref().unwrap_or("unknown error")
    );
    drop(bootstrap_pipe);

    // Duplicate into `host-core` only after `session-agent` confirmed its listener is ready.
    let core_handles = shm
        .duplicate_into(core_pid)
        .context("failed to duplicate ring handles into host-core")?;

    Ok(SpawnedSessionAgent {
        attached: ServiceToCore::AgentAttached {
            session_id,
            generation,
            agent_pid: agent.pid,
            control_pipe,
            shm_handle: core_handles.shm_handle,
            frame_event_handle: core_handles.frame_event_handle,
            shm_bytes: core_handles.total_bytes,
        },
        agent,
        shm,
    })
}
