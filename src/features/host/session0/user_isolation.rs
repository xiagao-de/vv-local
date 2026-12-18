//! Cross-session user-backend authorization and strict per-user SID isolation.
//!
//! When `host-core` runs in Session 0 (`LocalService` + Service SID), it
//! connects across sessions to the active interactive user's `user-background`
//! endpoint for clipboard and file transfer. Whenever the active session or
//! logged-on Windows user (`(session_id, user_sid, logon_id)`) changes, this
//! module enforces immediate teardown, active FILE v2 transfer revocation, and
//! stale-frame discarding so zero files or clipboard contents leak across users.

use crate::features::file_transfer::{
    host::{self as ft_host, Packet},
    wire::{self, Body, Failure, Frame, code},
};
use anyhow::{Result, ensure};
use std::collections::BTreeSet;

/// Verified identity of a signed-in Windows interactive user session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UserIdentity {
    pub session_id: u32,
    pub user_sid: String,
    pub logon_id: u64,
}

/// Verify whether a client connecting to `UserBackend.{local_session}` is
/// authorized to open a `Clipboard` or `Files` worker.
///
/// Allowed peers:
/// - Legacy same-session `host-resident`: `peer_session == local_session`
/// - Session 0 `host-core`: `peer_session == 0`
///
/// In both cases the caller must hold the authenticated host token (`SYSTEM` or
/// `LocalService` + Service SID) AND match the service-recorded active host PID
/// in `resident.pid`. Any other cross-session caller (e.g., Session 2 -> Session 1)
/// is unconditionally denied.
pub(crate) fn authorize_user_backend_peer(
    local_session: u32,
    peer_session: u32,
    peer_pid: u32,
    authorized_host_pid: u32,
    is_host_token: bool,
) -> Result<()> {
    ensure!(local_session != 0, "用户后台不能运行在会话 0");
    ensure!(is_host_token, "用户后台仅接受系统执行进程");
    ensure!(
        peer_session == local_session || peer_session == 0,
        "用户后台请求跨Windows会话"
    );
    ensure!(
        peer_pid != 0 && peer_pid == authorized_host_pid,
        "用户工作不属于当前系统执行进程"
    );
    Ok(())
}

