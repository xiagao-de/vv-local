//! Session 0 IPC-backed [`AudioCaptureSource`].
//!
//! Runs inside Session 0 `host-core` (`LocalService` + Service SID):
//! - Receives Opus-encoded 10 ms stereo frames (`AgentToCore::AudioOpusFrame`)
//!   captured in Session N by `session-agent` over the authenticated control pipe.
//! - Decodes once per frame with `opusic_c::Decoder` (48 kHz stereo, 480 samples/channel)
//!   and fans out `[f32; BLOCK * 2]` blocks to all active [`AudioCaptureStream`] subscribers,
//!   preserving per-peer Opus negotiation, quality control, FEC, and E2EE sealing in
//!   [`crate::features::host::audio::Audio`].
//! - Survives session switches and `session-agent` restarts without tearing down peers:
//!   briefly reports `producing() == false` while detached, then automatically replays
//!   `CoreToAgent::AudioConfig` when the replacement `session-agent` attaches.

use super::ipc_video::CoreCommandSink;
use super::protocol::{AudioDeviceInfo, CoreToAgent};
use crate::features::host::audio_source::{
    AudioCaptureSession, AudioCaptureSource, AudioCaptureStream, AudioDeviceChange,
    AudioEndpointInfo,
};
use crate::media::audio::sender::BLOCK;
use crate::platform::loopback::{Leave, Samples};
use anyhow::{Result, ensure};
use opusic_c::{Channels, Decoder, SampleRate};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Default high-quality intermediate Opus bitrate between `session-agent` and `host-core`.
pub(crate) const DEFAULT_IPC_AUDIO_BITRATE_BPS: u32 = 192_000;

struct SendDecoder(Decoder);
// Safety: `SendDecoder` is strictly owned behind `Mutex<AudioHubState>` and never accessed concurrently.
unsafe impl Send for SendDecoder {}

struct Subscriber {
    requested_device_id: Option<String>,
    exclude_calls: bool,
    samples: Samples,
}

#[derive(Default)]
struct RemoteStatus {
    capturing: bool,
    endpoint_id: String,
    device: String,
    error: Option<String>,
    devices: Vec<AudioDeviceInfo>,
    revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SentConfig {
    enabled: bool,
    device_id: Option<String>,
    exclude_calls: bool,
    bitrate_bps: u32,
}

struct AudioHubState {
    attached: Option<(u64, Arc<dyn CoreCommandSink>)>,
    status: RemoteStatus,
    subscribers: BTreeMap<u64, Subscriber>,
    last_sent: Option<SentConfig>,
    bitrate_bps: u32,
    last_frame_at: Option<Instant>,
    decoder: Option<(u64, SendDecoder)>,
}

/// Session 0 IPC desktop audio source implementing [`AudioCaptureSource`].
pub(crate) struct IpcAudioSource {
    state: Mutex<AudioHubState>,
    next_sub_id: AtomicU64,
}

impl Default for IpcAudioSource {
    fn default() -> Self {
        Self::new()
    }
}

impl IpcAudioSource {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(AudioHubState {
                attached: None,
                status: RemoteStatus::default(),
                subscribers: BTreeMap::new(),
                last_sent: None,
                bitrate_bps: DEFAULT_IPC_AUDIO_BITRATE_BPS,
                last_frame_at: None,
                decoder: None,
            }),
            next_sub_id: AtomicU64::new(1),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, AudioHubState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn desired_config(state: &AudioHubState) -> SentConfig {
        let enabled = !state.subscribers.is_empty();
        // Prefer the first subscriber with an explicit device selection, else system default.
        let device_id = state
            .subscribers
            .values()
            .find_map(|s| s.requested_device_id.clone());
        let exclude_calls = state.subscribers.values().any(|s| s.exclude_calls);
        SentConfig {
            enabled,
            device_id,
            exclude_calls,
            bitrate_bps: state.bitrate_bps,
        }
    }

