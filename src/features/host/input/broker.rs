//! One protected service boundary; physical state remains in the session agent.
use super::{
    engine::{Engine, Geometry},
    rebind::{
        AgentBackend, BrokerReply as Reply, BrokerRequest as Request, BrokerSession, CallerMode,
    },
    wire::Event,
};
use crate::i18n::t;
use crate::platform::windows::host_service::{
    pipe::{NAME, Pipe},
    process, vault,
};
use anyhow::{Result, ensure};
use std::time::{Duration, Instant};

const REMOTE_EXCHANGE_TIMEOUT: Duration = Duration::from_millis(2500);
const AGENT_EXCHANGE_TIMEOUT: Duration = Duration::from_millis(500);
const AGENT_TEARDOWN_TIMEOUT: Duration = Duration::from_millis(250);
const CROSS_SESSION_IDLE_LEASE: Duration = Duration::from_secs(3);

/// Finish framing even when the input generation is revoked. A Release queued
/// behind the request cancels the agent's remaining transitions; drain both
/// replies before reusing the pipe. Only a real I/O failure poisons the channel.
fn exchange_timeout(
    pipe: &Pipe,
    request: &Request,
    timeout: Duration,
    permitted: impl Fn() -> bool,
) -> Result<Reply> {
    use std::cell::{Cell, RefCell};
    pipe.send(request, || true)?;
    let cancelled = Cell::new(false);
    let failure = RefCell::new(None);
    let poll = || {
        if !permitted() && !cancelled.replace(true) {
            if let Err(error) = pipe.send(&Request::Release, || true) {
                *failure.borrow_mut() = Some(error);
            }
        }
        failure.borrow().is_none()
    };
    ensure!(poll(), "{}", t().features.input_cancel_send_failed);
    let reply = pipe.receive_timeout(timeout, &poll);
    let _ = poll();
    if let Some(error) = failure.into_inner() {
        return Err(error);
    }
    let mut reply: Reply = reply?;
    if cancelled.get() {
        reply = pipe.receive_timeout(timeout, || true)?;
        reply.sas = false;
        if reply.error.is_none() {
            reply.error = Some(t().features.input_cancelled.into());
        }
    }
    Ok(reply)
}
pub(crate) struct Remote {
    pipe: Pipe,
    backend: String,
    last: Instant,
    failed: bool,
    geometry: Option<Geometry>,
}
impl Remote {
    pub fn connect(permitted: impl Fn() -> bool) -> Result<Option<Self>> {
        let Some(pipe) = Pipe::client(&NAME)? else {
            return Ok(None);
        };
        let pid = pipe.peer_pid(false)?;
        if let Err(error) = crate::platform::windows::host_service::install::verify_running(pid) {
            if error.is::<crate::platform::windows::host_service::install::NeedsUpdate>() {
                return Ok(None);
            }
            return Err(error);
        }
        pipe.send(
            &Request::Hello {
                origin: std::process::id(),
            },
            &permitted,
        )?;
        let reply: Reply = pipe.receive_timeout(Duration::from_secs(10), &permitted)?;
        if let Some(error) = reply.error {
            anyhow::bail!(error)
        }
        Ok(Some(Self {
            pipe,
            backend: reply.backend,
            last: Instant::now(),
            failed: false,
            geometry: None,
        }))
    }
    pub fn backend(&self) -> &str {
        &self.backend
    }
    pub fn healthy(&self) -> bool {
        !self.failed
    }
    fn request(&mut self, request: Request, permitted: impl Fn() -> bool) -> Result<()> {
        ensure!(
            !self.failed,
            "{}",
            t().features.input_service_connection_lost
        );
        ensure!(permitted(), "{}", t().features.input_cancelled);
        let result = exchange_timeout(&self.pipe, &request, REMOTE_EXCHANGE_TIMEOUT, permitted);
        // A lost response does not authorize replaying the command through another
        // backend. Disconnect is the only recovery for this input generation.
        match result {
            Ok(reply) => {
                self.last = Instant::now();
                self.backend = reply.backend;
                if let Some(error) = reply.error {
                    anyhow::bail!(error)
                }
                Ok(())
            }
            Err(error) => {
                self.failed = true;
                Err(error)
            }
        }
    }
    pub fn apply(
        &mut self,
        events: Vec<Event>,
        geometry: Geometry,
        hold: Duration,
        permitted: impl Fn() -> bool,
    ) -> Result<()> {
        self.request(
            Request::Input {
                events,
                geometry,
                hold,
            },
            permitted,
        )
    }
    pub fn release(&mut self) -> Result<()> {
        self.request(Request::Release, || true)
    }
    pub fn synchronize(&mut self, geometry: Geometry) -> Result<()> {
        if self.geometry.as_ref() != Some(&geometry) {
            self.request(Request::Sync(geometry.clone()), || true)?;
            self.geometry = Some(geometry);
        }
        Ok(())
    }
    pub fn tick(&mut self) -> Result<()> {
        if self.last.elapsed() >= Duration::from_millis(100) {
            self.request(Request::Alive, || true)?;
        }
        Ok(())
    }
}
impl Drop for Remote {
    fn drop(&mut self) {
        if !self.failed {
            let _ = self.pipe.send(&Request::Close, || true);
        }
    }
}