/// Verify the server endpoint of a role data pipe (`Clipboard.<uuid>` or
/// `Files.<uuid>`) opened by `user-background` in `local_session`.
pub(crate) fn authorize_role_pipe_peer(
    local_session: u32,
    expected_parent_pid: u32,
    expected_parent_session: u32,
    actual_peer_pid: u32,
    actual_peer_session: u32,
) -> Result<()> {
    ensure!(local_session != 0, "用户后台不能运行在会话 0");
    ensure!(
        expected_parent_session == local_session || expected_parent_session == 0,
        "用户工作父会话无效"
    );
    ensure!(
        expected_parent_pid != 0
            && actual_peer_pid == expected_parent_pid
            && actual_peer_session == expected_parent_session,
        "用户工作父进程身份不符"
    );
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BindTransition {
    Initial,
    SameUserRebound,
    UserSwitched {
        previous: UserIdentity,
        current: UserIdentity,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum IsolationReason {
    SessionSwitched { from: u32, to: u32 },
    UserIdentityChanged {
        previous_sid: String,
        current_sid: String,
    },
    UserLoggedOff,
    BackendExited,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum IsolationAction {
    NoBoundUser,
    KeepBound,
    AbortAndClear(IsolationReason),
}

/// Tracks the currently bound interactive user and increments an isolation
/// epoch on every session switch, logoff, user SID/logon change, or backend exit.
#[derive(Default, Debug)]
pub(crate) struct UserContextGuard {
    bound: Option<UserIdentity>,
    last_bound: Option<UserIdentity>,
    epoch: u64,
}

impl UserContextGuard {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn bound(&self) -> Option<&UserIdentity> {
        self.bound.as_ref()
    }

    /// Record that a `user-background` connection authenticated as `identity`.
    pub(crate) fn bind(&mut self, identity: UserIdentity) -> BindTransition {
        let prior = self.bound.as_ref().or(self.last_bound.as_ref()).cloned();
        let transition = match prior {
            None => BindTransition::Initial,
            Some(prev) if prev == identity => BindTransition::SameUserRebound,
            Some(prev) => {
                self.epoch = self.epoch.wrapping_add(1);
                BindTransition::UserSwitched {
                    previous: prev,
                    current: identity.clone(),
                }
            }
        };
        self.bound = Some(identity.clone());
        self.last_bound = Some(identity);
        transition
    }

    /// Verify that the currently bound user still owns the active console
    /// session and that neither the Windows user SID nor logon LUID changed.
    pub(crate) fn check_active(
        &mut self,
        active_session: u32,
        observed: Option<&UserIdentity>,
    ) -> IsolationAction {
        let Some(bound) = self.bound.clone() else {
            return IsolationAction::NoBoundUser;
        };
        if active_session == u32::MAX || active_session != bound.session_id {
            self.bound = None;
            self.epoch = self.epoch.wrapping_add(1);
            return IsolationAction::AbortAndClear(IsolationReason::SessionSwitched {
                from: bound.session_id,
                to: active_session,
            });
        }
        match observed {
            None => {
                self.bound = None;
                self.epoch = self.epoch.wrapping_add(1);
                IsolationAction::AbortAndClear(IsolationReason::UserLoggedOff)
            }
            Some(current) if current != &bound => {
                self.bound = None;
                self.epoch = self.epoch.wrapping_add(1);
                IsolationAction::AbortAndClear(IsolationReason::UserIdentityChanged {
                    previous_sid: bound.user_sid,
                    current_sid: current.user_sid.clone(),
                })
            }
            Some(_) => IsolationAction::KeepBound,
        }
    }

    /// Record that the remote `user-background` exited or its pipe broke.
    pub(crate) fn on_backend_lost(&mut self) -> Option<IsolationReason> {
        if self.bound.take().is_some() {
            self.epoch = self.epoch.wrapping_add(1);
            Some(IsolationReason::BackendExited)
        } else {
            None
        }
    }
}

/// Host-core side tracker of in-flight FILE v2 transfers so that a user switch,
/// logoff, or force-killed `user-background` always emits explicit `code::DENIED`
/// termination frames to the controller and clears partial reassembly state.
#[derive(Default)]
pub(crate) struct ActiveTransferTracker {
    active: BTreeSet<u32>,
    inbound_fragments: wire::Reassembly,
}

impl ActiveTransferTracker {
    pub(crate) fn observe_inbound(&mut self, bytes: &[u8]) {
        let Ok(Some(frame)) = wire::classify(bytes) else {
            return;
        };
        match frame {
            Frame::Chunk(chunk) => {
                if chunk.stream != 0 {
                    self.active.insert(chunk.stream);
                }
            }
            Frame::Flow(flow) => {
                if flow.stream != 0 {
                    self.active.insert(flow.stream);
                }
            }
            Frame::File(header, body) => {
                if header.is_response() {
                    return;
                }
                if let Ok(Some(received)) = self.inbound_fragments.push(&header, body) {
                    if let Ok(body) = received.body {
                        match body {
                            Body::Upload(upload) if upload.transfer != 0 => {
                                self.active.insert(upload.transfer);
                            }
                            Body::Download(download) if download.transfer != 0 => {
                                self.active.insert(download.transfer);
                            }
                            Body::Cancel(cancel) if cancel.transfer != 0 => {
                                self.active.remove(&cancel.transfer);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn observe_outbound(&mut self, bytes: &[u8]) {
        let Ok(Some(Frame::File(header, body))) = wire::classify(bytes) else {
            return;
        };
        if header.is_response() {
            return;
        }
        use prost::Message as _;
        if let Ok(msg) = wire::FileMessage::decode(body) {
            if let Some(Body::ItemDone(done)) = msg.body {
                if done.entry == wire::WHOLE_TRANSFER || !done.error.is_empty() {
                    self.active.remove(&done.transfer);
                }
            }
        }
    }

    pub(crate) fn active_count(&self) -> usize {
        self.active.len()
    }

    /// Abort every tracked in-flight transfer and reject any pending inbound
    /// request frames with `code::DENIED`, clearing all partial reassembly state.
    pub(crate) fn abort_all(&mut self, message: &str, pending_inbound: &[Vec<u8>]) -> Vec<Packet> {
        let mut out = Vec::new();
        for transfer in std::mem::take(&mut self.active) {
            out.push(Packet {
                data: wire::item_done(wire::ItemDone::new(
                    transfer,
                    wire::WHOLE_TRANSFER,
                    code::DENIED,
                )),
                bulk: false,
            });
        }
        self.inbound_fragments = Default::default();
        let failure = Failure::new(code::DENIED, message);
        for bytes in pending_inbound {
            out.extend(ft_host::reject(bytes, &failure));
        }
        out
    }

    pub(crate) fn reset(&mut self) {
        self.active.clear();
        self.inbound_fragments = Default::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::transfer::{Chunk, kind};
    use prost::Message as _;

    fn user_a(session_id: u32) -> UserIdentity {
        UserIdentity {
            session_id,
            user_sid: "S-1-5-21-1000-1001".into(),
            logon_id: 0x1001,
        }
    }

    fn user_b(session_id: u32) -> UserIdentity {
        UserIdentity {
            session_id,
            user_sid: "S-1-5-21-1000-1002".into(),
            logon_id: 0x2002,
        }
    }

    #[test]
    fn user_backend_peer_authorization_enforces_session_pid_and_host_token() {
        // Legacy same-session resident is admitted.
        assert!(authorize_user_backend_peer(1, 1, 1234, 1234, true).is_ok());
        // Session 0 host-core with host token + matching PID is admitted cross-session.
        assert!(authorize_user_backend_peer(1, 0, 5678, 5678, true).is_ok());
        assert!(authorize_user_backend_peer(2, 0, 5678, 5678, true).is_ok());

        // Cross-user-session caller (Session 2 -> Session 1) is ALWAYS denied.
        assert!(authorize_user_backend_peer(1, 2, 5678, 5678, true).is_err());
        // Missing host token (ordinary user or plain LocalService without Service SID) is denied.
        assert!(authorize_user_backend_peer(1, 0, 5678, 5678, false).is_err());
        assert!(authorize_user_backend_peer(1, 1, 1234, 1234, false).is_err());
        // PID mismatch is denied.
        assert!(authorize_user_backend_peer(1, 0, 9999, 5678, true).is_err());
        assert!(authorize_user_backend_peer(1, 0, 0, 0, true).is_err());
        // User backend itself must never run in Session 0.
        assert!(authorize_user_backend_peer(0, 0, 5678, 5678, true).is_err());
    }

    #[test]
    fn role_pipe_peer_authorization_matches_expected_parent_and_session() {
        assert!(authorize_role_pipe_peer(1, 5678, 0, 5678, 0).is_ok());
        assert!(authorize_role_pipe_peer(1, 1234, 1, 1234, 1).is_ok());
        // Spoofing Session 1 when authenticated parent was Session 0 is denied.
        assert!(authorize_role_pipe_peer(1, 5678, 0, 5678, 1).is_err());
        // Spoofing PID is denied.
        assert!(authorize_role_pipe_peer(1, 5678, 0, 5679, 0).is_err());
        // Cross-user-session parent is denied.
        assert!(authorize_role_pipe_peer(1, 5678, 2, 5678, 2).is_err());
    }

    #[test]
    fn user_context_guard_aborts_on_session_switch_logoff_and_sid_change() {
        let mut guard = UserContextGuard::new();
        assert_eq!(guard.epoch(), 0);
        assert_eq!(guard.bind(user_a(1)), BindTransition::Initial);
        assert_eq!(
            guard.check_active(1, Some(&user_a(1))),
            IsolationAction::KeepBound
        );

        // User A (Session 1) -> User B (Session 2) switches session: immediate abort + epoch bump.
        let epoch_before = guard.epoch();
        assert_eq!(
            guard.check_active(2, Some(&user_b(2))),
            IsolationAction::AbortAndClear(IsolationReason::SessionSwitched { from: 1, to: 2 })
        );
        assert!(guard.bound().is_none());
        assert_eq!(guard.epoch(), epoch_before + 1);

        // Binding User B registers a UserSwitched transition and bumps epoch again.
        let transition = guard.bind(user_b(2));
        assert_eq!(
            transition,
            BindTransition::UserSwitched {
                previous: user_a(1),
                current: user_b(2),
            }
        );
        assert_eq!(guard.epoch(), epoch_before + 2);

        // Same Session 2 reused, but SID changes (User B -> User A): immediate abort!
        assert_eq!(
            guard.check_active(2, Some(&user_a(2))),
            IsolationAction::AbortAndClear(IsolationReason::UserIdentityChanged {
                previous_sid: "S-1-5-21-1000-1002".into(),
                current_sid: "S-1-5-21-1000-1001".into(),
            })
        );
        assert!(guard.bound().is_none());

        // Same SID logs off and logs back in with a NEW logon LUID: still treated as UserSwitched.
        let mut user_a_new_logon = user_a(2);
        user_a_new_logon.logon_id = 0x9999;
        assert_eq!(guard.bind(user_a(2)), BindTransition::UserSwitched {
            previous: user_b(2),
            current: user_a(2),
        });
        assert_eq!(
            guard.check_active(2, Some(&user_a_new_logon)),
            IsolationAction::AbortAndClear(IsolationReason::UserIdentityChanged {
                previous_sid: "S-1-5-21-1000-1001".into(),
                current_sid: "S-1-5-21-1000-1001".into(),
            })
        );

        // Logoff (observed == None) triggers UserLoggedOff abort.
        guard.bind(user_a_new_logon.clone());
        assert_eq!(
            guard.check_active(2, None),
            IsolationAction::AbortAndClear(IsolationReason::UserLoggedOff)
        );
        // Same user re-attaching after transient backend restart (same SID + logon_id) is SameUserRebound.
        assert_eq!(guard.bind(user_a_new_logon), BindTransition::SameUserRebound);
    }

    #[test]
    fn active_transfer_tracker_aborts_inflight_transfers_with_denied_on_user_switch() {
        let mut tracker = ActiveTransferTracker::default();

        // User A starts upload transfer #7 and download transfer #11.
        for frame in wire::request(
            1,
            Body::Upload(wire::Upload {
                transfer: 7,
                dir: r"C:\Users\Alice\Desktop".into(),
                folder: "secret".into(),
                items: vec![],
                conflict: wire::conflict::RENAME,
                key: "k-upload".into(),
            }),
        ) {
            tracker.observe_inbound(&frame);
        }
        for frame in wire::request(
            2,
            Body::Download(wire::Download {
                transfer: 11,
                paths: vec![r"C:\Users\Alice\secret.txt".into()],
                key: "k-download".into(),
            }),
        ) {
            tracker.observe_inbound(&frame);
        }
        tracker.observe_inbound(&wire::chunk(&Chunk {
            stream: 7,
            kind: kind::FILE,
            offset: 0,
            data: bytes::Bytes::from_static(b"chunk"),
            last: false,
            entry: 0,
        }));
        assert_eq!(tracker.active_count(), 2);

        // A pending List request arrives right as User A -> User B switch fires.
        let pending_list = wire::request(
            3,
            Body::List(wire::List {
                path: r"C:\Users\Alice".into(),
            }),
        );

        let aborted = tracker.abort_all("用户会话已切换", &pending_list);
        assert_eq!(tracker.active_count(), 0);
        // Expect 2 ItemDone(DENIED) pushes (transfers 7 & 11) + 1 failed response for request #3.
        assert_eq!(aborted.len(), 3);

        let mut aborted_transfers = Vec::new();
        let mut failed_request_ids = Vec::new();
        for pkt in &aborted {
            assert!(!pkt.bulk);
            assert!(ft_host::is_failure(pkt));
            let Some(Frame::File(header, body)) = wire::classify(&pkt.data).unwrap() else {
                panic!("expected FILE frame");
            };
            if header.is_error() {
                failed_request_ids.push(header.request_id);
            } else {
                let msg = wire::FileMessage::decode(body).unwrap();
                let Some(Body::ItemDone(done)) = msg.body else {
                    panic!("expected ItemDone");
                };
                assert_eq!(done.entry, wire::WHOLE_TRANSFER);
                assert_eq!(done.error, "denied");
                aborted_transfers.push(done.transfer);
            }
        }
        assert_eq!(aborted_transfers, vec![7, 11]);
        assert_eq!(failed_request_ids, vec![3]);
    }
}