    fn sync_config_locked(state: &mut AudioHubState, force: bool) -> Option<(Arc<dyn CoreCommandSink>, CoreToAgent)> {
        let (_, sink) = state.attached.as_ref()?;
        let desired = Self::desired_config(state);
        if !force && state.last_sent.as_ref() == Some(&desired) {
            return None;
        }
        state.last_sent = Some(desired.clone());
        Some((
            sink.clone(),
            CoreToAgent::AudioConfig {
                enabled: desired.enabled,
                device_id: desired.device_id,
                exclude_calls: desired.exclude_calls,
                bitrate_bps: desired.bitrate_bps,
            },
        ))
    }

    fn send_opt(action: Option<(Arc<dyn CoreCommandSink>, CoreToAgent)>) {
        if let Some((sink, cmd)) = action
            && let Err(error) = sink.send(cmd)
        {
            tracing::debug!(%error, "session0 ipc audio config send failed");
        }
    }

    /// Bind a newly ready `session-agent`; replays active `AudioConfig` if subscribers exist.
    pub(crate) fn attach_agent(&self, generation: u64, sink: Arc<dyn CoreCommandSink>) {
        let action = {
            let mut state = self.lock_state();
            state.attached = Some((generation, sink));
            state.decoder = None;
            state.last_frame_at = None;
            state.last_sent = None;
            state.status.capturing = false;
            state.status.revision = state.status.revision.wrapping_add(1);
            if state.subscribers.is_empty() {
                None
            } else {
                Self::sync_config_locked(&mut state, true)
            }
        };
        Self::send_opt(action);
    }

    /// Detach the given `session-agent` generation without breaking active streams.
    pub(crate) fn detach_agent(&self, generation: u64) {
        let mut state = self.lock_state();
        if state
            .attached
            .as_ref()
            .is_none_or(|(g, _)| *g != generation)
        {
            return;
        }
        state.attached = None;
        state.decoder = None;
        state.last_frame_at = None;
        state.last_sent = None;
        state.status.capturing = false;
        state.status.revision = state.status.revision.wrapping_add(1);
    }

    /// Apply a status report from the currently attached `session-agent`.
    pub(crate) fn on_audio_status(
        &self,
        generation: u64,
        capturing: bool,
        endpoint_id: String,
        device: String,
        error: Option<String>,
        devices: Vec<AudioDeviceInfo>,
    ) {
        let mut state = self.lock_state();
        if state
            .attached
            .as_ref()
            .is_none_or(|(g, _)| *g != generation)
        {
            return;
        }
        let changed = state.status.capturing != capturing
            || state.status.endpoint_id != endpoint_id
            || state.status.device != device
            || state.status.error != error
            || state.status.devices != devices;
        state.status.capturing = capturing;
        state.status.endpoint_id = endpoint_id;
        state.status.device = device;
        state.status.error = error;
        state.status.devices = devices;
        if changed {
            state.status.revision = state.status.revision.wrapping_add(1);
        }
    }

