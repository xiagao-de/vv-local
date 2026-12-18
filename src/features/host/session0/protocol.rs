//! Control-plane IPC message contracts between Session 0 `FarwingHostService`,
//! Session 0 `host-core` (`LocalService` + Service SID), and active-session
//! `session-agent` (`SYSTEM`, `TokenSessionId=N`, `UIAccess`).

use crate::media::encoding::Capability;
use crate::media::publish::{encode_group, recovery};
use crate::platform::cursor_shape::Snapshot as CursorSnapshot;
use anyhow::{Result, ensure};
use farwing_client_core::media::capture::{Screen, Source};
use serde::{Deserialize, Serialize};

pub(crate) const PROTOCOL_VERSION: u32 = 1;
pub(crate) const MAX_CONTROL_FRAME: usize = 4 * 1024 * 1024;

/// Reason a Windows desktop session changed, mapped from `WTSSESSION_CHANGE` event codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum SessionChangeReason {
    ConsoleConnect,
    ConsoleDisconnect,
    RemoteConnect,
    RemoteDisconnect,
    SessionLogon,
    SessionLogoff,
    SessionLock,
    SessionUnlock,
    SessionRemoteControl,
    Other(u32),
}

impl SessionChangeReason {
    pub(crate) fn from_wts_event(code: u32) -> Self {
        match code {
            0x1 => Self::ConsoleConnect,
            0x2 => Self::ConsoleDisconnect,
            0x3 => Self::RemoteConnect,
            0x4 => Self::RemoteDisconnect,
            0x5 => Self::SessionLogon,
            0x6 => Self::SessionLogoff,
            0x7 => Self::SessionLock,
            0x8 => Self::SessionUnlock,
            0x9 => Self::SessionRemoteControl,
            other => Self::Other(other),
        }
    }
}

/// Bootstrap payload sent by Session 0 `FarwingHostService` (`SYSTEM`) to a newly
/// spawned `session-agent` (`SYSTEM`, `TokenSessionId=N`) over a one-shot `SYSTEM`-only
/// bootstrap pipe so anonymous duplicated handles never appear on the command line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SessionAgentBootstrap {
    pub protocol_version: u32,
    pub session_id: u32,
    pub generation: u64,
    pub control_pipe: String,
    pub core_pid: u32,
    /// Duplicated anonymous file-mapping handle valid inside `session-agent`.
    pub shm_handle: u64,
    /// Duplicated anonymous auto-reset Win32 Event handle valid inside `session-agent`.
    pub frame_event_handle: u64,
    pub shm_bytes: u64,
}

/// Reply sent by `session-agent` after binding SHM and creating its `control_pipe`
/// listener, guaranteeing `host-core` can connect immediately without racing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SessionAgentBootstrapAck {
    pub ok: bool,
    pub error: Option<String>,
}

/// Serializable host annotation context forwarded from Session 0 `host-core`
/// to `session-agent` (`TokenUIAccess = 1` in Session N).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct AnnotationContext {
    pub allowed: bool,
    pub current: i32,
    pub screens: Vec<Screen>,
}

/// Serializable mirror of `features::host::annotation::Refusal`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum AnnotationRefusal {
    SignedOut,
    Locked,
    NotAllowed,
    Off,
    Invalid,
    Failed,
}

/// Serializable summary of an interactive-session audio playback endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
}

/// Supervisor notifications from Session 0 `FarwingHostService` (`SYSTEM`) to
/// Session 0 `host-core` (`LocalService` + Service SID).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) enum ServiceToCore {
    /// Active interactive session changed (or lock/logon state changed).
    SessionTransition {
        from_session: u32,
        to_session: u32,
        generation: u64,
        reason: SessionChangeReason,
    },
    /// A newly spawned `session-agent` is ready to bind with duplicated anonymous handles.
    AgentAttached {
        session_id: u32,
        generation: u64,
        agent_pid: u32,
        control_pipe: String,
        /// Duplicated anonymous file-mapping handle valid inside `host-core`.
        shm_handle: u64,
        /// Duplicated anonymous auto-reset Win32 Event handle valid inside `host-core`.
        frame_event_handle: u64,
        shm_bytes: u64,
    },
    /// The previous `session-agent` exited or was terminated before replacement.
    AgentDetached {
        session_id: u32,
        generation: u64,
        reason: String,
    },
}