fn service_pid() -> Result<u32> {
    use windows::{Win32::System::Services::*, core::w};
    unsafe {
        let manager = OpenSCManagerW(None, None, SC_MANAGER_CONNECT)?;
        let service = OpenServiceW(manager, w!("FarwingHostService"), SERVICE_QUERY_STATUS);
        let _ = CloseServiceHandle(manager);
        let service = service?;
        let mut state = SERVICE_STATUS_PROCESS::default();
        let mut needed = 0;
        let bytes = std::slice::from_raw_parts_mut(
            (&mut state as *mut SERVICE_STATUS_PROCESS).cast(),
            std::mem::size_of_val(&state),
        );
        let result =
            QueryServiceStatusEx(service, SC_STATUS_PROCESS_INFO, Some(bytes), &mut needed);
        let _ = CloseServiceHandle(service);
        result?;
        ensure!(
            state.dwCurrentState == SERVICE_RUNNING,
            "{}",
            t().features.input_service_not_running
        );
        Ok(state.dwProcessId)
    }
}

/// Runs in the active Windows session under a service-created SYSTEM token.
/// A private SYSTEM-only pipe and the launching process identity own its lifetime.
pub(crate) fn agent(name: &str, parent: u32) -> Result<()> {
    ensure!(
        name.starts_with(&crate::product::pipe_name("Input.Agent.")) && name.len() < 200,
        "输入会话管道无效"
    );
    ensure!(service_pid()? == parent, "输入会话父进程无效");
    process::verify_image(parent)?;
    let pipe = Pipe::client(name)?
        .ok_or_else(|| anyhow::anyhow!("{}", t().features.input_session_ended))?;
    ensure!(pipe.peer_pid(false)? == parent, "输入会话服务身份无效");
    let session = process::session(std::process::id())?;
    let hardware =
        session == unsafe { windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId() };
    let permitted = || {
        process::active_session() == session
            && pipe.queued_bytes().is_ok()
            && (!hardware
                || session
                    == unsafe {
                        windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId()
                    })
    };
    let Request::Hello { origin } = pipe.receive(permitted)? else {
        anyhow::bail!("缺少输入会话握手")
    };
    let mut engine = Engine::new(hardware, origin, true)?;
    pipe.send(
        &Reply {
            backend: engine.backend().into(),
            error: None,
            sas: false,
        },
        permitted,
    )?;
    let mut last = Instant::now();
    while permitted() && last.elapsed() < Duration::from_millis(500) {
        if !pipe.available()? {
            engine.tick()?;
            continue;
        }
        let request: Request = pipe.receive(permitted)?;
        let close = matches!(request, Request::Close);
        let result = match request {
            Request::Input {
                events,
                geometry,
                hold,
            } => {
                ensure!(
                    !events.is_empty() && events.len() <= super::MAX_BATCH,
                    "输入批次长度无效"
                );
                for event in &events {
                    event.validate()?;
                }
                geometry.validate()?;
                engine.hold_timeout(hold);
                // The broker is request/response serialized. Extra incoming data
                // during execution is its cancellation/close request.
                let count = events.len();
                let started = Instant::now();
                let result = events.into_iter().try_for_each(|event| {
                    engine.apply(event, geometry.clone(), || {
                        permitted() && pipe.queued_bytes().is_ok_and(|n| n == 0)
                    })
                });
                if started.elapsed() >= Duration::from_millis(100) {
                    tracing::warn!(
                        events = count,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "host input agent execution stalled"
                    );
                }
                result
            }
            Request::Release | Request::Close => engine.release(),
            Request::Alive => engine.tick(),
            Request::Sync(geometry) => {
                geometry.validate()?;
                engine.synchronize(geometry)
            }
            Request::Hello { .. } => {
                anyhow::bail!("输入会话请求无效")
            }
        };
        if result.is_err() {
            let _ = engine.release();
        }
        pipe.send(
            &Reply {
                backend: engine.backend().into(),
                error: result.err().map(|e| e.to_string()),
                sas: engine.take_sas(),
            },
            permitted,
        )?;
        // A slow Windows input call is not a silent/disconnected client.
        // Start the idle lease only after its serialized reply is delivered.
        last = Instant::now();
        if close {
            break;
        }
    }
    engine.release()
}

struct ActiveAgent {
    session: u32,
    agent: process::Agent,
    pipe: Pipe,
}

struct WindowsAgentBackend<'a, F> {
    client_pipe: &'a Pipe,
    service_permitted: &'a F,
}

