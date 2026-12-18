//! Deterministic Session 0 supervisor state machine for active-session `session-agent`
//! hot-reattachment and crash recovery.
//!
//! Kept platform-independent so Windows `FarwingHostService` orchestration
//! invariants (rapid session switches, `u32::MAX` console detach, crash-respawn
//! backoff, generation monotonicity, and `ServiceToCore` sequencing) are verified
//! thoroughly in cross-platform unit tests.

use super::protocol::SessionChangeReason;
use std::time::{Duration, Instant};

/// Minimum uptime before a `session-agent` exit resets the crash backoff streak.
pub(crate) const HEALTHY_UPTIME: Duration = Duration::from_secs(30);

/// Backoff delays after consecutive `session-agent` crashes or spawn failures.
const CRASH_BACKOFF: [Duration; 3] = [
    Duration::from_millis(200),
    Duration::from_secs(1),
    Duration::from_secs(3),
];

/// Valid interactive Windows session ID (excludes Session 0 and `u32::MAX`).
pub(crate) fn is_interactive_session(session_id: u32) -> bool {
    session_id != 0 && session_id != u32::MAX
}

/// Ordered side effects emitted by [`SessionSupervisor::poll`] for `FarwingHostService`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SupervisorAction {
    /// Notify Session 0 `host-core` that a desktop session transition started
    /// (freezes GoogCC and broadcasts `SESSION_TRANSITION_START` to peers).
    SendTransition {
        from_session: u32,
        to_session: u32,
        generation: u64,
        reason: SessionChangeReason,
    },
    /// Stop and drop the currently attached `session-agent`, then send `AgentDetached`.
    StopAgent {
        session_id: u32,
        generation: u64,
        reason: String,
    },
    /// Spawn a new `session-agent` in `session_id` with `generation` and attach it to `host-core`.
    SpawnAgent { session_id: u32, generation: u64 },
}

#[derive(Clone, Copy, Debug)]
struct RunningAgent {
    session_id: u32,
    generation: u64,
    started_at: Instant,
}

/// Pure state machine driving `session-agent` lifecycle inside `FarwingHostService`.
pub(crate) struct SessionSupervisor {
    generation: u64,
    current: Option<RunningAgent>,
    last_session: u32,
    crash_streak: u32,
    next_spawn_at: Instant,
}

