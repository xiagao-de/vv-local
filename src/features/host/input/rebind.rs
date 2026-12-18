//! Cross-session input broker state machine.
//!
//! - Interactive / legacy callers (`CallerMode::SameSession(s)`) remain strictly
//!   confined to their own Windows session: leaving `s` ends the broker pipe.
//! - Verified Session 0 `host-core` (`CallerMode::Session0HostCore`) keeps a
//!   single long-lived broker pipe across console session switches, lock/unlock,
//!   and `input-agent` restarts. Before switching away from an old agent, the
//!   broker always sends `Release` + `Close` to prevent stuck keys/buttons, never
//!   replays an interrupted `Input` batch onto a new session, and automatically
//!   replays `Sync(last_geometry)` to every newly attached `input-agent`.

use super::{Geometry, wire::Event};
use crate::i18n::t;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) enum BrokerRequest {
    Hello {
        origin: u32,
    },
    Input {
        events: Vec<Event>,
        geometry: Geometry,
        /// The owner's held-key timeout.
        hold: Duration,
    },
    Release,
    Alive,
    Sync(Geometry),
    Close,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BrokerReply {
    pub backend: String,
    pub error: Option<String>,
    pub sas: bool,
}

impl BrokerReply {
    pub(crate) fn ok(backend: impl Into<String>) -> Self {
        Self {
            backend: backend.into(),
            error: None,
            sas: false,
        }
    }

    pub(crate) fn err(backend: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            backend: backend.into(),
            error: Some(message.into()),
            sas: false,
        }
    }
}

/// Authorization scope of a connected input broker client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CallerMode {
    /// Interactive or legacy `host-resident` caller in session `s`: strictly
    /// confined to `s` and terminated if `active_session()` leaves `s`.
    SameSession(u32),
    /// Authenticated Session 0 `host-core` (`LocalService` + Service SID,
    /// matching service binary): permitted to hot-rebind across active sessions.
    Session0HostCore,
}

/// Platform operations driven by [`BrokerSession`].
pub(crate) trait AgentBackend {
    type Agent;

    fn active_session(&mut self) -> u32;
    fn spawn(&mut self, session: u32, origin: u32) -> Result<(Self::Agent, BrokerReply)>;
    fn agent_session(&self, agent: &Self::Agent) -> u32;
    fn agent_alive(&self, agent: &Self::Agent) -> bool;
    fn exchange(
        &mut self,
        agent: &mut Self::Agent,
        request: &BrokerRequest,
        cancellable_input: bool,
    ) -> Result<BrokerReply>;
    /// Force-release held keys/buttons and close `agent` before teardown.
    fn release_and_close(&mut self, agent: Self::Agent);
    fn send_sas(&mut self) -> Result<()>;
}

const TRANSITIONING_BACKEND: &str = "transitioning";
const CRASH_RESPAWN_BACKOFF: Duration = Duration::from_millis(200);

pub(crate) struct BrokerSession<B: AgentBackend> {
    mode: CallerMode,
    origin: u32,
    agent: Option<B::Agent>,
    last_geometry: Option<Geometry>,
    last_backend: String,
    next_spawn_after: Option<Instant>,
    last_failed_session: Option<u32>,
}

impl<B: AgentBackend> BrokerSession<B> {
    /// Start a broker session after the client's `Hello { origin }` has been
    /// verified and return the initial `Hello` reply.
    pub(crate) fn start(
        backend: &mut B,
        mode: CallerMode,
        origin: u32,
    ) -> Result<(Self, BrokerReply)> {
        let mut session = Self {
            mode,
            origin,
            agent: None,
            last_geometry: None,
            last_backend: TRANSITIONING_BACKEND.into(),
            next_spawn_after: None,
            last_failed_session: None,
        };
        let reply = match mode {
            CallerMode::SameSession(expected) => {
                ensure!(
                    backend.active_session() == expected,
                    "输入请求不属于当前Windows会话"
                );
                let (agent, reply) = backend.spawn(expected, origin)?;
                session.last_backend = reply.backend.clone();
                session.agent = Some(agent);
                reply
            }
            CallerMode::Session0HostCore => {
                let active = backend.active_session();
                if active == u32::MAX {
                    BrokerReply::ok(TRANSITIONING_BACKEND)
                } else {
                    match backend.spawn(active, origin) {
                        Ok((agent, reply)) => {
                            session.last_backend = reply.backend.clone();
                            session.agent = Some(agent);
                            reply
                        }
                        Err(error) => {
                            tracing::warn!(
                                session = active,
                                %error,
                                "initial session0 input-agent spawn deferred"
                            );
                            session.record_spawn_failure(active);
                            BrokerReply::ok(TRANSITIONING_BACKEND)
                        }
                    }
                }
            }
        };
        Ok((session, reply))
    }