impl<F: Fn() -> bool> AgentBackend for WindowsAgentBackend<'_, F> {
    type Agent = ActiveAgent;

    fn active_session(&mut self) -> u32 {
        process::active_session()
    }

    fn spawn(&mut self, session: u32, origin: u32) -> Result<(Self::Agent, Reply)> {
        ensure!(session != u32::MAX, "{}", t().system.service_no_windows_session);
        let name = crate::product::pipe_name(&format!("Input.Agent.{}", uuid::Uuid::new_v4()));
        let agent_pipe = Pipe::server(&name, false)?;
        let agent = process::Agent::start(session, &name)?;
        let started = Instant::now();
        let ready = || {
            (self.service_permitted)()
                && agent.alive()
                && process::active_session() == session
                && started.elapsed() < Duration::from_secs(10)
        };
        agent_pipe.accept(ready)?;
        ensure!(
            agent_pipe.peer_pid(true)? == agent.pid
                && agent_pipe.peer_session(true)? == session,
            "输入会话进程身份无效"
        );
        agent_pipe.send(&Request::Hello { origin }, ready)?;
        let reply: Reply = agent_pipe.receive_timeout(Duration::from_secs(2), ready)?;
        Ok((
            ActiveAgent {
                session,
                agent,
                pipe: agent_pipe,
            },
            reply,
        ))
    }

    fn agent_session(&self, agent: &Self::Agent) -> u32 {
        agent.session
    }

    fn agent_alive(&self, agent: &Self::Agent) -> bool {
        agent.agent.alive() && agent.pipe.queued_bytes().is_ok()
    }

    fn exchange(
        &mut self,
        agent: &mut Self::Agent,
        request: &Request,
        cancellable_input: bool,
    ) -> Result<Reply> {
        exchange_timeout(&agent.pipe, request, AGENT_EXCHANGE_TIMEOUT, || {
            (self.service_permitted)()
                && agent.agent.alive()
                && process::active_session() == agent.session
                && (!cancellable_input || self.client_pipe.queued_bytes().is_ok_and(|n| n == 0))
        })
    }

    fn release_and_close(&mut self, agent: Self::Agent) {
        // Explicitly release held keys/buttons before closing so session
        // switches never leave sticky modifiers or mouse buttons behind.
        if agent.agent.alive() {
            let _ = agent.pipe.send(&Request::Release, || agent.agent.alive());
            let _ = agent
                .pipe
                .receive_timeout::<Reply>(AGENT_TEARDOWN_TIMEOUT, || agent.agent.alive());
            let _ = agent.pipe.send(&Request::Close, || agent.agent.alive());
            let _ = agent
                .pipe
                .receive_timeout::<Reply>(AGENT_TEARDOWN_TIMEOUT, || agent.agent.alive());
        }
        drop(agent);
    }

    fn send_sas(&mut self) -> Result<()> {
        crate::platform::windows::host_service::service::secure_attention()
    }
}

pub(crate) fn serve(pipe: Pipe, permitted: impl Fn() -> bool) -> Result<()> {
    let pid = pipe.peer_pid(true)?;
    let caller_session = pipe.peer_session(true)?;
    ensure!(
        process::session(pid)? == caller_session,
        "输入请求会话身份不匹配"
    );
    let mode = if caller_session == 0 {
        process::verify_image(pid)?;
        ensure!(
            vault::is_host_process(pid)?,
            "输入跨会话通道仅接受后台服务核心进程"
        );
        CallerMode::Session0HostCore
    } else {
        crate::platform::windows::host_service::install::verify_client(pid)?;
        ensure!(
            caller_session == process::active_session(),
            "输入请求不属于当前Windows会话"
        );
        CallerMode::SameSession(caller_session)
    };
    let client_permitted = || {
        permitted()
            && pipe.queued_bytes().is_ok()
            && match mode {
                CallerMode::SameSession(s) => process::active_session() == s,
                CallerMode::Session0HostCore => true,
            }
    };
    let first = pipe.receive::<Request>(&client_permitted)?;
    let Request::Hello { origin } = first else {
        anyhow::bail!("缺少被控服务握手")
    };
    ensure!(origin == pid, "输入来源进程不匹配");

    let mut backend = WindowsAgentBackend {
        client_pipe: &pipe,
        service_permitted: &client_permitted,
    };
    let (mut session, hello_reply) = BrokerSession::start(&mut backend, mode, origin)?;
    pipe.send(&hello_reply, &client_permitted)?;

    let idle_lease = if session.is_cross_session() {
        CROSS_SESSION_IDLE_LEASE
    } else {
        Duration::from_millis(500)
    };
    let mut last = Instant::now();
    let result = (|| -> Result<()> {
        while client_permitted() && last.elapsed() < idle_lease {
            if !pipe.available()? {
                if !session.poll_idle(&mut backend)? {
                    break;
                }
                continue;
            }
            let request: Request = pipe.receive(&client_permitted)?;
            let (reply, close) = session.handle(&mut backend, request, &client_permitted)?;
            pipe.send(&reply, &client_permitted)?;
            last = Instant::now();
            if close {
                break;
            }
        }
        Ok(())
    })();
    session.shutdown(&mut backend);
    result
}