    /// Decode one Opus packet from `session-agent` and fan out PCM to all active subscribers.
    /// Returns the number of subscribers notified.
    pub(crate) fn on_audio_opus_frame(
        &self,
        generation: u64,
        _timestamp_rtp: u32,
        opus: &[u8],
    ) -> usize {
        if opus.is_empty() {
            return 0;
        }
        let mut pcm = [0.0f32; BLOCK * 2];
        let subscribers: Vec<Samples> = {
            let mut state = self.lock_state();
            if state
                .attached
                .as_ref()
                .is_none_or(|(g, _)| *g != generation)
            {
                return 0;
            }
            if state.subscribers.is_empty() {
                return 0;
            }
            let need_decoder = state
                .decoder
                .as_ref()
                .is_none_or(|(g, _)| *g != generation);
            if need_decoder {
                match Decoder::new(Channels::Stereo, SampleRate::Hz48000) {
                    Ok(decoder) => state.decoder = Some((generation, SendDecoder(decoder))),
                    Err(error) => {
                        tracing::warn!(?error, "session0 ipc opus decoder init failed");
                        return 0;
                    }
                }
            }
            let Some((_, decoder)) = state.decoder.as_mut() else {
                return 0;
            };
            match decoder.0.decode_float_to_slice(opus, &mut pcm, false) {
                Ok(samples_per_ch) if samples_per_ch == BLOCK => {}
                Ok(samples_per_ch) => {
                    tracing::debug!(
                        samples_per_ch,
                        expected = BLOCK,
                        "session0 ipc opus frame unexpected block size"
                    );
                    return 0;
                }
                Err(error) => {
                    tracing::debug!(?error, "session0 ipc opus decode failed");
                    return 0;
                }
            }
            state.last_frame_at = Some(Instant::now());
            state.status.capturing = true;
            state
                .subscribers
                .values()
                .map(|s| s.samples.clone())
                .collect()
        };

        let at = Instant::now();
        for cb in &subscribers {
            cb(pcm, at);
        }
        subscribers.len()
    }

    /// Cached interactive-session playback devices reported by `session-agent`.
    pub(crate) fn devices(&self) -> Vec<AudioDeviceInfo> {
        self.lock_state().status.devices.clone()
    }

    fn unsubscribe(&self, sub_id: u64) {
        let action = {
            let mut state = self.lock_state();
            state.subscribers.remove(&sub_id);
            Self::sync_config_locked(&mut state, false)
        };
        Self::send_opt(action);
    }
}

impl AudioCaptureSource for Arc<IpcAudioSource> {
    fn open_session(&self) -> Result<Box<dyn AudioCaptureSession>> {
        let rev = self.lock_state().status.revision;
        Ok(Box::new(IpcAudioSession {
            hub: self.clone(),
            seen_revision: Mutex::new(rev),
            selected_id: None,
            selected_info: None,
        }))
    }
}

struct IpcAudioSession {
    hub: Arc<IpcAudioSource>,
    seen_revision: Mutex<u64>,
    selected_id: Option<String>,
    selected_info: Option<AudioEndpointInfo>,
}

impl AudioCaptureSession for IpcAudioSession {
    fn changes(&self, _current_id: Option<&str>) -> AudioDeviceChange {
        let current_rev = self.hub.lock_state().status.revision;
        let mut seen = self.seen_revision.lock().unwrap_or_else(|e| e.into_inner());
        let refresh = *seen != current_rev;
        *seen = current_rev;
        AudioDeviceChange {
            refresh,
            rebuild: false,
        }
    }

    fn select(&mut self, selected_id: Option<&str>) -> Result<Option<AudioEndpointInfo>> {
        self.selected_id = selected_id.map(str::to_owned);
        let state = self.hub.lock_state();
        let info = if let Some(req) = selected_id {
            if let Some(found) = state.status.devices.iter().find(|d| d.id == req) {
                Some(AudioEndpointInfo {
                    id: found.id.clone(),
                    name: found.name.clone(),
                })
            } else if state.status.devices.is_empty() {
                // Before the first device inventory arrives, keep the requested ID selectable so
                // subscribe() runs and asks session-agent to open it.
                Some(AudioEndpointInfo {
                    id: req.to_owned(),
                    name: if state.status.endpoint_id == req && !state.status.device.is_empty() {
                        state.status.device.clone()
                    } else {
                        req.to_owned()
                    },
                })
            } else {
                None
            }
        } else if state.status.error.is_some()
            && state.status.endpoint_id.is_empty()
            && state.status.devices.is_empty()
        {
            None
        } else {
            Some(AudioEndpointInfo {
                id: if state.status.endpoint_id.is_empty() {
                    "default".into()
                } else {
                    state.status.endpoint_id.clone()
                },
                name: if state.status.device.is_empty() {
                    "Default Audio".into()
                } else {
                    state.status.device.clone()
                },
            })
        };
        self.selected_info = info.clone();
        Ok(info)
    }