    pub(crate) fn is_cross_session(&self) -> bool {
        matches!(self.mode, CallerMode::Session0HostCore)
    }

    /// Periodic maintenance while no client request is arriving.
    /// Returns `Ok(false)` when a `SameSession` caller must terminate.
    pub(crate) fn poll_idle(&mut self, backend: &mut B) -> Result<bool> {
        let active = backend.active_session();
        match self.mode {
            CallerMode::SameSession(expected) => {
                let alive = self
                    .agent
                    .as_ref()
                    .is_some_and(|agent| backend.agent_alive(agent));
                Ok(active == expected && alive)
            }
            CallerMode::Session0HostCore => {
                self.reconcile_agent(backend, active);
                if self.agent.is_none() && active != u32::MAX && self.can_spawn(active) {
                    let _ = self.attach_agent(backend, active);
                }
                Ok(true)
            }
        }
    }

    /// Handle one client request. Returns `(reply, should_close)`.
    pub(crate) fn handle(
        &mut self,
        backend: &mut B,
        request: BrokerRequest,
        sas_permitted: impl Fn() -> bool,
    ) -> Result<(BrokerReply, bool)> {
        if matches!(request, BrokerRequest::Hello { .. }) {
            anyhow::bail!("输入会话请求无效");
        }
        if let BrokerRequest::Sync(geometry) = &request {
            self.last_geometry = Some(geometry.clone());
        }
        match self.mode {
            CallerMode::SameSession(expected) => {
                ensure!(
                    backend.active_session() == expected,
                    "输入请求不属于当前Windows会话"
                );
                let close = matches!(request, BrokerRequest::Close);
                let is_input = matches!(request, BrokerRequest::Input { .. });
                let agent = self
                    .agent
                    .as_mut()
                    .ok_or_else(|| anyhow::anyhow!("{}", t().features.input_session_ended))?;
                ensure!(
                    backend.agent_alive(agent),
                    "{}",
                    t().features.input_session_ended
                );
                let mut reply = backend.exchange(agent, &request, is_input)?;
                self.finish_sas(backend, &mut reply, &sas_permitted)?;
                self.last_backend = reply.backend.clone();
                if close {
                    self.detach_agent(backend);
                }
                Ok((reply, close))
            }
            CallerMode::Session0HostCore => self.handle_cross_session(backend, request, sas_permitted),
        }
    }

    /// Cleanly release and close any currently attached agent.
    pub(crate) fn shutdown(&mut self, backend: &mut B) {
        self.detach_agent(backend);
    }

    fn handle_cross_session(
        &mut self,
        backend: &mut B,
        request: BrokerRequest,
        sas_permitted: impl Fn() -> bool,
    ) -> Result<(BrokerReply, bool)> {
        if matches!(request, BrokerRequest::Close) {
            self.detach_agent(backend);
            return Ok((BrokerReply::ok(self.last_backend.clone()), true));
        }

        let active = backend.active_session();
        let is_input = matches!(request, BrokerRequest::Input { .. });
        let detached = self.reconcile_agent(backend, active);

        // Never replay an `Input` batch that originated before a session switch
        // onto a different Windows session. Rebind in the background and return
        // a non-fatal reply so the host-core pipe stays healthy.
        if detached && is_input {
            if active != u32::MAX && self.can_spawn(active) {
                let _ = self.attach_agent(backend, active);
            }
            return Ok((
                BrokerReply::err(self.last_backend.clone(), "桌面会话已切换，输入已重置"),
                false,
            ));
        }

        if self.agent.is_none() {
            if active == u32::MAX {
                return Ok((self.transition_reply(&request), false));
            }
            if !self.can_spawn(active) || self.attach_agent(backend, active).is_err() {
                return Ok((self.transition_reply(&request), false));
            }
            // If `request` was `Sync`, `attach_agent` already replayed `self.last_geometry`
            // (which is this exact geometry).
            if matches!(request, BrokerRequest::Sync(_)) {
                return Ok((BrokerReply::ok(self.last_backend.clone()), false));
            }
        }

        let exchange_result = {
            let agent = self.agent.as_mut().expect("agent attached above");
            backend.exchange(agent, &request, is_input)
        };

        match exchange_result {
            Ok(mut reply) => {
                if let BrokerRequest::Input { geometry, .. } = &request {
                    self.last_geometry = Some(geometry.clone());
                }
                self.finish_sas(backend, &mut reply, &sas_permitted)?;
                self.last_backend = reply.backend.clone();
                Ok((reply, false))
            }
            Err(error) => {
                tracing::info!(%error, "session0 input-agent exchange interrupted; rebinding");
                self.detach_agent(backend);
                let active_after = backend.active_session();
                if active_after != u32::MAX && self.can_spawn(active_after) {
                    let _ = self.attach_agent(backend, active_after);
                }
                if is_input {
                    Ok((
                        BrokerReply::err(self.last_backend.clone(), "桌面会话已切换，输入已重置"),
                        false,
                    ))
                } else {
                    Ok((BrokerReply::ok(self.last_backend.clone()), false))
                }
            }
        }
    }

