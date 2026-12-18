//! Supervisor and background account loop of the installed Windows service.
use super::{CONTROL, IDLE_WAIT, OWNER, Reply, Request, SERVICE, WATCH};
use crate::features::host::session0::{
    ipc_audio::IpcAudioSource,
    ipc_video::IpcVideoPublisher,
    protocol::ServiceToCore,
    supervisor::{SessionSupervisor, SupervisorAction},
};
use crate::i18n::t;
use crate::platform::windows::{
    host_service::{
        activity, install,
        pipe::{self, Pipe},
        process, requests, session0, user_backend, vault,
    },
    session_agent::{self, SpawnedSessionAgent, client::SessionAgentClient},
};
use crate::{
    account::auth::CredentialStores,
    session::{
        device_session::DeviceRuntime,
        host_client::HostClient,
        presence::{
            ActivePresence, PresenceEvent, PresenceMode, PresenceState,
            resident::{Identity, snapshot},
        },
    },
};
use anyhow::{Context, Result, ensure};
use std::{
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    time::Duration,
};

static SESSION: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| crate::product::pipe_name("Resident.Session.v1"));

/// Puts back the displays that host processes and sessions left behind
/// (one that ended without doing it, a cleanup Windows refused on a lock or
/// sign-in screen). `failing`: the previous try failed, already logged.
/// Returns whether this one failed.
fn recover_displays(failing: bool) -> bool {
    match crate::features::host::displays::recovery::recover_abandoned() {
        Ok(()) => {
            if failing {
                tracing::info!("displays left behind restored");
            }
            false
        }
        Err(error) => {
            if !failing {
                tracing::warn!(error = %format!("{error:#}"), "displays left behind not restored yet");
            }
            true
        }
    }
}