/// Downlink commands from Session 0 `host-core` to active-session `session-agent`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) enum CoreToAgent {
    HelloAck {
        protocol_version: u32,
        core_pid: u32,
        generation: u64,
    },
    SyncDisplays,
    StreamOpen {
        stream_id: u64,
        key: encode_group::Key,
        size: (u32, u32),
        source: Source,
        av1_visible_size: bool,
        gpu_compatibility: bool,
    },
    StreamRetune {
        stream_id: u64,
        key: encode_group::Key,
    },
    StreamVote {
        stream_id: u64,
        vote: Option<encode_group::Vote>,
    },
    StreamKeyframe {
        stream_id: u64,
    },
    StreamFeedback {
        stream_id: u64,
        held: Option<recovery::Held>,
        request: Option<recovery::Request>,
        rtt_us: Option<u64>,
    },
    StreamClose {
        stream_id: u64,
    },
    AudioConfig {
        enabled: bool,
        device_id: Option<String>,
        exclude_calls: bool,
        bitrate_bps: u32,
    },
    SetVirtualHdr {
        request_id: u64,
        identity: String,
        enabled: bool,
    },
    OverlayState {
        connected: bool,
        summary: String,
    },
    AnnotationCommand {
        request_id: u64,
        context: AnnotationContext,
        /// Prost-encoded `protocol::annotation::Annotation` frames.
        ops: Vec<Vec<u8>>,
    },
    Shutdown,
}

/// Uplink events from active-session `session-agent` to Session 0 `host-core`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) enum AgentToCore {
    AgentReady {
        protocol_version: u32,
        session_id: u32,
        generation: u64,
        screens: Vec<Screen>,
        capabilities: Vec<Capability>,
    },
    DisplayChanged {
        screens: Vec<Screen>,
    },
    StreamOutput {
        stream_id: u64,
        output: encode_group::Output,
    },
    StreamCursor {
        stream_id: u64,
        cursor: Option<CursorSnapshot>,
    },
    StreamEnded {
        stream_id: u64,
        reason: encode_group::End,
    },
    AudioOpusFrame {
        generation: u64,
        timestamp_rtp: u32,
        opus: Vec<u8>,
    },
    AudioStatus {
        capturing: bool,
        #[serde(default)]
        endpoint_id: String,
        device: String,
        error: Option<String>,
        #[serde(default)]
        devices: Vec<AudioDeviceInfo>,
    },
    VirtualHdrResult {
        request_id: u64,
        changed: bool,
        error: Option<String>,
    },
    AnnotationResult {
        request_id: u64,
        /// One entry per input op (`None` = Ok, `Some(refusal)` = refused).
        outcomes: Vec<Option<AnnotationRefusal>>,
        error: Option<String>,
    },
    FrameAvailable {
        stream_id: u64,
    },
    Heartbeat {
        generation: u64,
    },
}

/// Encode a typed control-plane message with bounded payload size check.
pub(crate) fn encode_message<T: Serialize>(message: &T) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(message)?;
    ensure!(
        bytes.len() <= MAX_CONTROL_FRAME,
        "session0 control message exceeds max frame size ({} > {})",
        bytes.len(),
        MAX_CONTROL_FRAME
    );
    Ok(bytes)
}

/// Decode a typed control-plane message with bounded payload size check.
pub(crate) fn decode_message<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T> {
    ensure!(
        bytes.len() <= MAX_CONTROL_FRAME,
        "session0 control message exceeds max frame size ({} > {})",
        bytes.len(),
        MAX_CONTROL_FRAME
    );
    Ok(serde_json::from_slice(bytes)?)
}