    fn transition_reply(&self, request: &BrokerRequest) -> BrokerReply {
        match request {
            BrokerRequest::Input { .. } => {
                BrokerReply::err(self.last_backend.clone(), "桌面会话切换中，请稍候")
            }
            BrokerRequest::Release | BrokerRequest::Alive | BrokerRequest::Sync(_) => {
                BrokerReply::ok(self.last_backend.clone())
            }
            BrokerRequest::Hello { .. } | BrokerRequest::Close => {
                BrokerReply::ok(self.last_backend.clone())
            }
        }
    }

    fn finish_sas(
        &self,
        backend: &mut B,
        reply: &mut BrokerReply,
        sas_permitted: &impl Fn() -> bool,
    ) -> Result<()> {
        if reply.sas {
            reply.sas = false;
            ensure!(sas_permitted(), "{}", t().features.input_sas_revoked);
            if let Err(error) = backend.send_sas() {
                reply.error = Some(error.to_string());
            }
        }
        Ok(())
    }

    /// Detach the current agent if the active session changed or the agent died.
    /// Returns `true` if an existing agent was detached.
    fn reconcile_agent(&mut self, backend: &mut B, active: u32) -> bool {
        if self.last_failed_session.is_some_and(|s| s != active) {
            // A real session change clears crash-loop backoff from the old session.
            self.next_spawn_after = None;
            self.last_failed_session = None;
        }
        let stale = self.agent.as_ref().is_some_and(|agent| {
            backend.agent_session(agent) != active || !backend.agent_alive(agent)
        });
        if stale {
            self.detach_agent(backend);
            true
        } else {
            false
        }
    }

    fn detach_agent(&mut self, backend: &mut B) {
        if let Some(agent) = self.agent.take() {
            backend.release_and_close(agent);
        }
        if self.is_cross_session() {
            self.last_backend = TRANSITIONING_BACKEND.into();
        }
    }

    fn can_spawn(&self, session: u32) -> bool {
        if self.last_failed_session != Some(session) {
            return true;
        }
        self.next_spawn_after
            .is_none_or(|deadline| Instant::now() >= deadline)
    }

    fn record_spawn_failure(&mut self, session: u32) {
        self.last_failed_session = Some(session);
        self.next_spawn_after = Some(Instant::now() + CRASH_RESPAWN_BACKOFF);
    }