    fn subscribe(&self, leave: Leave, samples: Samples) -> Result<Box<dyn AudioCaptureStream>> {
        ensure!(
            self.selected_info.is_some(),
            "ipc audio endpoint not selected"
        );
        let sub_id = self.hub.next_sub_id.fetch_add(1, Ordering::Relaxed);
        let exclude_calls = leave != Leave::Nothing;
        let action = {
            let mut state = self.hub.lock_state();
            state.subscribers.insert(
                sub_id,
                Subscriber {
                    requested_device_id: self.selected_id.clone(),
                    exclude_calls,
                    samples,
                },
            );
            IpcAudioSource::sync_config_locked(&mut state, false)
        };
        IpcAudioSource::send_opt(action);
        Ok(Box::new(IpcAudioStream {
            hub: self.hub.clone(),
            sub_id,
        }))
    }
}

struct IpcAudioStream {
    hub: Arc<IpcAudioSource>,
    sub_id: u64,
}

impl AudioCaptureStream for IpcAudioStream {
    fn poll(&mut self) -> Result<()> {
        Ok(())
    }

    fn producing(&self) -> bool {
        let state = self.hub.lock_state();
        state.attached.is_some()
            && state.status.capturing
            && state
                .last_frame_at
                .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
    }
}

impl Drop for IpcAudioStream {
    fn drop(&mut self) {
        self.hub.unsubscribe(self.sub_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opusic_c::{Application, Bitrate, Encoder};
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct RecordingSink {
        commands: Mutex<Vec<CoreToAgent>>,
    }

    impl RecordingSink {
        fn take(&self) -> Vec<CoreToAgent> {
            std::mem::take(&mut *self.commands.lock().unwrap())
        }
    }

    impl CoreCommandSink for RecordingSink {
        fn send(&self, cmd: CoreToAgent) -> Result<()> {
            self.commands.lock().unwrap().push(cmd);
            Ok(())
        }
    }

    fn encode_sine_opus(encoder: &mut Encoder, phase: &mut f32) -> Vec<u8> {
        let mut pcm = [0.0f32; BLOCK * 2];
        for i in 0..BLOCK {
            let v = (*phase).sin() * 0.5;
            *phase += 2.0 * std::f32::consts::PI * 440.0 / 48_000.0;
            pcm[i * 2] = v;
            pcm[i * 2 + 1] = v;
        }
        let mut out = [0u8; 4000];
        let n = encoder.encode_float_to_slice(&pcm, &mut out).unwrap();
        out[..n].to_vec()
    }

    #[test]
    fn opus_roundtrip_multi_subscriber_fanout_and_hot_agent_reattach() {
        let hub = Arc::new(IpcAudioSource::new());
        let sink1 = Arc::new(RecordingSink::default());
        hub.attach_agent(1, sink1.clone());
        hub.on_audio_status(
            1,
            false,
            "ep-1".into(),
            "Speakers (Realtek)".into(),
            None,
            vec![AudioDeviceInfo {
                id: "ep-1".into(),
                name: "Speakers (Realtek)".into(),
            }],
        );

        let mut session1 = AudioCaptureSource::open_session(&hub).unwrap();
        let ep1 = session1.select(None).unwrap().unwrap();
        assert_eq!(ep1.id, "ep-1");
        assert_eq!(ep1.name, "Speakers (Realtek)");

        let count1 = Arc::new(AtomicUsize::new(0));
        let max_amp1 = Arc::new(Mutex::new(0.0f32));
        let c1 = count1.clone();
        let a1 = max_amp1.clone();
        let stream1 = session1
            .subscribe(
                Leave::Nothing,
                Arc::new(move |pcm, _| {
                    c1.fetch_add(1, Ordering::Relaxed);
                    let peak = pcm.iter().fold(0.0f32, |m, v| m.max(v.abs()));
                    let mut guard = a1.lock().unwrap();
                    *guard = guard.max(peak);
                }),
            )
            .unwrap();

        assert_eq!(
            sink1.take(),
            vec![CoreToAgent::AudioConfig {
                enabled: true,
                device_id: None,
                exclude_calls: false,
                bitrate_bps: DEFAULT_IPC_AUDIO_BITRATE_BPS,
            }]
        );

        // Second subscriber joins with exclude_calls=true -> config updates cleanly.
        let mut session2 = AudioCaptureSource::open_session(&hub).unwrap();
        let _ = session2.select(Some("ep-1")).unwrap().unwrap();
        let count2 = Arc::new(AtomicUsize::new(0));
        let c2 = count2.clone();
        let stream2 = session2
            .subscribe(
                Leave::Calls,
                Arc::new(move |_, _| {
                    c2.fetch_add(1, Ordering::Relaxed);
                }),
            )
            .unwrap();
        assert_eq!(
            sink1.take(),
            vec![CoreToAgent::AudioConfig {
                enabled: true,
                device_id: Some("ep-1".into()),
                exclude_calls: true,
                bitrate_bps: DEFAULT_IPC_AUDIO_BITRATE_BPS,
            }]
        );

        // Encode 4 real 10ms stereo Opus frames and verify decoded PCM reaches both subscribers.
        let mut encoder = Encoder::new(Channels::Stereo, SampleRate::Hz48000, Application::Audio)
            .unwrap();
        encoder
            .set_bitrate(Bitrate::Value(DEFAULT_IPC_AUDIO_BITRATE_BPS))
            .unwrap();
        let mut phase = 0.0f32;
        for i in 0..4u32 {
            let packet = encode_sine_opus(&mut encoder, &mut phase);
            assert_eq!(hub.on_audio_opus_frame(1, i * BLOCK as u32, &packet), 2);
        }
        assert_eq!(count1.load(Ordering::Relaxed), 4);
        assert_eq!(count2.load(Ordering::Relaxed), 4);
        assert!(
            *max_amp1.lock().unwrap() > 0.1,
            "decoded PCM should preserve sine wave energy"
        );
        assert!(stream1.producing());
        assert!(stream2.producing());

        // Detach gen 1 -> producing flips false without erroring streams; stale gen-1 frames dropped.
        hub.detach_agent(1);
        assert!(!stream1.producing());
        let stale = encode_sine_opus(&mut encoder, &mut phase);
        assert_eq!(hub.on_audio_opus_frame(1, 9999, &stale), 0);

        // Attach gen 2 -> automatically replays active AudioConfig and resumes delivery!
        let sink2 = Arc::new(RecordingSink::default());
        hub.attach_agent(2, sink2.clone());
        assert_eq!(
            sink2.take(),
            vec![CoreToAgent::AudioConfig {
                enabled: true,
                device_id: Some("ep-1".into()),
                exclude_calls: true,
                bitrate_bps: DEFAULT_IPC_AUDIO_BITRATE_BPS,
            }]
        );
        let fresh = encode_sine_opus(&mut encoder, &mut phase);
        assert_eq!(hub.on_audio_opus_frame(2, 0, &fresh), 2);
        assert!(stream1.producing());
        assert_eq!(count1.load(Ordering::Relaxed), 5);
        assert_eq!(count2.load(Ordering::Relaxed), 5);

        // Dropping all subscribers sends AudioConfig { enabled: false }.
        drop(stream2);
        let _ = sink2.take();
        drop(stream1);
        assert_eq!(
            sink2.take(),
            vec![CoreToAgent::AudioConfig {
                enabled: false,
                device_id: None,
                exclude_calls: false,
                bitrate_bps: DEFAULT_IPC_AUDIO_BITRATE_BPS,
            }]
        );
    }
}