/// Validate handshake version compatibility on both ends of the control pipe.
pub(crate) fn ensure_protocol_version(version: u32) -> Result<()> {
    ensure!(
        version == PROTOCOL_VERSION,
        "session0 IPC protocol version mismatch: expected {PROTOCOL_VERSION}, got {version}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::encoding::{Backend, Codec, Format};
    use crate::media::geometry::Tier;
    use crate::media::publish::parameters::Target;

    #[test]
    fn control_messages_round_trip_cleanly() {
        let key = encode_group::Key {
            source: r"\\.\DISPLAY1".into(),
            adapter: 101,
            backend: Backend::Nvidia,
            format: Format {
                codec: Codec::H265,
                chroma: 1,
                depth: 8,
            },
            hdr: false,
            maximum: (2560, 1440),
            fps: 60,
            cursor: true,
            cinema: false,
            target: Target::Tier(Tier::P1440),
            isolated: 0,
            low: false,
        };
        let screen = Screen {
            id: 0,
            device_name: r"\\.\DISPLAY1".into(),
            display_name: "Primary".into(),
            width: 2560,
            height: 1440,
            left: 0,
            top: 0,
            primary: true,
            fps: 60,
            dpi_scale: Some(100),
            hdr: false,
            adapter: 101,
            render_adapter: Some(101),
            identity: Some("id-0".into()),
        };

        let downlink = vec![
            CoreToAgent::HelloAck {
                protocol_version: PROTOCOL_VERSION,
                core_pid: 1234,
                generation: 5,
            },
            CoreToAgent::StreamOpen {
                stream_id: 9,
                key: key.clone(),
                size: (2560, 1440),
                source: Source::Screen(screen.clone()),
                av1_visible_size: true,
                gpu_compatibility: false,
            },
            CoreToAgent::StreamVote {
                stream_id: 9,
                vote: Some(encode_group::Vote {
                    peak: 8_000_000,
                    ratio: 0.2,
                    fps: 60,
                }),
            },
            CoreToAgent::StreamFeedback {
                stream_id: 9,
                held: Some(recovery::Held {
                    epoch: 2,
                    decoded: 100,
                    held: vec![90, 80],
                }),
                request: Some(recovery::Request {
                    epoch: 2,
                    decoded: 98,
                    held: vec![90],
                    request: 7,
                }),
                rtt_us: Some(18_000),
            },
            CoreToAgent::AudioConfig {
                enabled: true,
                device_id: None,
                exclude_calls: true,
                bitrate_bps: 128_000,
            },
            CoreToAgent::SetVirtualHdr {
                request_id: 42,
                identity: "virtual-0".into(),
                enabled: true,
            },
            CoreToAgent::AnnotationCommand {
                request_id: 43,
                context: AnnotationContext {
                    allowed: true,
                    current: 0,
                    screens: vec![screen.clone()],
                },
                ops: vec![vec![0x08, 0x01]],
            },
            CoreToAgent::Shutdown,
        ];
        for msg in downlink {
            let wire = encode_message(&msg).unwrap();
            let decoded: CoreToAgent = decode_message(&wire).unwrap();
            assert_eq!(decoded, msg);
        }

        let uplink = vec![
            AgentToCore::AgentReady {
                protocol_version: PROTOCOL_VERSION,
                session_id: 2,
                generation: 5,
                screens: vec![screen],
                capabilities: vec![Capability {
                    adapter: 101,
                    backend: Backend::Nvidia,
                    format: Format::AVC,
                    maximum: (3840, 2160),
                }],
            },
            AgentToCore::StreamEnded {
                stream_id: 9,
                reason: encode_group::End::SourceGone,
            },
            AgentToCore::AudioOpusFrame {
                generation: 5,
                timestamp_rtp: 960,
                opus: vec![1, 2, 3, 4],
            },
            AgentToCore::AudioStatus {
                capturing: true,
                endpoint_id: "ep-default".into(),
                device: "Speakers".into(),
                error: None,
                devices: vec![AudioDeviceInfo {
                    id: "ep-default".into(),
                    name: "Speakers".into(),
                }],
            },
            AgentToCore::VirtualHdrResult {
                request_id: 42,
                changed: true,
                error: None,
            },
            AgentToCore::AnnotationResult {
                request_id: 43,
                outcomes: vec![None, Some(AnnotationRefusal::Locked)],
                error: None,
            },
        ];
        for msg in uplink {
            let wire = encode_message(&msg).unwrap();
            let decoded: AgentToCore = decode_message(&wire).unwrap();
            assert_eq!(decoded, msg);
        }

        let boot = SessionAgentBootstrap {
            protocol_version: PROTOCOL_VERSION,
            session_id: 2,
            generation: 5,
            control_pipe: r"\\.\pipe\Farwing.Session0.Agent.boot".into(),
            core_pid: 999,
            shm_handle: 0x1111,
            frame_event_handle: 0x2222,
            shm_bytes: 16 * 1024 * 1024 + 64,
        };
        assert_eq!(
            decode_message::<SessionAgentBootstrap>(&encode_message(&boot).unwrap()).unwrap(),
            boot
        );
        let ack = SessionAgentBootstrapAck {
            ok: true,
            error: None,
        };
        assert_eq!(
            decode_message::<SessionAgentBootstrapAck>(&encode_message(&ack).unwrap()).unwrap(),
            ack
        );

        let sup = ServiceToCore::AgentAttached {
            session_id: 2,
            generation: 5,
            agent_pid: 4321,
            control_pipe: r"\\.\pipe\Farwing.Session0.Agent.test".into(),
            shm_handle: 0x1234,
            frame_event_handle: 0x5678,
            shm_bytes: 16 * 1024 * 1024 + 64,
        };
        let wire = encode_message(&sup).unwrap();
        let decoded: ServiceToCore = decode_message(&wire).unwrap();
        assert_eq!(decoded, sup);
    }

    #[test]
    fn rejects_oversized_control_frame_and_bad_protocol_version() {
        let huge = vec![b'a'; MAX_CONTROL_FRAME + 1];
        assert!(decode_message::<CoreToAgent>(&huge).is_err());
        assert!(ensure_protocol_version(PROTOCOL_VERSION).is_ok());
        assert!(ensure_protocol_version(PROTOCOL_VERSION + 1).is_err());
        assert_eq!(
            SessionChangeReason::from_wts_event(0x8),
            SessionChangeReason::SessionUnlock
        );
    }
}
