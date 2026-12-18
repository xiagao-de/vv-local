//! `HOST_EVENT` (host → controller, session channel): host lifecycle events
//! that end or interrupt the session for a while (`docs/protocol/v2-design.md`
//! §10), and `PERMISSIONS` (host → controller): the capabilities in effect for
//! this participant (§3.4).

use crate::protocol::peer::{self, FrameType};
use anyhow::Result;
use prost::Message as _;

#[derive(Clone, PartialEq, prost::Message)]
pub struct HostEvent {
    /// One of [`kind`].
    #[prost(int32, tag = "1")]
    pub kind: i32,
    /// `DISPLAY_CHANGING`: the nickname of the participant who changed the
    /// displays (empty when unknown). The receiver words every event in its
    /// own language.
    #[prost(string, tag = "3")]
    pub actor: String,
}

pub mod kind {
    /// The host installs an update and restarts Farwing.
    pub const UPDATING: i32 = 1;
    pub const RESTARTING: i32 = 2;
    pub const SLEEPING: i32 = 3;
    pub const SHUTTING_DOWN: i32 = 4;
    /// The interactive Windows session changed (user switch, remote desktop).
    pub const SESSION_SWITCH: i32 = 5;
    pub const DISPLAY_CHANGING: i32 = 6;
    /// The host's interactive desktop is locked or at the sign-in screen.
    pub const SESSION_LOCKED: i32 = 7;
    /// The host's interactive desktop is unlocked and signed in.
    pub const SESSION_UNLOCKED: i32 = 8;
    /// Session 0 host-core is hot-swapping the active interactive desktop session
    /// (zero WebRTC disconnect; controller shows a non-blocking status pill).
    pub const SESSION_TRANSITION_START: i32 = 9;
    /// Session 0 host-core has attached the new session-agent and resumed media.
    pub const SESSION_TRANSITION_END: i32 = 10;
}

pub fn encode(kind: i32, actor: impl Into<String>) -> Vec<u8> {
    peer::message(
        FrameType::HostEvent,
        &HostEvent {
            kind,
            actor: actor.into(),
        },
    )
}

pub fn decode(body: &[u8]) -> Result<HostEvent> {
    Ok(HostEvent::decode(body)?)
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Permissions {
    /// Session capability names (`farwing_protocol::caps`).
    #[prost(string, repeated, tag = "1")]
    pub grants: Vec<String>,
}

pub fn encode_permissions(grants: Vec<String>) -> Vec<u8> {
    peer::message(FrameType::Permissions, &Permissions { grants })
}

pub fn decode_permissions(body: &[u8]) -> Result<Vec<String>> {
    Ok(farwing_protocol::caps::normalize(
        &Permissions::decode(body)?.grants,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_transition_events_round_trip() {
        for expected in [kind::SESSION_TRANSITION_START, kind::SESSION_TRANSITION_END] {
            let encoded = encode(expected, "");
            let (header, body) = peer::decode(&encoded).expect("decode peer frame");
            assert_eq!(header.frame_type(), Some(FrameType::HostEvent));
            let event = decode(body).expect("decode HostEvent");
            assert_eq!(event.kind, expected);
            assert!(event.actor.is_empty());
        }
    }
}
