//! Session 0 `host-core` client attachment to an active-session `session-agent`.
//!
//! Manages the live control pipe and shared-memory ring reader for one attached
//! `session-agent` generation at a time, routing:
//! - Encoded video frames from `MappedRingReader` -> [`IpcVideoPublisher::on_ring_frame`]
//! - Control/metadata events from `Pipe` -> [`IpcVideoPublisher::on_agent_event`]
//! - Audio Opus frames & status from `Pipe` -> [`IpcAudioSource`]
//!
//! Guarantees zero Windows handle leaks across repeated hot-reattachments:
//! duplicated SHM & Event handles are immediately wrapped in `MappedRingReader`
//! RAII on `attach()`, and all worker threads are cleanly joined when detaching
//! or replacing an attachment.

use super::query_qpc;
use crate::features::host::session0::{
    ipc_audio::IpcAudioSource,
    ipc_video::{CoreCommandSink, IpcVideoPublisher},
    protocol::{
        AgentToCore, CoreToAgent, PROTOCOL_VERSION, ServiceToCore, ensure_protocol_version,
    },
    ring_buffer::ReadOutcome,
};
use crate::platform::windows::host_service::{
    pipe::Pipe,
    session0::{self, MappedRingReader},
};
use anyhow::{Context, Result, anyhow, ensure};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc as std_mpsc,
};
use std::time::{Duration, Instant};

struct PipeCommandSink {
    tx: std_mpsc::SyncSender<CoreToAgent>,
}

impl CoreCommandSink for PipeCommandSink {
    fn send(&self, cmd: CoreToAgent) -> Result<()> {
        self.tx
            .try_send(cmd)
            .map_err(|err| anyhow!("session-agent outbound control queue full or closed: {err}"))
    }
}

struct ActiveAttachment {
    generation: u64,
    stop: Arc<AtomicBool>,
    outbound_tx: std_mpsc::SyncSender<CoreToAgent>,
    ring_thread: Option<std::thread::JoinHandle<()>>,
    pipe_thread: Option<std::thread::JoinHandle<()>>,
}

impl ActiveAttachment {
    fn shutdown(mut self, video: &IpcVideoPublisher, audio: &IpcAudioSource) {
        let _ = self.outbound_tx.try_send(CoreToAgent::Shutdown);
        self.stop.store(true, Ordering::Release);
        video.detach_agent(self.generation);
        audio.detach_agent(self.generation);
        if let Some(handle) = self.ring_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.pipe_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Session 0 `host-core` handle owning the live IPC link to the active `session-agent`.
pub(crate) struct SessionAgentClient {
    video: Arc<IpcVideoPublisher>,
    audio: Arc<IpcAudioSource>,
    active: Mutex<Option<ActiveAttachment>>,
}

impl SessionAgentClient {
    pub(crate) fn new(video: Arc<IpcVideoPublisher>, audio: Arc<IpcAudioSource>) -> Self {
        Self {
            video,
            audio,
            active: Mutex::new(None),
        }
    }

    pub(crate) fn video(&self) -> &Arc<IpcVideoPublisher> {
        &self.video
    }

    pub(crate) fn audio(&self) -> &Arc<IpcAudioSource> {
        &self.audio
    }

    /// Attach to a newly spawned `session-agent` described by `ServiceToCore::AgentAttached`.
    pub(crate) fn attach(&self, attached: ServiceToCore) -> Result<()> {
        let ServiceToCore::AgentAttached {
            session_id,
            generation,
            agent_pid,
            control_pipe,
            shm_handle,
            frame_event_handle,
            shm_bytes,
        } = attached
        else {
            anyhow::bail!("SessionAgentClient::attach expects ServiceToCore::AgentAttached");
        };

        // Immediately wrap duplicated kernel handles in RAII so any error path closes them cleanly.
        let ring_reader = MappedRingReader::attach(
            shm_handle,
            frame_event_handle,
            usize::try_from(shm_bytes).unwrap_or(0),
        )?;

        let pipe = connect_with_retry(&control_pipe, Duration::from_secs(5))?;
        let peer_pid = pipe.peer_pid(false)?;
        ensure!(
            peer_pid == agent_pid,
            "session-agent control pipe PID mismatch: expected {agent_pid}, got {peer_pid}"
        );

        let handshake_deadline = Instant::now() + Duration::from_secs(10);
        let handshake_allowed = || Instant::now() < handshake_deadline;
        let ready =
            session0::recv_agent_to_core(&pipe, Duration::from_secs(10), handshake_allowed)?;
        let (screens, capabilities) = match ready {
            AgentToCore::AgentReady {
                protocol_version,
                session_id: ready_session,
                generation: ready_gen,
                screens,
                capabilities,
            } => {
                ensure_protocol_version(protocol_version)?;
                ensure!(
                    ready_session == session_id && ready_gen == generation,
                    "session-agent AgentReady mismatch (session={ready_session}, gen={ready_gen})"
                );
                (screens, capabilities)
            }
            other => anyhow::bail!("expected AgentToCore::AgentReady, got {other:?}"),
        };

        session0::send_core_to_agent(
            &pipe,
            &CoreToAgent::HelloAck {
                protocol_version: PROTOCOL_VERSION,
                core_pid: std::process::id(),
                generation,
            },
            handshake_allowed,
        )?;

        // Detach any prior attachment cleanly before installing the replacement.
        self.detach();

        let stop = Arc::new(AtomicBool::new(false));
        let (outbound_tx, outbound_rx) = std_mpsc::sync_channel::<CoreToAgent>(256);
        let sink: Arc<dyn CoreCommandSink> = Arc::new(PipeCommandSink {
            tx: outbound_tx.clone(),
        });

        let ring_thread = spawn_ring_reader(
            generation,
            ring_reader,
            self.video.clone(),
            stop.clone(),
        )?;
        let pipe_thread = spawn_control_pump(
            generation,
            pipe,
            outbound_rx,
            self.video.clone(),
            self.audio.clone(),
            stop.clone(),
        )?;

        *self.active.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveAttachment {
            generation,
            stop,
            outbound_tx,
            ring_thread: Some(ring_thread),
            pipe_thread: Some(pipe_thread),
        });

        // Replay active audio & video streams onto the newly connected agent.
        self.audio.attach_agent(generation, sink.clone());
        self.video
            .attach_agent(generation, session_id, sink, screens, capabilities);
        tracing::info!(
            session_id,
            generation,
            agent_pid,
            "Session 0 host-core attached to session-agent"
        );
        Ok(())
    }

    /// Detach the current `session-agent` cleanly without breaking live peer subscriptions.
    pub(crate) fn detach(&self) {
        let prev = self.active.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(attachment) = prev {
            attachment.shutdown(&self.video, &self.audio);
        }
    }
}

impl Drop for SessionAgentClient {
    fn drop(&mut self) {
        self.detach();
    }
}

fn connect_with_retry(pipe_name: &str, timeout: Duration) -> Result<Pipe> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(pipe) = Pipe::client(pipe_name)? {
            return Ok(pipe);
        }
        ensure!(
            Instant::now() < deadline,
            "timed out connecting to session-agent pipe {pipe_name}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn spawn_ring_reader(
    generation: u64,
    mut reader: MappedRingReader,
    video: Arc<IpcVideoPublisher>,
    stop: Arc<AtomicBool>,
) -> Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name(format!("session0-ring-r{generation}"))
        .spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let mut drained = false;
                loop {
                    match reader.try_read() {
                        Ok(ReadOutcome::Frame(frame)) => {
                            drained = true;
                            let (now_qpc, qpc_freq) = query_qpc();
                            let _ = video.on_ring_frame(generation, frame, now_qpc, qpc_freq);
                        }
                        Ok(ReadOutcome::Empty) => break,
                        Ok(ReadOutcome::Closed) => {
                            tracing::debug!(generation, "session0 ring buffer closed by writer");
                            return;
                        }
                        Err(error) => {
                            tracing::warn!(generation, %error, "session0 ring read failed");
                            return;
                        }
                    }
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                }
                if !drained {
                    let _ = reader.wait_for_frame(Duration::from_millis(20));
                }
            }
        })
        .context("failed to spawn session0 ring reader thread")
}