fn authorize(pipe: &Pipe) -> Result<()> {
    let pid = pipe.peer_pid(true)?;
    // This management surface exposes only the installing user's own account
    // state and typed controls. It cannot open arbitrary desktops, inject input
    // or launch executables. Same-user clients may update to a newer build;
    // privileged capture/input pipes retain their strict image verification.
    let sid = vault::sid(pid)?;
    ensure!(
        sid == "S-1-5-18" || Some(sid) == vault::owner()?,
        "{}",
        crate::i18n::t().system.service_user_not_allowed
    );
    Ok(())
}
pub(crate) fn supervise(running: impl Fn() -> bool + Sync) -> Result<()> {
    let paused = AtomicBool::new(boot_pause(None)?);
    let child_pid = AtomicU32::new(0);
    let stopped = AtomicBool::new(false);
    let alive = || running() && !stopped.load(Ordering::Acquire);
    let install_dir = install::directory()?;
    let pid_file = install_dir.join("resident.pid");
    let agent_pid_file = install_dir.join("session-agent.pid");
    let _ = std::fs::remove_file(&pid_file);
    let _ = std::fs::remove_file(&agent_pid_file);
    std::thread::scope(|scope| -> Result<()> {
        let server = scope.spawn(|| {
            let result = serve_control(&alive, &paused, &child_pid);
            stopped.store(true, Ordering::Release);
            result
        });
        scope.spawn(|| {
            if let Err(error) = requests::serve(&alive, &child_pid) {
                tracing::warn!(%error, "resident request service stopped");
            }
        });

        struct CoreProcess {
            agent: process::Agent,
            listener: Option<Pipe>,
            pipe: Option<Pipe>,
        }

        let mut core: Option<CoreProcess> = None;
        let mut active_agent: Option<SpawnedSessionAgent> = None;
        let mut session_sup = SessionSupervisor::new(std::time::Instant::now());
        let mut next_core_start = std::time::Instant::now();

        let result = (|| -> Result<()> {
            while alive() {
                // 1. Keep the single persistent Session 0 `host-core` (`LocalService` + Service SID) alive.
                if core.as_ref().is_some_and(|c| !c.agent.alive()) {
                    tracing::warn!("session0 host-core exited unexpectedly; scheduling restart");
                    if let Some(old_agent) = active_agent.take() {
                        drop(old_agent);
                    }
                    let _ = std::fs::remove_file(&agent_pid_file);
                    let _ = session_sup.reset_for_core_restart(std::time::Instant::now());
                    if let Some(old_core) = core.take() {
                        old_core.agent.stop_gracefully();
                    }
                    child_pid.store(0, Ordering::Release);
                    let _ = std::fs::remove_file(&pid_file);
                    next_core_start = std::time::Instant::now() + Duration::from_secs(1);
                }

                if core.is_none() && std::time::Instant::now() >= next_core_start {
                    if let Err(error) =
                        crate::platform::windows::virtual_audio::Defaults::recover_defaults()
                    {
                        tracing::debug!(%error, "previous virtual microphone defaults not yet restored");
                    }
                    match session0::create_privileged_pipe(&session0::SUPERVISOR_PIPE)
                        .and_then(|listener| Ok((listener, process::Agent::start_host_core()?)))
                    {
                        Ok((listener, agent)) => {
                            tracing::info!(
                                pid = agent.pid,
                                session = 0,
                                "session0 host-core started (LocalService + Service SID)"
                            );
                            std::fs::write(&pid_file, agent.pid.to_string())?;
                            child_pid.store(agent.pid, Ordering::Release);
                            core = Some(CoreProcess {
                                agent,
                                listener: Some(listener),
                                pipe: None,
                            });
                        }
                        Err(error) => {
                            tracing::warn!(
                                error = %format!("{error:#}"),
                                "session0 host-core could not start"
                            );
                            next_core_start = std::time::Instant::now() + Duration::from_secs(3);
                        }
                    }
                }

                // 2. Accept `host-core` on the strict-SDDL supervisor pipe before spawning any session-agent.
                if let Some(c) = core.as_mut()
                    && c.pipe.is_none()
                    && let Some(listener) = c.listener.take()
                {
                    let wait_start = std::time::Instant::now();
                    let accept_ok = listener.accept(|| {
                        alive()
                            && c.agent.alive()
                            && wait_start.elapsed() < Duration::from_millis(100)
                    });
                    match accept_ok {
                        Ok(()) => match session0::verify_peer(&listener, true, Some(c.agent.pid)) {
                            Ok(pid) => {
                                tracing::info!(pid, "session0 host-core connected to supervisor pipe");
                                c.pipe = Some(listener);
                            }
                            Err(error) => {
                                tracing::warn!(
                                    error = %format!("{error:#}"),
                                    "rejected unauthorized supervisor pipe peer"
                                );
                                c.listener =
                                    session0::create_privileged_pipe(&session0::SUPERVISOR_PIPE)
                                        .ok();
                            }
                        },
                        Err(_) => {
                            c.listener = Some(listener);
                        }
                    }
                }

                // 3. Drive interactive-session `session-agent` hot-swaps via WTSSESSION_CHANGE.
                let events = session0::drain_session_events();
                let latest_reason = events.last().map(|ev| ev.reason);
                if let Some(c) = core.as_mut()
                    && c.pipe.is_some()
                {
                    let now = std::time::Instant::now();
                    let active_session = process::active_session();
                    let agent_alive = active_agent.as_ref().is_some_and(|a| a.agent.alive());
                    let actions =
                        session_sup.poll(now, active_session, agent_alive, latest_reason);
                    let mut pipe_broken = false;

                    for action in actions {
                        if pipe_broken {
                            break;
                        }
                        match action {
                            SupervisorAction::SendTransition {
                                from_session,
                                to_session,
                                generation,
                                reason,
                            } => {
                                tracing::info!(
                                    from_session,
                                    to_session,
                                    generation,
                                    ?reason,
                                    "supervising zero-disconnect Windows session transition"
                                );
                                let msg = ServiceToCore::SessionTransition {
                                    from_session,
                                    to_session,
                                    generation,
                                    reason,
                                };
                                if let Some(pipe) = c.pipe.as_ref()
                                    && let Err(error) =
                                        session0::send_service_to_core(pipe, &msg, &alive)
                                {
                                    tracing::warn!(%error, "failed to send SessionTransition to host-core");
                                    pipe_broken = true;
                                }
                            }
                            SupervisorAction::StopAgent {
                                session_id,
                                generation,
                                reason,
                            } => {
                                if let Some(old_agent) = active_agent.take() {
                                    drop(old_agent);
                                }
                                let _ = std::fs::remove_file(&agent_pid_file);
                                let msg = ServiceToCore::AgentDetached {
                                    session_id,
                                    generation,
                                    reason,
                                };
                                if let Some(pipe) = c.pipe.as_ref()
                                    && let Err(error) =
                                        session0::send_service_to_core(pipe, &msg, &alive)
                                {
                                    tracing::warn!(%error, "failed to send AgentDetached to host-core");
                                    pipe_broken = true;
                                }
                            }
                            SupervisorAction::SpawnAgent {
                                session_id,
                                generation,
                            } => {
                                match session_agent::spawn_for_session(
                                    session_id,
                                    generation,
                                    c.agent.pid,
                                    &alive,
                                ) {
                                    Ok(spawned) => {
                                        let _ = std::fs::write(
                                            &agent_pid_file,
                                            spawned.agent.pid.to_string(),
                                        );
                                        let send_res = c.pipe.as_ref().map_or_else(
                                            || Err(anyhow::anyhow!("supervisor pipe unavailable")),
                                            |pipe| {
                                                session0::send_service_to_core(
                                                    pipe,
                                                    &spawned.attached,
                                                    &alive,
                                                )
                                            },
                                        );
                                        match send_res {
                                            Ok(()) => {
                                                tracing::info!(
                                                    session_id,
                                                    generation,
                                                    pid = spawned.agent.pid,
                                                    "session-agent spawned and attached to Session 0 host-core"
                                                );
                                                active_agent = Some(spawned);
                                                session_sup.mark_spawned(
                                                    session_id,
                                                    generation,
                                                    std::time::Instant::now(),
                                                );
                                            }
                                            Err(error) => {
                                                tracing::warn!(
                                                    %error,
                                                    session_id,
                                                    generation,
                                                    "failed to deliver AgentAttached; revoking duplicated handles"
                                                );
                                                if let ServiceToCore::AgentAttached {
                                                    shm_handle,
                                                    frame_event_handle,
                                                    ..
                                                } = spawned.attached
                                                {
                                                    session0::SharedRingShm::revoke_duplicated(
                                                        c.agent.pid,
                                                        shm_handle,
                                                        frame_event_handle,
                                                    );
                                                }
                                                drop(spawned);
                                                let _ = std::fs::remove_file(&agent_pid_file);
                                                session_sup
                                                    .mark_spawn_failed(std::time::Instant::now());
                                                pipe_broken = true;
                                            }
                                        }
                                    }
                                    Err(error) => {
                                        tracing::warn!(
                                            error = %format!("{error:#}"),
                                            session_id,
                                            generation,
                                            "failed to spawn session-agent; will retry"
                                        );
                                        session_sup.mark_spawn_failed(std::time::Instant::now());
                                    }
                                }
                            }
                        }
                    }

                    if pipe_broken {
                        c.pipe = None;
                        if let Some(old_agent) = active_agent.take() {
                            drop(old_agent);
                        }
                        let _ = std::fs::remove_file(&agent_pid_file);
                        let _ = session_sup.reset_for_core_restart(std::time::Instant::now());
                        c.listener =
                            session0::create_privileged_pipe(&session0::SUPERVISOR_PIPE).ok();
                    }
                }

                let _ = session0::wait_session_change(Duration::from_millis(100));
            }
            Ok(())
        })();

        stopped.store(true, Ordering::Release);
        drop(active_agent);
        let _ = std::fs::remove_file(&agent_pid_file);
        if let Some(c) = core {
            c.agent.stop_gracefully();
        }
        child_pid.store(0, Ordering::Release);
        let _ = std::fs::remove_file(&pid_file);
        result.and(
            server
                .join()
                .map_err(|_| anyhow::anyhow!("后台控制线程异常"))?,
        )
    })
}
fn serve_control(
    running: &(impl Fn() -> bool + Sync),
    paused: &AtomicBool,
    child: &AtomicU32,
) -> Result<()> {
    let channel_stop = tokio_util::sync::CancellationToken::new();
    let still_running = || running() && !channel_stop.is_cancelled();
    std::thread::scope(|scope| -> Result<()> {
        let _cancel = channel_stop.clone().drop_guard();
        let running = &still_running;
        let mut workers = Vec::new();
        let mut listener = Pipe::listener(&CONTROL, true, 8, true)?;
        while running() {
            workers.retain(|worker: &std::thread::ScopedJoinHandle<'_, ()>| !worker.is_finished());
            if workers.len() >= 7 {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            if listener.accept(running).is_err() {
                continue;
            }
            let next = Pipe::listener(&CONTROL, true, 8, false)?;
            let pipe = std::mem::replace(&mut listener, next);
            workers.push(scope.spawn(move || {
                if let Err(error) = control_connection(pipe, running, paused, child) {
                    tracing::debug!(%error, "resident control connection ended");
                }
            }));
        }
        Ok(())
    })
}
fn control_connection(
    pipe: Pipe,
    running: &impl Fn() -> bool,
    paused: &AtomicBool,
    child: &AtomicU32,
) -> Result<()> {
    authorize(&pipe)?;
    let mut forward: Option<(u32, Pipe)> = None;
    while running() {
        // An idle management connection must not retain a previous session's
        // private pipe while its replacement publishes a new listener.
        if forward
            .as_ref()
            .is_some_and(|(pid, _)| *pid != child.load(Ordering::Acquire))
        {
            forward.take();
        }
        if !pipe.available_within(IDLE_WAIT)? {
            continue;
        }
        let result = (|| -> Result<Reply> {
            let request: Request = pipe.receive_timeout(Duration::from_secs(5), running)?;
            match request {
                Request::Resume => {
                    boot_pause(Some(false))?;
                    paused.store(false, Ordering::Release);
                    Ok(Reply::Done)
                }
                Request::Pause => {
                    boot_pause(Some(true))?;
                    paused.store(true, Ordering::Release);
                    if child.load(Ordering::Acquire) == 0 {
                        Ok(Reply::Done)
                    } else {
                        let (_, target) =
                            wait_for_session(child, &AtomicBool::new(false), running)?;
                        target.send(&Request::Pause, running)?;
                        target.receive_timeout(Duration::from_secs(12), running)
                    }
                }
                Request::Quiescent => {
                    if child.load(Ordering::Acquire) == 0 {
                        Ok(Reply::Done)
                    } else {
                        let (_, target) =
                            wait_for_session(child, &AtomicBool::new(false), running)?;
                        target.send(&Request::Quiescent, running)?;
                        target.receive_timeout(Duration::from_secs(5), running)
                    }
                }
                request => {
                    ensure!(
                        !paused.load(Ordering::Acquire),
                        "{}",
                        t().system.service_resident_exited
                    );
                    if forward
                        .as_ref()
                        .is_some_and(|(_, pipe)| pipe.queued_bytes().is_err())
                    {
                        forward.take();
                    }
                    if forward.is_none() {
                        forward = Some(wait_for_session(child, paused, running)?);
                    }
                    let target = &forward.as_ref().unwrap().1;
                    let result = target
                        .send(&request, running)
                        .and_then(|_| target.receive_timeout(Duration::from_secs(30), running));
                    if result.is_err() {
                        forward.take();
                    }
                    result
                }
            }
        })();
        let reply = result.unwrap_or_else(Reply::from_error);
        pipe.send(&reply, running)?;
    }
    Ok(())
}
fn wait_for_session(
    child: &AtomicU32,
    paused: &AtomicBool,
    running: &impl Fn() -> bool,
) -> Result<(u32, Pipe)> {
    let started = std::time::Instant::now();
    let mut waited = false;
    loop {
        ensure!(
            running() && !paused.load(Ordering::Acquire),
            "{}",
            t().system.service_resident_start_cancelled
        );
        let pid = child.load(Ordering::Acquire);
        if pid != 0 {
            match Pipe::client(&SESSION) {
                Ok(Some(pipe)) => {
                    if child.load(Ordering::Acquire) == pid {
                        ensure!(
                            pipe.peer_pid(false)? == pid,
                            "{}",
                            t().system.service_resident_identity_mismatch
                        );
                        if waited {
                            tracing::info!(
                                pid,
                                waited_ms = started.elapsed().as_millis(),
                                "resident request waited for session readiness"
                            );
                        }
                        return Ok((pid, pipe));
                    }
                }
                Ok(None) => (),
                Err(error)
                    if error
                        .downcast_ref::<windows::core::Error>()
                        .is_some_and(|e| {
                            e.code() == windows::Win32::Foundation::ERROR_PIPE_BUSY.to_hresult()
                        }) =>
                {
                    ()
                }
                Err(error) => return Err(error),
            }
        }
        ensure!(
            started.elapsed() < Duration::from_secs(10),
            "{}",
            t().system.service_resident_start_timeout
        );
        waited = true;
        // Poll readiness only: no RPC has been sent, and no side effect is replayed.
        std::thread::sleep(Duration::from_millis(20));
    }
}
pub(crate) fn paused() -> Result<bool> {
    use windows::{
        Win32::{Foundation::ERROR_FILE_NOT_FOUND, System::Registry::*},
        core::w,
    };
    let mut value = 0u32;
    let mut length = 4;
    let result = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SYSTEM\CurrentControlSet\Services\FarwingHostService\Runtime"),
            w!("Paused"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut length),
        )
    };
    if result == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    result.ok()?;
    Ok(value != 0)
}
fn boot_pause(value: Option<bool>) -> Result<bool> {
    use windows::{Win32::System::Registry::*, core::w};
    let mut key = HKEY::default();
    unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            w!(r"SYSTEM\CurrentControlSet\Services\FarwingHostService\Runtime"),
            None,
            None,
            REG_OPTION_VOLATILE,
            KEY_QUERY_VALUE | KEY_SET_VALUE,
            None,
            &mut key,
            None,
        )
        .ok()?;
    }
    let result = (|| -> Result<bool> {
        if let Some(value) = value {
            unsafe {
                RegSetValueExW(
                    key,
                    w!("Paused"),
                    None,
                    REG_DWORD,
                    Some(&u32::from(value).to_le_bytes()),
                )
                .ok()?;
            }
            Ok(value)
        } else {
            let mut value = 0u32;
            let mut size = 4;
            let result = unsafe {
                RegGetValueW(
                    key,
                    None,
                    w!("Paused"),
                    RRF_RT_REG_DWORD,
                    None,
                    Some((&mut value as *mut u32).cast()),
                    Some(&mut size),
                )
            };
            ensure!(
                result.is_ok() || result == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND,
                "{}",
                t().system.service_boot_state_read_failed
            );
            Ok(value != 0)
        }
    })();
    unsafe {
        let _ = RegCloseKey(key);
    }
    result
}
/// Persistent Session 0 `host-core` runtime (`LocalService` + Service SID).
///
/// Hosts `DeviceRuntime`, `HostClient`, `ActivePresence`, direct listeners, all
/// WebRTC `Peer`s, and `Resident.Session.v1` permanently inside Session 0 while
/// hot-attaching active-session `session-agent` instances delivered by
/// `FarwingHostService` over [`session0::SUPERVISOR_PIPE`].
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
    let stop_event = pipe::Handle(unsafe {
        windows::Win32::System::Threading::OpenEventW(
            windows::Win32::System::Threading::SYNCHRONIZATION_SYNCHRONIZE,
            false,
            windows::core::PCWSTR(stop_name.as_ptr()),
        )?
    });
    // Handle stays owned until all scoped threads have joined. Only wait operations are shared.
    let stop_raw = stop_event.0.0 as usize;
    let signalled = |raw: usize| unsafe {
        windows::Win32::System::Threading::WaitForSingleObject(
            windows::Win32::Foundation::HANDLE(raw as *mut _),
            0,
        ) != windows::Win32::Foundation::WAIT_TIMEOUT
    };
    let running = || !signalled(stop_raw);

    SERVICE.store(parent, Ordering::Release);
    OWNER.store(true, Ordering::Release);
    tracing::info!(
        pid = std::process::id(),
        parent,
        session = 0,
        identity = %vault::sid(std::process::id())?,
        "session0 host-core runtime started (LocalService + Service SID)"
    );

    // Install Session 0 IPC video publisher & audio source before any peer tracks start.
    let ipc_video = std::sync::Arc::new(IpcVideoPublisher::new());
    let ipc_audio = std::sync::Arc::new(IpcAudioSource::new());
    let _ = crate::media::publish::publisher::install_active(std::sync::Arc::new(
        ipc_video.clone(),
    ));
    let _ = crate::features::host::session0::ipc_video::install_active(ipc_video.clone());
    let _ = crate::features::host::audio_source::install_active(std::sync::Arc::new(
        ipc_audio.clone(),
    ));
    let agent_client = std::sync::Arc::new(SessionAgentClient::new(
        ipc_video.clone(),
        ipc_audio.clone(),
    ));

    let mut recovery_failing = recover_displays(false);
    let mut recovery_at = std::time::Instant::now() + Duration::from_secs(10);
    let runtime = tokio::runtime::Runtime::new()?;
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let stop = tokio_util::sync::CancellationToken::new();
    let alive = || running() && !stop.is_cancelled();

    std::thread::scope(|scope| -> Result<()> {
        let supervisor_video = ipc_video.clone();
        let supervisor_client = agent_client.clone();
        let supervisor_stop = stop.clone();
        let supervisor_io = scope.spawn(move || {
            run_supervisor_client(
                parent,
                &alive,
                &supervisor_video,
                &supervisor_client,
                &supervisor_stop,
            );
        });

        let displays = scope.spawn(move || {
            let mut owner = crate::features::host::displays::fallback::Maintainer::default();
            let mut last = String::new();
            while alive() {
                if std::time::Instant::now() >= recovery_at {
                    recovery_failing = recover_displays(recovery_failing);
                    recovery_at = std::time::Instant::now() + Duration::from_secs(10);
                }
                if let Err(error) = owner.tick() {
                    let error = format!("{error:#}");
                    if error != last {
                        tracing::warn!(%error,"display maintenance deferred");
                        last = error;
                    }
                } else {
                    last.clear();
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });

        let io = scope.spawn(|| {
            let result = std::thread::scope(|workers_scope| -> Result<()> {
                let _cancel = stop.clone().drop_guard();
                let mut workers = Vec::new();
                // The service connects; this process creates every instance.
                let access = format!("D:P(A;;GA;;;SY)(A;;GA;;;{})", vault::host_sid()?);
                let mut listener = Pipe::listener_with(&SESSION, &access, 8, true)?;
                while alive() {
                    workers.retain(|w: &std::thread::ScopedJoinHandle<'_, ()>| !w.is_finished());
                    if workers.len() >= 7 {
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    if listener.accept(&alive).is_err() {
                        continue;
                    }
                    let next = Pipe::listener_with(&SESSION, &access, 8, false)?;
                    let pipe = std::mem::replace(&mut listener, next);
                    let tx = tx.clone();
                    let alive = &alive;
                    workers.push(workers_scope.spawn(move || {
                        let result = (|| -> Result<()> {
                            ensure!(pipe.peer_pid(true)? == parent, "后台命令不属于服务进程");
                            while alive() {
                                if !pipe.available_within(IDLE_WAIT)? {
                                    continue;
                                }
                                let request: Request =
                                    pipe.receive_timeout(Duration::from_secs(5), alive)?;
                                let (reply, result) = tokio::sync::oneshot::channel();
                                if tx.blocking_send((request, reply)).is_err() {
                                    break;
                                }
                                let reply = result.blocking_recv().unwrap_or_else(|_| {
                                    Reply::Error(
                                        t().system.service_resident_request_cancelled.into(),
                                    )
                                });
                                pipe.send(&reply, alive)?;
                            }
                            Ok(())
                        })();
                        if let Err(error) = result {
                            tracing::debug!(%error, "resident session channel closed");
                        }
                    }));
                }
                Ok(())
            });
            stop.cancel();
            result
        });

        let result = runtime.block_on(run_account(rx, &alive));
        stop.cancel();
        agent_client.detach();
        let _ = supervisor_io.join();
        displays
            .join()
            .map_err(|_| anyhow::anyhow!("显示维护线程异常"))?;
        result.and(io.join().map_err(|_| anyhow::anyhow!("后台命令线程异常"))?)
    })
}

fn run_supervisor_client(
    parent: u32,
    alive: &impl Fn() -> bool,
    ipc_video: &IpcVideoPublisher,
    agent_client: &SessionAgentClient,
    stop: &tokio_util::sync::CancellationToken,
) {
    while alive() {
        let pipe = match connect_supervisor_pipe(parent, alive) {
            Ok(Some(pipe)) => pipe,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%error, "session0 supervisor pipe connection failed; retrying");
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
        };
        tracing::info!(parent, "session0 host-core connected to FarwingHostService supervisor");
        while alive() {
            match pipe.available_within(IDLE_WAIT) {
                Ok(false) => continue,
                Ok(true) => {}
                Err(error) => {
                    tracing::warn!(%error, "session0 supervisor pipe closed");
                    break;
                }
            }
            let msg = match session0::recv_service_to_core(&pipe, Duration::from_secs(5), alive) {
                Ok(msg) => msg,
                Err(error) => {
                    tracing::warn!(%error, "session0 supervisor message receive failed");
                    break;
                }
            };
            match msg {
                ServiceToCore::SessionTransition {
                    from_session,
                    to_session,
                    generation,
                    reason,
                } => {
                    tracing::info!(
                        from_session,
                        to_session,
                        generation,
                        ?reason,
                        "host-core entering zero-disconnect session transition"
                    );
                    ipc_video.begin_transition();
                    if crate::features::host::participants::members() > 0 {
                        crate::features::host::participants::broadcast_host_event(
                            crate::protocol::host_event::kind::SESSION_TRANSITION_START,
                        );
                    }
                }
                ServiceToCore::AgentDetached {
                    session_id,
                    generation,
                    reason,
                } => {
                    tracing::info!(
                        session_id,
                        generation,
                        %reason,
                        "host-core detaching previous session-agent"
                    );
                    agent_client.detach();
                }
                attached @ ServiceToCore::AgentAttached { .. } => {
                    match agent_client.attach(attached) {
                        Ok(()) => {
                            ipc_video.end_transition();
                            crate::features::host::peer::screens::shared::wake_now();
                            if crate::features::host::participants::members() > 0 {
                                crate::features::host::participants::broadcast_host_event(
                                    crate::protocol::host_event::kind::SESSION_TRANSITION_END,
                                );
                            }
                        }
                        Err(error) => {
                            tracing::warn!(
                                error = %format!("{error:#}"),
                                "host-core failed to attach replacement session-agent"
                            );
                        }
                    }
                }
            }
        }
        agent_client.detach();
        if !alive() {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    stop.cancel();
}

fn connect_supervisor_pipe(parent: u32, alive: &impl Fn() -> bool) -> Result<Option<Pipe>> {
    while alive() {
        match Pipe::client(&session0::SUPERVISOR_PIPE) {
            Ok(Some(pipe)) => {
                session0::verify_peer(&pipe, false, Some(parent))?;
                return Ok(Some(pipe));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(error)
                if error
                    .downcast_ref::<windows::core::Error>()
                    .is_some_and(|e| {
                        e.code() == windows::Win32::Foundation::ERROR_PIPE_BUSY.to_hresult()
                    }) =>
            {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

type Incoming = tokio::sync::mpsc::Receiver<(Request, tokio::sync::oneshot::Sender<Reply>)>;
async fn run_account(mut incoming: Incoming, running: &impl Fn() -> bool) -> Result<()> {
    while running() {
        if !vault::applies()? {
            let command = tokio::select! { value=incoming.recv()=>value,_=tokio::time::sleep(Duration::from_millis(200))=>None };
            if let Some((request, reply)) = command {
                let result = if matches!(
                    request,
                    Request::Pause | Request::Quiescent
                ) {
                    Reply::Done
                } else {
                    Reply::Error(t().system.service_resident_not_authorized.into())
                };
                let _ = reply.send(result);
            } else if incoming.is_closed() {
                break;
            }
            continue;
        }
        run_authorized_account(&mut incoming, running).await?;
        if incoming.is_closed() {
            break;
        }
    }
    Ok(())
}
async fn run_authorized_account(
    incoming: &mut Incoming,
    running: &impl Fn() -> bool,
) -> Result<()> {
    let stores = CredentialStores::for_profile();
    let store = stores.sessions()?;
    let device = DeviceRuntime::start(stores)?;
    let mut client: Option<HostClient> = None;
    let mut presence: Option<ActivePresence> = None;
    let mut probe: Option<crate::session::startup::Probe> = None;
    let mut initializers = tokio::task::JoinSet::new();
    let mut online = PresenceState::Offline;
    let mut device_changes = crate::account::device_change::relay::Relay::new();
    // Snapshot requests, answered once the state differs from what their
    // sender has (or at once without a revision).
    let mut watchers: Vec<Watcher> = Vec::new();
    let mut blocked = String::new();
    let mut next_start = std::time::Instant::now();
    // Whether a signed-out host goes without a server: read every few
    // seconds, and kept when the setting cannot be read for a moment.
    let mut serverless_checked: Option<(std::time::Instant, bool)> = None;
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let result: Result<()> = async {
        while running() {
            if !vault::applies()? {break;}
            if let Some(Err(error)) = match &mut probe { Some(p) => p.ended().await, None => None } {
                tracing::debug!(%error, "resident media preparation ended");
            }
            let command =
                tokio::select! { value = incoming.recv() => value, _ = tick.tick() => None, _ = initializers.join_next(), if !initializers.is_empty() => None };
            if incoming.is_closed() && command.is_none() {
                break;
            }
            if let Some((request, reply)) = command {
                if paused()? && !matches!(&request,Request::Pause|Request::Quiescent) {
                    let _=reply.send(Reply::Error(t().system.service_resident_paused.into()));
                    continue;
                }
                // "Direct connections only" changed: rebuild the presence.
                let mut restart_presence = false;
                let result: Result<Reply> = match request {
                    Request::Pause => {
                        tracing::info!("background host pausing");
                        initializers.abort_all();
                        while initializers.join_next().await.is_some() {}
                        if let Some(p) = probe.take() { p.cancel().await; }
                        if let Some(current)=client.take(){
                            // Maintenance suspends hosting, not the account.
                            // Retiring the identity tells ActivePresence that
                            // authentication was revoked and clears saved login.
                            current.host.retire();
                            if let Some(p)=presence.take(){p.close().await;}
                            current.close().await;
                        }
                        online=PresenceState::Offline;
                        let deadline=std::time::Instant::now()+Duration::from_secs(10);
                        while !(activity::idle() && user_backend::idle().unwrap_or(false)) && std::time::Instant::now()<deadline {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                        let idle = activity::idle() && user_backend::idle()?;
                        tracing::info!(idle, "background host paused");
                        if idle {Ok(Reply::Done)}else{Err(anyhow::anyhow!("{}", t().system.service_resources_not_released))}
                    },
                    Request::Quiescent => {
                        if client.as_ref().is_none_or(|c|c.host.status().connection.is_none())
                            && probe.as_ref().is_none_or(|p| !p.running()) && initializers.is_empty() && activity::idle() && user_backend::idle()? {Ok(Reply::Done)}
                        else{Err(anyhow::anyhow!("{}", t().system.service_resident_sessions_active))}
                    },
                    Request::Reconnect => {
                        crate::session::reconnect::now();
                        Ok(Reply::Done)
                    },
                    Request::PrepareUpdate => {
                        if let Some(current)=&client {current.host.prepare_update().await.map(|_|Reply::Done)} else {Ok(Reply::Done)}
                    },
                    Request::CancelUpdate => {
                        if let Some(current)=&client {current.host.cancel_update();}
                        Ok(Reply::Done)
                    },
                    Request::Snapshot { ui, device_cursor, language, seen } => {
                        if let Some(language) = language.as_deref().and_then(crate::i18n::Language::from_tag) {
                            crate::i18n::set(language);
                        }
                        watchers.push(Watcher {
                            ui,
                            device_cursor,
                            seen,
                            until: std::time::Instant::now() + WATCH,
                            reply,
                        });
                        serve_watchers(&mut watchers, client.as_ref(), &device_changes, &online);
                        continue;
                    }
                    Request::Initialize { force } => {
                        let handle = device.handle();
                        initializers.spawn(async move {
                            let result = handle.ensure(force).await.map(|v| Reply::Identity(Box::new(v))).unwrap_or_else(Reply::from_error);
                            let _ = reply.send(result);
                        });
                        continue;
                    }
                    Request::Policy(value) => device
                        .handle()
                        .set_policy(value)
                        .await
                        .map(|_| Reply::Done),
                    Request::Name {
                        device: expected,
                        value,
                    } => device
                        .handle()
                        .set_name(expected, value)
                        .await
                        .map(|_| Reply::Done),
                    request => {
                        async {
                            let current = client.as_ref().context(t().system.service_account_not_restored)?;
                            let account = current.generation();
                            match request {
                                Request::DirectState => Ok(Reply::DirectState {
                                    account,
                                    state: Box::new(crate::transport::direct::managed::HostDirect::current()),
                                }),
                                Request::Direct { account: expected, action } => {
                                    ensure!(expected == account, "{}", t().system.service_account_changed);
                                    let applied = crate::transport::direct::managed::apply(action)?;
                                    if let Some(device) = applied.end_sessions_of {
                                        // A device no longer trusted loses its current sessions too.
                                        crate::transport::direct::managed::end_sessions(&current.host, &device);
                                    }
                                    restart_presence = applied.restart_presence;
                                    Ok(Reply::Done)
                                }
                                Request::Assist { account: expected, action } => {
                                    ensure!(expected == account, "{}", t().system.service_account_changed);
                                    current.host.assistance.act(action)?;
                                    Ok(Reply::Done)
                                },
                                Request::RefreshWol => {ensure!(!current.is_guest(), "{}", t().common.signed_out);current.host.wol.refresh();Ok(Reply::Done)},
                                Request::WolSetup { account: expected, action } => {
                                    ensure!(expected == account && !current.is_guest(), "{}", t().system.service_account_changed_or_signed_out);
                                    current.host.wol_setup.act(action)?;
                                    Ok(Reply::Done)
                                },
                                Request::RefreshPublication => {ensure!(!current.is_guest(), "{}", t().common.signed_out);crate::account::reporting::REFRESH.notify_one();Ok(Reply::Done)},
                                Request::Settings { account: expected, settings, assistance } => {
                                    ensure!(expected == account, "{}", t().system.service_account_changed);
                                    current.host.set_assistance(assistance)?;
                                    current.host.set_host_settings(settings)?;
                                    current.host.persist_settings().await;
                                    if let Some(error) = current.host.status().settings_error {
                                        anyhow::bail!(error);
                                    }
                                    Ok(Reply::Done)
                                }
                                Request::Disconnect { account: expected, session } => {
                                    ensure!(expected == account, "{}", t().system.service_account_changed);
                                    ensure!(current.host.disconnect_session(&session), "{}", t().system.service_connection_ended);
                                    Ok(Reply::Done)
                                }
                                Request::BlockControl { account: expected, session, blocked } => {
                                    ensure!(expected == account, "{}", t().system.service_account_changed);
                                    ensure!(current.host.block_control(&session, blocked), "{}", t().system.service_connection_ended);
                                    Ok(Reply::Done)
                                }
                                Request::Retry { account: expected } => {
                                    ensure!(expected == account, "{}", t().system.service_account_changed);
                                    current.host.retry();
                                    Ok(Reply::Done)
                                }
                                Request::Retire { account: expected } => {
                                    ensure!(expected == account, "{}", t().system.service_account_changed);
                                    blocked = account;
                                    current.retire();
                                    Ok(Reply::Done)
                                }
                                _ => anyhow::bail!("{}", t().system.service_invalid_command),
                            }
                        }
                        .await
                    }
                };
                let _ = reply.send(result.unwrap_or_else(Reply::from_error));
                if restart_presence
                    && let Some(p) = presence.take()
                {
                    tracing::info!("direct-only setting changed; rebuilding the host presence");
                    p.close().await;
                    online = PresenceState::Offline;
                }
            }
            if paused()? || !vault::applies()? {
                // Nothing changes while paused: waiting snapshot requests
                // (the device center's watch) are answered at once.
                for watcher in watchers.drain(..) {
                    let _ = watcher.reply.send(Reply::Error(t().system.service_resident_paused.into()));
                }
                continue;
            }
            if client.is_none()
                && let Err(error) = crate::transport::direct::managed::take_over()
            {
                tracing::warn!(error = %format!("{error:#}"), "handed-over direct records not adopted");
            }
            let identity = Identity::load(&store, &device, &mut serverless_checked)?;
            if client.as_ref().is_some_and(|c| !identity.matches(c)) {
                if let Some(p) = probe.take() { p.cancel().await; }
                if let Some(current) = client.take() {
                    current.retire();
                    if let Some(p) = presence.take() {
                        p.close().await;
                    }
                    current.close().await;
                }
                online = PresenceState::Offline;
            }
            if client.is_none()
                && identity.generation() != blocked
                && std::time::Instant::now() >= next_start
            {
                match identity.restore(&device) {
                    Ok(c) => {

                        probe = Some(crate::session::startup::Probe::start(&c.host));
                        device_changes.reset();
                        client = Some(c);
                    }
                    Err(error) => {
                        tracing::warn!(%error, "unattended account restoration failed");
                        next_start = std::time::Instant::now() + Duration::from_secs(3);
                    }
                }
            }
            if presence.is_none()
                && let Some(c) = &client
                && probe.as_ref().is_none_or(crate::session::startup::Probe::online)
            {
                presence = Some(ActivePresence::start_host(c.clone(), PresenceMode::InProcess));
            }
            if let Some(p) = &presence {
                while let Ok(event) = p.events.try_recv() {
                    match event {
                        PresenceEvent::State(state) => {
                            if matches!(state, PresenceState::Online)
                                && !matches!(online, PresenceState::Online) {
                                device_changes.reset();
                            }
                            online = state;
                        },
                        PresenceEvent::DeviceChanged(change) => device_changes.push(change),
                        PresenceEvent::Warning(error) => {
                            tracing::warn!(%error, "unattended presence")
                        }
                        _ => (),
                    }
                }
            }
            if presence.as_ref().is_some_and(|p| p.task.is_finished()) {
                let result = presence
                    .take()
                    .unwrap()
                    .task
                    .await
                    .unwrap_or_else(|e| Err(e.into()));
                online = PresenceState::Offline;
                if let Some(p) = probe.take() { p.cancel().await; }
                if let Some(c) = client.take() {
                    if result
                        .as_ref()
                        .err()
                        .and_then(|e| e.downcast_ref::<crate::transport::signal::SignalFailure>())
                        .is_some_and(|e| {
                            matches!(e, crate::transport::signal::SignalFailure::Kicked(_))
                        })
                    {
                        blocked = c.generation();
                    }
                    c.host.retire();
                    c.close().await;
                }
                next_start =
                    std::time::Instant::now() + device.handle().startup_retry_delay().await?;
            }
            serve_watchers(&mut watchers, client.as_ref(), &device_changes, &online);
        }
        Ok(())
    }
    .await;
    initializers.abort_all();
    while initializers.join_next().await.is_some() {}
    if let Some(p) = probe.take() {
        p.cancel().await;
    }
    if let Some(c) = client {
        c.host.retire();
        if let Some(p) = presence {
            p.close().await;
        }
        c.close().await;
    }
    device.close().await;
    result
}

/// A snapshot request waiting for a change.
struct Watcher {
    ui: bool,
    device_cursor: Option<crate::account::device_change::relay::Cursor>,
    seen: Option<u64>,
    until: std::time::Instant,
    reply: tokio::sync::oneshot::Sender<Reply>,
}

/// Answer the snapshot requests whose sender's revision is out of date or
/// whose wait is over.
fn serve_watchers(
    watchers: &mut Vec<Watcher>,
    client: Option<&HostClient>,
    device_changes: &crate::account::device_change::relay::Relay,
    online: &PresenceState,
) {
    if watchers.is_empty() {
        return;
    }
    let Some(current) = client else {
        for watcher in watchers.drain(..) {
            let _ = watcher
                .reply
                .send(Reply::Error(t().system.service_account_not_restored.into()));
        }
        return;
    };
    let now = std::time::Instant::now();
    for watcher in std::mem::take(watchers) {
        if watcher.reply.is_closed() {
            continue;
        }
        if watcher.ui {
            current.host.assistance.touch_ui();
        }
        let state = snapshot(current, device_changes, online, watcher.device_cursor.as_ref());
        if watcher.seen != Some(state.revision) || now >= watcher.until {
            let _ = watcher.reply.send(Reply::Snapshot(Box::new(state)));
        } else {
            watchers.push(watcher);
        }
    }
}