impl SessionSupervisor {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            generation: 0,
            current: None,
            last_session: u32::MAX,
            crash_streak: 0,
            next_spawn_at: now,
        }
    }

    #[cfg(test)]
    pub(crate) fn current_generation(&self) -> Option<u64> {
        self.current.map(|c| c.generation)
    }

    #[cfg(test)]
    pub(crate) fn current_session(&self) -> Option<u32> {
        self.current.map(|c| c.session_id)
    }

    /// Evaluate the current active console session and `session-agent` liveness,
    /// returning ordered actions to execute.
    pub(crate) fn poll(
        &mut self,
        now: Instant,
        active_session: u32,
        agent_alive: bool,
        reason: Option<SessionChangeReason>,
    ) -> Vec<SupervisorAction> {
        let mut actions = Vec::new();
        let valid_target = is_interactive_session(active_session);

        if let Some(running) = self.current {
            let session_changed = !valid_target || running.session_id != active_session;
            let crashed = !agent_alive;
            if session_changed || crashed {
                self.current = None;
                let next_gen = self.generation + 1;
                let change_reason = if session_changed {
                    reason.unwrap_or(if valid_target {
                        SessionChangeReason::ConsoleConnect
                    } else {
                        SessionChangeReason::ConsoleDisconnect
                    })
                } else {
                    SessionChangeReason::Other(0)
                };
                actions.push(SupervisorAction::SendTransition {
                    from_session: running.session_id,
                    to_session: active_session,
                    generation: next_gen,
                    reason: change_reason,
                });
                let detach_reason = if session_changed {
                    format!(
                        "active session changed {} -> {}",
                        running.session_id, active_session
                    )
                } else {
                    "session-agent exited unexpectedly".to_owned()
                };
                actions.push(SupervisorAction::StopAgent {
                    session_id: running.session_id,
                    generation: running.generation,
                    reason: detach_reason,
                });
                if session_changed {
                    // Switching to a different interactive session is immediate (no crash backoff).
                    self.crash_streak = 0;
                    self.next_spawn_at = now;
                } else {
                    // Unexpected crash in the same session: apply bounded backoff unless it ran long.
                    if now.saturating_duration_since(running.started_at) >= HEALTHY_UPTIME {
                        self.crash_streak = 0;
                    }
                    let delay = CRASH_BACKOFF
                        [(self.crash_streak as usize).min(CRASH_BACKOFF.len() - 1)];
                    self.crash_streak = self.crash_streak.saturating_add(1);
                    self.next_spawn_at = now + delay;
                }
            }
        } else if valid_target
            && self.last_session != active_session
            && is_interactive_session(self.last_session)
        {
            // Session changed while detached (e.g. from ConsoleDisconnect -> new session):
            // reset any prior crash backoff so attachment is immediate.
            self.crash_streak = 0;
            self.next_spawn_at = now;
        }

        self.last_session = active_session;

        if self.current.is_none() && valid_target && now >= self.next_spawn_at {
            self.generation += 1;
            actions.push(SupervisorAction::SpawnAgent {
                session_id: active_session,
                generation: self.generation,
            });
        }

        actions
    }

    /// Record that `SpawnAgent { session_id, generation }` succeeded and attached.
    pub(crate) fn mark_spawned(&mut self, session_id: u32, generation: u64, now: Instant) {
        self.current = Some(RunningAgent {
            session_id,
            generation,
            started_at: now,
        });
    }

    /// Record that `SpawnAgent` failed (or `AgentAttached` delivery failed): apply backoff.
    pub(crate) fn mark_spawn_failed(&mut self, now: Instant) {
        let delay = CRASH_BACKOFF[(self.crash_streak as usize).min(CRASH_BACKOFF.len() - 1)];
        self.crash_streak = self.crash_streak.saturating_add(1);
        self.next_spawn_at = now + delay;
    }

    /// Reset agent state when `host-core` itself restarts so the new `host-core` gets a fresh agent.
    pub(crate) fn reset_for_core_restart(&mut self, now: Instant) -> Option<SupervisorAction> {
        self.crash_streak = 0;
        self.next_spawn_at = now;
        self.current.take().map(|running| SupervisorAction::StopAgent {
            session_id: running.session_id,
            generation: running.generation,
            reason: "host-core restarted".to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_attach_and_normal_session_switch_emits_ordered_actions() {
        let t0 = Instant::now();
        let mut sup = SessionSupervisor::new(t0);

        // Initial spawn on Session 1
        let actions = sup.poll(t0, 1, false, None);
        assert_eq!(
            actions,
            vec![SupervisorAction::SpawnAgent {
                session_id: 1,
                generation: 1
            }]
        );
        sup.mark_spawned(1, 1, t0);
        assert_eq!(sup.current_session(), Some(1));
        assert_eq!(sup.current_generation(), Some(1));

        // Healthy steady state produces no actions
        assert!(sup.poll(t0 + Duration::from_secs(5), 1, true, None).is_empty());

        // Switch Session 1 -> Session 2: transition -> stop old -> immediate spawn new
        let t1 = t0 + Duration::from_secs(6);
        let actions = sup.poll(t1, 2, true, Some(SessionChangeReason::ConsoleConnect));
        assert_eq!(
            actions,
            vec![
                SupervisorAction::SendTransition {
                    from_session: 1,
                    to_session: 2,
                    generation: 2,
                    reason: SessionChangeReason::ConsoleConnect,
                },
                SupervisorAction::StopAgent {
                    session_id: 1,
                    generation: 1,
                    reason: "active session changed 1 -> 2".to_owned(),
                },
                SupervisorAction::SpawnAgent {
                    session_id: 2,
                    generation: 2,
                },
            ]
        );
        sup.mark_spawned(2, 2, t1);
        assert_eq!(sup.current_session(), Some(2));
        assert_eq!(sup.current_generation(), Some(2));
    }

    #[test]
    fn console_detach_waits_without_spawning_until_valid_session_returns() {
        let t0 = Instant::now();
        let mut sup = SessionSupervisor::new(t0);
        let _ = sup.poll(t0, 1, false, None);
        sup.mark_spawned(1, 1, t0);

        // Console detached (u32::MAX): emits transition + stop, NO spawn
        let t1 = t0 + Duration::from_secs(2);
        let actions = sup.poll(t1, u32::MAX, true, Some(SessionChangeReason::ConsoleDisconnect));
        assert_eq!(
            actions,
            vec![
                SupervisorAction::SendTransition {
                    from_session: 1,
                    to_session: u32::MAX,
                    generation: 2,
                    reason: SessionChangeReason::ConsoleDisconnect,
                },
                SupervisorAction::StopAgent {
                    session_id: 1,
                    generation: 1,
                    reason: format!("active session changed 1 -> {}", u32::MAX),
                },
            ]
        );
        assert_eq!(sup.current_session(), None);

        // Session 0 is also never spawned
        assert!(sup.poll(t1 + Duration::from_millis(50), 0, false, None).is_empty());

        // Session 2 attaches immediately with monotonic generation 2
        let t2 = t1 + Duration::from_millis(100);
        let actions = sup.poll(t2, 2, false, Some(SessionChangeReason::ConsoleConnect));
        assert_eq!(
            actions,
            vec![SupervisorAction::SpawnAgent {
                session_id: 2,
                generation: 2,
            }]
        );
    }

    #[test]
    fn unexpected_agent_crash_applies_bounded_backoff_and_resets_after_healthy_uptime() {
        let t0 = Instant::now();
        let mut sup = SessionSupervisor::new(t0);
        let _ = sup.poll(t0, 1, false, None);
        sup.mark_spawned(1, 1, t0);

        // Crash #1 after 1s -> 200ms backoff
        let t1 = t0 + Duration::from_secs(1);
        let actions = sup.poll(t1, 1, false, None);
        assert_eq!(actions.len(), 2);
        assert!(matches!(actions[0], SupervisorAction::SendTransition { generation: 2, .. }));
        assert!(matches!(actions[1], SupervisorAction::StopAgent { generation: 1, .. }));

        // Before 200ms elapsed: no spawn yet
        assert!(sup.poll(t1 + Duration::from_millis(100), 1, false, None).is_empty());

        // At 200ms: spawns generation 2
        let t2 = t1 + Duration::from_millis(200);
        assert_eq!(
            sup.poll(t2, 1, false, None),
            vec![SupervisorAction::SpawnAgent {
                session_id: 1,
                generation: 2,
            }]
        );
        sup.mark_spawned(1, 2, t2);

        // Crash #2 quickly -> 1s backoff
        let t3 = t2 + Duration::from_secs(1);
        let _ = sup.poll(t3, 1, false, None);
        assert!(sup.poll(t3 + Duration::from_millis(500), 1, false, None).is_empty());
        let t4 = t3 + Duration::from_secs(1);
        assert_eq!(
            sup.poll(t4, 1, false, None),
            vec![SupervisorAction::SpawnAgent {
                session_id: 1,
                generation: 3,
            }]
        );
        sup.mark_spawned(1, 3, t4);

        // Run healthy for 35s, then crash -> backoff resets back to 200ms!
        let t5 = t4 + Duration::from_secs(35);
        let _ = sup.poll(t5, 1, false, None);
        assert_eq!(
            sup.poll(t5 + Duration::from_millis(200), 1, false, None),
            vec![SupervisorAction::SpawnAgent {
                session_id: 1,
                generation: 4,
            }]
        );
    }

    #[test]
    fn rapid_switches_preserve_generation_monotonicity_and_core_restart_cleans_up() {
        let t0 = Instant::now();
        let mut sup = SessionSupervisor::new(t0);
        for (i, sess) in [1u32, 2, 3, 1].into_iter().enumerate() {
            let now = t0 + Duration::from_millis((i as u64) * 50);
            let actions = sup.poll(now, sess, true, None);
            let expected_gen = (i as u64) + 1;
            assert_eq!(
                actions.last(),
                Some(&SupervisorAction::SpawnAgent {
                    session_id: sess,
                    generation: expected_gen,
                })
            );
            sup.mark_spawned(sess, expected_gen, now);
        }

        let stop = sup.reset_for_core_restart(t0 + Duration::from_secs(1));
        assert_eq!(
            stop,
            Some(SupervisorAction::StopAgent {
                session_id: 1,
                generation: 4,
                reason: "host-core restarted".to_owned(),
            })
        );
        assert_eq!(sup.current_session(), None);
    }
}