fn spawn_control_pump(
    generation: u64,
    pipe: Pipe,
    outbound_rx: std_mpsc::Receiver<CoreToAgent>,
    video: Arc<IpcVideoPublisher>,
    audio: Arc<IpcAudioSource>,
    stop: Arc<AtomicBool>,
) -> Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name(format!("session0-ctrl-g{generation}"))
        .spawn(move || {
            let allowed = || !stop.load(Ordering::Acquire);
            let result: Result<()> = (|| {
                while allowed() {
                    let mut active = false;
                    // Drain all available uplink messages before writing downlink commands.
                    while pipe.available_within(0)? {
                        let event =
                            session0::recv_agent_to_core(&pipe, Duration::from_secs(2), allowed)?;
                        active = true;
                        match event {
                            AgentToCore::AudioOpusFrame {
                                generation: frame_gen,
                                timestamp_rtp,
                                opus,
                            } => {
                                if frame_gen == generation {
                                    let _ =
                                        audio.on_audio_opus_frame(generation, timestamp_rtp, &opus);
                                }
                            }
                            AgentToCore::AudioStatus {
                                capturing,
                                endpoint_id,
                                device,
                                error,
                                devices,
                            } => {
                                audio.on_audio_status(
                                    generation,
                                    capturing,
                                    endpoint_id,
                                    device,
                                    error,
                                    devices,
                                );
                            }
                            other => {
                                let display_changed =
                                    matches!(other, AgentToCore::DisplayChanged { .. });
                                video.on_agent_event(generation, other);
                                if display_changed {
                                    crate::features::host::peer::screens::shared::wake_now();
                                }
                            }
                        }
                    }

                    for _ in 0..16 {
                        match outbound_rx.try_recv() {
                            Ok(cmd) => {
                                let shutdown = matches!(cmd, CoreToAgent::Shutdown);
                                session0::send_core_to_agent(&pipe, &cmd, allowed)?;
                                active = true;
                                if shutdown {
                                    return Ok(());
                                }
                            }
                            Err(std_mpsc::TryRecvError::Empty) => break,
                            Err(std_mpsc::TryRecvError::Disconnected) => return Ok(()),
                        }
                    }

                    if !active {
                        let _ = pipe.available_within(2)?;
                    }
                }
                Ok(())
            })();
            if let Err(error) = result
                && !stop.load(Ordering::Acquire)
            {
                tracing::info!(
                    generation,
                    error = %format!("{error:#}"),
                    "session0 control pipe disconnected"
                );
            }
            // Ensure publishers detach if the agent crashed unexpectedly.
            video.detach_agent(generation);
            audio.detach_agent(generation);
        })
        .context("failed to spawn session0 control pump thread")
}
