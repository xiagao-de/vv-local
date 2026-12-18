//! Desktop audio capture backend abstraction decoupling [`super::audio::Audio`]
//! from direct OS loopback device APIs (`platform::loopback`).
//!
//! Default implementation (`InProcessAudioCapture`) delegates directly to
//! `crate::platform::loopback` with zero behavioral change on Windows and macOS.

use crate::platform::loopback::{Devices, Endpoint, Leave, Samples, Subscription, subscribe};
use anyhow::{Context, Result};
use std::sync::{Arc, OnceLock};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AudioEndpointInfo {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AudioDeviceChange {
    pub refresh: bool,
    pub rebuild: bool,
}

pub(crate) trait AudioCaptureStream {
    fn poll(&mut self) -> Result<()>;
    fn producing(&self) -> bool;
}

/// Thread-confined desktop audio device monitor + loopback subscriber.
pub(crate) trait AudioCaptureSession {
    fn changes(&self, current_id: Option<&str>) -> AudioDeviceChange;
    fn select(&mut self, selected_id: Option<&str>) -> Result<Option<AudioEndpointInfo>>;
    fn subscribe(&self, leave: Leave, samples: Samples) -> Result<Box<dyn AudioCaptureStream>>;
}

/// Factory for creating desktop audio capture sessions.
pub(crate) trait AudioCaptureSource: Send + Sync {
    fn open_session(&self) -> Result<Box<dyn AudioCaptureSession>>;
}

struct InProcessAudioStream(Subscription);

impl AudioCaptureStream for InProcessAudioStream {
    fn poll(&mut self) -> Result<()> {
        self.0.poll()
    }
    fn producing(&self) -> bool {
        self.0.producing()
    }
}

struct InProcessAudioSession {
    devices: Devices,
    endpoint: Option<Endpoint>,
}

impl AudioCaptureSession for InProcessAudioSession {
    fn changes(&self, current_id: Option<&str>) -> AudioDeviceChange {
        let change = self.devices.changes(current_id);
        AudioDeviceChange {
            refresh: change.refresh,
            rebuild: change.rebuild,
        }
    }

    fn select(&mut self, selected_id: Option<&str>) -> Result<Option<AudioEndpointInfo>> {
        self.endpoint = self.devices.endpoint(selected_id)?;
        Ok(self.endpoint.as_ref().map(|ep| AudioEndpointInfo {
            id: ep.id.clone(),
            name: ep.name(),
        }))
    }

    fn subscribe(&self, leave: Leave, samples: Samples) -> Result<Box<dyn AudioCaptureStream>> {
        let endpoint = self
            .endpoint
            .as_ref()
            .context("audio capture endpoint not selected")?;
        Ok(Box::new(InProcessAudioStream(subscribe(
            endpoint, leave, samples,
        )?)))
    }
}

/// Default process-local desktop audio capture source backed by `crate::platform::loopback`.
pub(crate) struct InProcessAudioCapture;

impl AudioCaptureSource for InProcessAudioCapture {
    fn open_session(&self) -> Result<Box<dyn AudioCaptureSession>> {
        Ok(Box::new(InProcessAudioSession {
            devices: Devices::new()?,
            endpoint: None,
        }))
    }
}

static ACTIVE_AUDIO_CAPTURE: OnceLock<Arc<dyn AudioCaptureSource>> = OnceLock::new();

/// Install a custom process-wide desktop audio capture source before peers start.
#[allow(dead_code)]
pub(crate) fn install_active(
    source: Arc<dyn AudioCaptureSource>,
) -> Result<(), Arc<dyn AudioCaptureSource>> {
    ACTIVE_AUDIO_CAPTURE.set(source)
}

/// The active process-wide desktop audio capture source (defaults to in-process loopback).
pub(crate) fn active() -> &'static Arc<dyn AudioCaptureSource> {
    ACTIVE_AUDIO_CAPTURE.get_or_init(|| Arc::new(InProcessAudioCapture))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::audio::sender::BLOCK;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Instant;

    struct FakeStream {
        polls: Arc<AtomicUsize>,
        producing: Arc<AtomicBool>,
    }

    impl AudioCaptureStream for FakeStream {
        fn poll(&mut self) -> Result<()> {
            self.polls.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn producing(&self) -> bool {
            self.producing.load(Ordering::Acquire)
        }
    }

    struct FakeSession {
        polls: Arc<AtomicUsize>,
        producing: Arc<AtomicBool>,
        selected: Option<AudioEndpointInfo>,
    }

    impl AudioCaptureSession for FakeSession {
        fn changes(&self, _current_id: Option<&str>) -> AudioDeviceChange {
            AudioDeviceChange {
                refresh: false,
                rebuild: false,
            }
        }
        fn select(&mut self, selected_id: Option<&str>) -> Result<Option<AudioEndpointInfo>> {
            let info = AudioEndpointInfo {
                id: selected_id.unwrap_or("default-ep").to_owned(),
                name: "Virtual Speaker".to_owned(),
            };
            self.selected = Some(info.clone());
            Ok(Some(info))
        }
        fn subscribe(&self, _leave: Leave, samples: Samples) -> Result<Box<dyn AudioCaptureStream>> {
            anyhow::ensure!(self.selected.is_some());
            samples([0.25; BLOCK * 2], Instant::now());
            self.producing.store(true, Ordering::Release);
            Ok(Box::new(FakeStream {
                polls: self.polls.clone(),
                producing: self.producing.clone(),
            }))
        }
    }

    struct FakeSource {
        polls: Arc<AtomicUsize>,
        producing: Arc<AtomicBool>,
    }

    impl AudioCaptureSource for FakeSource {
        fn open_session(&self) -> Result<Box<dyn AudioCaptureSession>> {
            Ok(Box::new(FakeSession {
                polls: self.polls.clone(),
                producing: self.producing.clone(),
                selected: None,
            }))
        }
    }

    #[test]
    fn audio_capture_source_trait_supports_custom_backend() {
        let polls = Arc::new(AtomicUsize::new(0));
        let producing = Arc::new(AtomicBool::new(false));
        let source: Arc<dyn AudioCaptureSource> = Arc::new(FakeSource {
            polls: polls.clone(),
            producing: producing.clone(),
        });
        let mut session = source.open_session().unwrap();
        let ep = session.select(Some("ep-1")).unwrap().unwrap();
        assert_eq!(ep.id, "ep-1");
        let received = Arc::new(AtomicUsize::new(0));
        let received_cb = received.clone();
        let mut stream = session
            .subscribe(
                Leave::Nothing,
                Arc::new(move |buf, _| {
                    assert_eq!(buf.len(), BLOCK * 2);
                    received_cb.fetch_add(1, Ordering::Relaxed);
                }),
            )
            .unwrap();
        stream.poll().unwrap();
        assert!(stream.producing());
        assert_eq!(polls.load(Ordering::Relaxed), 1);
        assert_eq!(received.load(Ordering::Relaxed), 1);
    }
}