    fn attach_agent(&mut self, backend: &mut B, session: u32) -> Result<()> {
        match backend.spawn(session, self.origin) {
            Ok((mut agent, reply)) => {
                self.last_failed_session = None;
                self.next_spawn_after = None;
                self.last_backend = reply.backend;
                if let Some(geometry) = self.last_geometry.clone() {
                    if let Err(error) =
                        backend.exchange(&mut agent, &BrokerRequest::Sync(geometry), false)
                    {
                        tracing::warn!(session, %error, "input-agent geometry sync replay failed");
                        backend.release_and_close(agent);
                        self.record_spawn_failure(session);
                        return Err(error);
                    }
                }
                self.agent = Some(agent);
                Ok(())
            }
            Err(error) => {
                tracing::warn!(session, %error, "input-agent rebind failed");
                self.record_spawn_failure(session);
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::host::input::Screen;
    use std::collections::BTreeMap;

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Op {
        Spawn { id: usize, session: u32 },
        Exchange { id: usize, session: u32, kind: &'static str },
        ReleaseAndClose { id: usize, session: u32 },
        SendSas,
    }

    struct FakeAgent {
        id: usize,
        session: u32,
        alive: bool,
        synced: Vec<Geometry>,
    }

    struct FakeBackend {
        active: u32,
        next_id: usize,
        ops: Vec<Op>,
        fail_spawn_sessions: Vec<u32>,
        fail_next_exchange: bool,
        next_reply_sas: bool,
        sas_error: Option<String>,
        synced_by_agent: BTreeMap<usize, Vec<Geometry>>,
    }

    impl FakeBackend {
        fn new(active: u32) -> Self {
            Self {
                active,
                next_id: 1,
                ops: Vec::new(),
                fail_spawn_sessions: Vec::new(),
                fail_next_exchange: false,
                next_reply_sas: false,
                sas_error: None,
                synced_by_agent: BTreeMap::new(),
            }
        }
    }

    impl AgentBackend for FakeBackend {
        type Agent = FakeAgent;

        fn active_session(&mut self) -> u32 {
            self.active
        }

        fn spawn(&mut self, session: u32, _origin: u32) -> Result<(Self::Agent, BrokerReply)> {
            if self.fail_spawn_sessions.contains(&session) {
                anyhow::bail!("spawn denied for session {session}");
            }
            let id = self.next_id;
            self.next_id += 1;
            self.ops.push(Op::Spawn { id, session });
            let agent = FakeAgent {
                id,
                session,
                alive: true,
                synced: Vec::new(),
            };
            Ok((agent, BrokerReply::ok(format!("hid-s{session}"))))
        }

        fn agent_session(&self, agent: &Self::Agent) -> u32 {
            agent.session
        }

        fn agent_alive(&self, agent: &Self::Agent) -> bool {
            agent.alive
        }

        fn exchange(
            &mut self,
            agent: &mut Self::Agent,
            request: &BrokerRequest,
            _cancellable_input: bool,
        ) -> Result<BrokerReply> {
            let kind = match request {
                BrokerRequest::Hello { .. } => "Hello",
                BrokerRequest::Input { .. } => "Input",
                BrokerRequest::Release => "Release",
                BrokerRequest::Alive => "Alive",
                BrokerRequest::Sync(_) => "Sync",
                BrokerRequest::Close => "Close",
            };
            self.ops.push(Op::Exchange {
                id: agent.id,
                session: agent.session,
                kind,
            });
            if self.fail_next_exchange {
                self.fail_next_exchange = false;
                agent.alive = false;
                anyhow::bail!("agent pipe disconnected mid-request");
            }
            if let BrokerRequest::Sync(geom) = request {
                agent.synced.push(geom.clone());
                self.synced_by_agent
                    .entry(agent.id)
                    .or_default()
                    .push(geom.clone());
            }
            let sas = std::mem::take(&mut self.next_reply_sas);
            Ok(BrokerReply {
                backend: format!("hid-s{}", agent.session),
                error: None,
                sas,
            })
        }

        fn release_and_close(&mut self, agent: Self::Agent) {
            self.ops.push(Op::ReleaseAndClose {
                id: agent.id,
                session: agent.session,
            });
        }

        fn send_sas(&mut self) -> Result<()> {
            self.ops.push(Op::SendSas);
            if let Some(err) = self.sas_error.take() {
                anyhow::bail!(err);
            }
            Ok(())
        }
    }

    fn sample_geometry(width: u32, height: u32) -> Geometry {
        Geometry {
            current: 0,
            screens: vec![Screen {
                id: 0,
                left: 0,
                top: 0,
                width,
                height,
            }],
        }
    }

    fn key_down(usage: u32) -> BrokerRequest {
        BrokerRequest::Input {
            events: vec![Event::Key {
                usage,
                down: true,
                repeat: false,
            }],
            geometry: sample_geometry(1920, 1080),
            hold: Duration::from_millis(200),
        }
    }

    #[test]
    fn session_switch_releases_old_agent_before_spawning_new_and_replays_sync() {
        let mut backend = FakeBackend::new(1);
        let (mut session, hello) =
            BrokerSession::start(&mut backend, CallerMode::Session0HostCore, 4242).unwrap();
        assert_eq!(hello.backend, "hid-s1");
        assert!(hello.error.is_none());

        let geom = sample_geometry(2560, 1440);
        let (reply, close) = session
            .handle(&mut backend, BrokerRequest::Sync(geom.clone()), || true)
            .unwrap();
        assert!(!close);
        assert!(reply.error.is_none());
        assert_eq!(backend.synced_by_agent.get(&1), Some(&vec![geom.clone()]));

        // Switch active console from Session 1 to Session 2.
        backend.active = 2;
        assert!(session.poll_idle(&mut backend).unwrap());

        // Verify strict ordering: old agent 1 released & closed BEFORE agent 2 spawned,
        // and Sync(geom) replayed to agent 2 automatically.
        let release_idx = backend
            .ops
            .iter()
            .position(|op| *op == Op::ReleaseAndClose { id: 1, session: 1 })
            .expect("old agent must be released and closed");
        let spawn2_idx = backend
            .ops
            .iter()
            .position(|op| *op == Op::Spawn { id: 2, session: 2 })
            .expect("new agent must spawn in session 2");
        let sync2_idx = backend
            .ops
            .iter()
            .position(|op| {
                *op == Op::Exchange {
                    id: 2,
                    session: 2,
                    kind: "Sync",
                }
            })
            .expect("geometry Sync must be replayed on new agent");
        assert!(release_idx < spawn2_idx);
        assert!(spawn2_idx < sync2_idx);
        assert_eq!(backend.synced_by_agent.get(&2), Some(&vec![geom]));

        // Subsequent input routes directly to Session 2 without error.
        let (reply, close) = session
            .handle(&mut backend, key_down(0x0007_0004), || true)
            .unwrap();
        assert!(!close);
        assert_eq!(reply.backend, "hid-s2");
        assert!(reply.error.is_none());
        assert_eq!(
            backend.ops.last(),
            Some(&Op::Exchange {
                id: 2,
                session: 2,
                kind: "Input",
            })
        );
    }

    #[test]
    fn input_during_session_switch_is_never_replayed_to_new_session() {
        let mut backend = FakeBackend::new(1);
        let (mut session, _) =
            BrokerSession::start(&mut backend, CallerMode::Session0HostCore, 100).unwrap();
        let geom = sample_geometry(1920, 1080);
        session
            .handle(&mut backend, BrokerRequest::Sync(geom.clone()), || true)
            .unwrap();

        // Session switches right before an Input batch from Session 1 arrives.
        backend.active = 2;
        let (reply, close) = session
            .handle(&mut backend, key_down(0x0007_00e1), || true)
            .unwrap();
        assert!(!close);
        assert!(
            reply.error.is_some(),
            "stale session-1 input must return non-fatal reset error"
        );
        // Agent 1 must have been released, agent 2 spawned and synced,
        // and NO Input exchange may have occurred on agent 2!
        assert!(backend
            .ops
            .contains(&Op::ReleaseAndClose { id: 1, session: 1 }));
        assert!(backend.ops.contains(&Op::Spawn { id: 2, session: 2 }));
        assert_eq!(backend.synced_by_agent.get(&2), Some(&vec![geom]));
        assert!(
            !backend.ops.iter().any(|op| {
                *op == Op::Exchange {
                    id: 2,
                    session: 2,
                    kind: "Input",
                }
            }),
            "Session 1 input must NEVER be replayed onto Session 2"
        );

        // Also verify mid-exchange interruption does not replay onto new session.
        backend.fail_next_exchange = true;
        backend.active = 3;
        // Force mid-exchange failure while agent 2 still thought session was 2 by
        // keeping active == 2 during dispatch, then failing exchange.
        backend.active = 2;
        let (reply, close) = session
            .handle(&mut backend, key_down(0x0007_0005), || true)
            .unwrap();
        assert!(!close);
        assert!(reply.error.is_some());
        assert!(backend
            .ops
            .contains(&Op::ReleaseAndClose { id: 2, session: 2 }));
        assert!(backend.ops.contains(&Op::Spawn { id: 3, session: 2 }));
        assert!(
            !backend.ops.iter().any(|op| {
                *op == Op::Exchange {
                    id: 3,
                    session: 2,
                    kind: "Input",
                }
            }),
            "interrupted input batch must not be replayed onto respawned agent"
        );
    }

    #[test]
    fn transient_u32_max_console_detach_keeps_pipe_alive_and_rebinds() {
        let mut backend = FakeBackend::new(1);
        let (mut session, _) =
            BrokerSession::start(&mut backend, CallerMode::Session0HostCore, 77).unwrap();

        // Console detaches (u32::MAX) during session switch.
        backend.active = u32::MAX;
        assert!(session.poll_idle(&mut backend).unwrap());
        assert!(backend
            .ops
            .contains(&Op::ReleaseAndClose { id: 1, session: 1 }));

        // Alive, Release, and Sync all succeed non-fatally during u32::MAX.
        let (alive, close) = session
            .handle(&mut backend, BrokerRequest::Alive, || true)
            .unwrap();
        assert!(!close && alive.error.is_none() && alive.backend == TRANSITIONING_BACKEND);

        let geom = sample_geometry(3840, 2160);
        let (sync, close) = session
            .handle(&mut backend, BrokerRequest::Sync(geom.clone()), || true)
            .unwrap();
        assert!(!close && sync.error.is_none());

        let (rel, close) = session
            .handle(&mut backend, BrokerRequest::Release, || true)
            .unwrap();
        assert!(!close && rel.error.is_none());

        // Input during u32::MAX is safely rejected without breaking the pipe.
        let (inp, close) = session
            .handle(&mut backend, key_down(0x0007_0004), || true)
            .unwrap();
        assert!(!close && inp.error.is_some());

        // Console attaches to Session 2 -> agent 2 spawns and gets cached 4K geometry!
        backend.active = 2;
        let (alive2, close) = session
            .handle(&mut backend, BrokerRequest::Alive, || true)
            .unwrap();
        assert!(!close && alive2.error.is_none() && alive2.backend == "hid-s2");
        assert_eq!(backend.synced_by_agent.get(&2), Some(&vec![geom]));
    }

    #[test]
    fn same_session_caller_is_strictly_forbidden_from_cross_session_rebind() {
        let mut backend = FakeBackend::new(1);
        let (mut session, hello) =
            BrokerSession::start(&mut backend, CallerMode::SameSession(1), 500).unwrap();
        assert_eq!(hello.backend, "hid-s1");

        // Active console switches to Session 2 -> interactive Session 1 caller MUST stop.
        backend.active = 2;
        assert!(!session.poll_idle(&mut backend).unwrap());
        assert!(
            session
                .handle(&mut backend, BrokerRequest::Alive, || true)
                .is_err()
        );
        assert!(
            !backend.ops.iter().any(|op| matches!(op, Op::Spawn { session: 2, .. })),
            "SameSession(1) caller must never spawn an agent in Session 2"
        );
    }

    #[test]
    fn sas_forwarding_works_after_rebind_and_honors_revocation() {
        let mut backend = FakeBackend::new(1);
        let (mut session, _) =
            BrokerSession::start(&mut backend, CallerMode::Session0HostCore, 88).unwrap();

        backend.active = 2;
        assert!(session.poll_idle(&mut backend).unwrap());

        backend.next_reply_sas = true;
        let (reply, close) = session
            .handle(&mut backend, key_down(0x0007_0004), || true)
            .unwrap();
        assert!(!close);
        assert!(!reply.sas, "sas flag must be consumed by broker");
        assert!(reply.error.is_none());
        assert!(backend.ops.contains(&Op::SendSas));

        // Revoked SAS permission must fail and NOT call send_sas.
        let sas_before = backend.ops.iter().filter(|op| **op == Op::SendSas).count();
        backend.next_reply_sas = true;
        assert!(
            session
                .handle(&mut backend, key_down(0x0007_0004), || false)
                .is_err()
        );
        let sas_after = backend.ops.iter().filter(|op| **op == Op::SendSas).count();
        assert_eq!(sas_before, sas_after);
    }

    #[test]
    fn spawn_failure_applies_backoff_until_session_changes() {
        let mut backend = FakeBackend::new(1);
        backend.fail_spawn_sessions.push(1);
        let (mut session, hello) =
            BrokerSession::start(&mut backend, CallerMode::Session0HostCore, 99).unwrap();
        assert_eq!(hello.backend, TRANSITIONING_BACKEND);

        // Immediate poll in same failing session must honor backoff and not spin-spawn.
        let ops_before = backend.ops.len();
        assert!(session.poll_idle(&mut backend).unwrap());
        assert_eq!(backend.ops.len(), ops_before);

        // Switching to a healthy Session 2 clears backoff immediately.
        backend.active = 2;
        assert!(session.poll_idle(&mut backend).unwrap());
        assert!(backend.ops.contains(&Op::Spawn { id: 1, session: 2 }));
    }
}
