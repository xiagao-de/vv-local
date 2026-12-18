//! Active-session `session-agent` process (`SYSTEM`, `TokenSessionId = N`, `TokenUIAccess = 1`).
//!
//! Responsibilities confined strictly to the active interactive session:
//! - Local DXGI capture + NVENC/QSV/AMF/SW encoding via `encode_group::REGISTRY`,
//!   writing compressed frames into the anonymous shared-memory ring buffer.
//! - Local WASAPI loopback audio capture -> 10 ms stereo Opus packets over the control pipe.
//! - Display topology queries, virtual display HDR toggling, and `UIAccess` desktop annotation.
//! - Zero network sockets, zero WebRTC/ICE/DTLS state, zero account credentials.

use super::{instant_to_qpc, query_qpc};
use crate::features::host::annotation::{
    Context as AnnotationHostContext, Refusal as AnnotationHostRefusal,
    agent::Backend as AnnotationBackend,
};
use crate::features::host::session0::{
    protocol::{
        AgentToCore, AnnotationContext, AnnotationRefusal, AudioDeviceInfo, CoreToAgent,
        PROTOCOL_VERSION, SessionAgentBootstrap, SessionAgentBootstrapAck, decode_message,
        encode_message, ensure_protocol_version,
    },
    ring_buffer::{RingFrameRef, WireTiming, WriteOutcome},
};
use crate::media::audio::sender::BLOCK;
use crate::media::encoding::{Capability, Encoded};
use crate::media::publish::{encode_group, pipeline};
use crate::platform::cursor_shape::Snapshot as CursorSnapshot;
use crate::platform::windows::{
    capture, display, encoder,
    host_service::{
        install,
        pipe::{Handle, Pipe},
        process,
        session0::{self, MappedRingWriter},
        vault,
    },
    loopback, process_loopback,
};
use anyhow::{Context, Result, ensure};
use opusic_c::{Application, Bitrate, Channels, Encoder as OpusEncoder, SampleRate};
use prost::Message as _;
use std::collections::BTreeMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc as std_mpsc,
};
use std::time::{Duration, Instant};
use tokio::sync::mpsc as tokio_mpsc;
use tokio_util::sync::CancellationToken;
use windows::Win32::Foundation::WAIT_TIMEOUT;
use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};

const DISPLAY_POLL_INTERVAL: Duration = Duration::from_secs(2);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const PROBE_BUDGET: Duration = Duration::from_secs(2);

struct ActiveStream {
    membership: encode_group::Membership,
    last_cursor: Option<CursorSnapshot>,
    forwarder: tokio::task::JoinHandle<()>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AudioConfigCmd {
    enabled: bool,
    device_id: Option<String>,
    exclude_calls: bool,
    bitrate_bps: u32,
}

/// Entry point for `Farwing session-agent --pipe <bootstrap_pipe> --parent <service_pid>`.
pub(crate) fn run(bootstrap_pipe_name: &str, parent: u32) -> Result<()> {
    ensure!(
        vault::sid(std::process::id())? == "S-1-5-18",
        "session-agent must run under SYSTEM"
    );
    let local_session = process::session(std::process::id())?;
    ensure!(
        local_session != 0 && local_session != u32::MAX,
        "session-agent must run inside an interactive Windows session (got {local_session})"
    );
    install::verify_running(parent)?;
    let parent_handle = Handle(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, parent)? });
    let parent_alive = || unsafe { WaitForSingleObject(parent_handle.0, 0) == WAIT_TIMEOUT };

    // 1. Connect to the one-shot `SYSTEM`-only bootstrap pipe and verify FarwingHostService.
    let bootstrap_pipe = connect_with_retry(bootstrap_pipe_name, Duration::from_secs(10), &parent_alive)?;
    let boot_peer_pid = bootstrap_pipe.peer_pid(false)?;
    ensure!(
        boot_peer_pid == parent,
        "session-agent bootstrap server PID mismatch: expected {parent}, got {boot_peer_pid}"
    );
    process::verify_image(boot_peer_pid)?;

    let boot_raw = bootstrap_pipe.receive_raw(Duration::from_secs(10), &parent_alive)?;
    let boot: SessionAgentBootstrap = decode_message(&boot_raw)?;
    ensure_protocol_version(boot.protocol_version)?;
    ensure!(
        boot.session_id == local_session,
        "session-agent bootstrap session mismatch: expected {local_session}, got {}",
        boot.session_id
    );

    // 2. Bind anonymous SHM ring writer and create strict-SDDL control pipe BEFORE acking.
    // Pass `unwrap_or(0)` so `MappedRingWriter::attach` immediately takes RAII ownership
    // of both duplicated handles before validating `total_bytes`.
    let setup = (|| -> Result<(MappedRingWriter, Pipe)> {
        let writer = MappedRingWriter::attach(
            boot.shm_handle,
            boot.frame_event_handle,
            usize::try_from(boot.shm_bytes).unwrap_or(0),
        )?;
        let pipe = session0::create_privileged_pipe(&boot.control_pipe)?;
        Ok((writer, pipe))
    })();
    let (ring_writer, control_pipe) = match setup {
        Ok(pair) => {
            let ack = SessionAgentBootstrapAck {
                ok: true,
                error: None,
            };
            bootstrap_pipe.send_raw(encode_message(&ack)?, &parent_alive)?;
            drop(bootstrap_pipe);
            pair
        }
        Err(error) => {
            let ack = SessionAgentBootstrapAck {
                ok: false,
                error: Some(format!("{error:#}")),
            };
            let _ = bootstrap_pipe.send_raw(encode_message(&ack)?, &parent_alive);
            return Err(error);
        }
    };

    // 3. Accept Session 0 `host-core` on the control pipe and enforce full identity checks.
    let accept_started = Instant::now();
    let accept_allowed = || parent_alive() && accept_started.elapsed() < Duration::from_secs(15);
    control_pipe
        .accept(accept_allowed)
        .context("host-core did not connect to session-agent control pipe")?;
    let core_pid = control_pipe.peer_pid(true)?;
    ensure!(
        core_pid == boot.core_pid,
        "session-agent control peer PID mismatch: expected {}, got {core_pid}",
        boot.core_pid
    );
    ensure!(
        process::session(core_pid)? == 0,
        "session-agent control peer must reside in Session 0"
    );
    process::verify_image(core_pid)?;
    ensure!(
        vault::is_host_process(core_pid)?,
        "session-agent control peer is not the host service identity"
    );

    // 4. Probe displays + bounded encoder capabilities, then perform AgentReady / HelloAck handshake.
    let mut cached_screens = capture::screens().unwrap_or_default();
    let capabilities = probe_capabilities(&cached_screens, &parent_alive);
    session0::send_agent_to_core(
        &control_pipe,
        &AgentToCore::AgentReady {
            protocol_version: PROTOCOL_VERSION,
            session_id: local_session,
            generation: boot.generation,
            screens: cached_screens.clone(),
            capabilities,
        },
        &parent_alive,
    )?;
    let hello = session0::recv_core_to_agent(&control_pipe, Duration::from_secs(10), &parent_alive)?;
    match hello {
        CoreToAgent::HelloAck {
            protocol_version,
            core_pid: ack_pid,
            generation: ack_gen,
        } => {
            ensure_protocol_version(protocol_version)?;
            ensure!(
                ack_pid == boot.core_pid && ack_gen == boot.generation,
                "session-agent HelloAck mismatch (pid={ack_pid}, gen={ack_gen})"
            );
        }
        other => anyhow::bail!("expected CoreToAgent::HelloAck, got {other:?}"),
    }

    tracing::info!(
        pid = std::process::id(),
        session = local_session,
        generation = boot.generation,
        core_pid,
        screens = cached_screens.len(),
        "session-agent connected to Session 0 host-core"
    );

    // 5. Start unified ring-writer + async stream-forwarder thread, and audio worker thread.
    // Control events (`ctrl_tx`) are prioritized ahead of best-effort `AudioOpusFrame` (`audio_out_tx`)
    // so audio bursts can never starve or drop RPC replies or stream lifecycle updates.
    let stop = Arc::new(AtomicBool::new(false));
    let cancel = CancellationToken::new();
    let ring_keyframe_requested = Arc::new(AtomicBool::new(false));
    let (ring_tx, ring_rx) = tokio_mpsc::channel::<(u64, Encoded)>(32);
    let (rt_handle, ring_thread) = spawn_ring_writer(
        ring_writer,
        ring_rx,
        ring_keyframe_requested.clone(),
        stop.clone(),
    )?;

    let (ctrl_tx, ctrl_rx) = std_mpsc::channel::<AgentToCore>();
    let (audio_out_tx, audio_out_rx) = std_mpsc::sync_channel::<AgentToCore>(32);
    let (audio_tx, audio_rx) = std_mpsc::sync_channel::<AudioConfigCmd>(16);
    let audio_thread = spawn_audio_worker(
        boot.generation,
        audio_rx,
        ctrl_tx.clone(),
        audio_out_tx,
        stop.clone(),
    )?;

    let mut streams: BTreeMap<u64, ActiveStream> = BTreeMap::new();
    let mut annotation_backend = AnnotationBackend::default();
    let mut next_display_poll = Instant::now() + DISPLAY_POLL_INTERVAL;
    let mut next_heartbeat = Instant::now() + HEARTBEAT_INTERVAL;

    let loop_result: Result<()> = (|| {
        while parent_alive() && !stop.load(Ordering::Acquire) {
            // Drain all currently available inbound commands first (prevents bidirectional pipe stall).
            let mut handled_any = false;
            while control_pipe.available_within(0)? {
                let cmd = session0::recv_core_to_agent(
                    &control_pipe,
                    Duration::from_secs(2),
                    &parent_alive,
                )?;
                handled_any = true;
                match cmd {
                    CoreToAgent::HelloAck { .. } => {}
                    CoreToAgent::SyncDisplays => {
                        let screens = capture::screens().unwrap_or_default();
                        cached_screens = screens.clone();
                        let _ = ctrl_tx.send(AgentToCore::DisplayChanged { screens });
                    }
                    CoreToAgent::StreamOpen {
                        stream_id,
                        key,
                        size,
                        source,
                        av1_visible_size,
                        gpu_compatibility,
                    } => {
                        if let Some(old) = streams.remove(&stream_id) {
                            old.forwarder.abort();
                        }
                        let (frame_tx, mut frame_rx) = tokio_mpsc::channel::<Encoded>(4);
                        let joining = encode_group::Joining {
                            frames: frame_tx,
                            clock: Instant::now(),
                            av1_visible_size,
                            start: pipeline::Start {
                                source,
                                gpu_compatibility,
                            },
                        };
                        let membership = encode_group::REGISTRY.join(
                            key,
                            size,
                            encode_group::MAX_ENCODERS,
                            joining,
                        );
                        let ring_tx_clone = ring_tx.clone();
                        let forwarder = rt_handle.spawn(async move {
                            while let Some(frame) = frame_rx.recv().await {
                                if ring_tx_clone.send((stream_id, frame)).await.is_err() {
                                    break;
                                }
                            }
                        });
                        streams.insert(
                            stream_id,
                            ActiveStream {
                                membership,
                                last_cursor: None,
                                forwarder,
                            },
                        );
                    }
                    CoreToAgent::StreamRetune { stream_id, key } => {
                        if let Some(active) = streams.get_mut(&stream_id) {
                            let _ = encode_group::REGISTRY.retune(&mut active.membership, &key);
                        }
                    }
                    CoreToAgent::StreamVote { stream_id, vote } => {
                        if let Some(active) = streams.get(&stream_id) {
                            active.membership.vote(vote);
                        }
                    }
                    CoreToAgent::StreamKeyframe { stream_id } => {
                        if let Some(active) = streams.get(&stream_id) {
                            active.membership.request_keyframe();
                        }
                    }
                    CoreToAgent::StreamFeedback {
                        stream_id,
                        held,
                        request,
                        rtt_us,
                    } => {
                        if let Some(active) = streams.get(&stream_id) {
                            active
                                .membership
                                .report(held, request, rtt_us.map(Duration::from_micros));
                        }
                    }
                    CoreToAgent::StreamClose { stream_id } => {
                        if let Some(old) = streams.remove(&stream_id) {
                            old.forwarder.abort();
                        }
                    }
                    CoreToAgent::AudioConfig {
                        enabled,
                        device_id,
                        exclude_calls,
                        bitrate_bps,
                    } => {
                        let _ = audio_tx.try_send(AudioConfigCmd {
                            enabled,
                            device_id,
                            exclude_calls,
                            bitrate_bps,
                        });
                    }
                    CoreToAgent::SetVirtualHdr {
                        request_id,
                        identity,
                        enabled,
                    } => {
                        let reply = match display::topology::set_virtual_hdr(&identity, enabled) {
                            Ok(changed) => AgentToCore::VirtualHdrResult {
                                request_id,
                                changed,
                                error: None,
                            },
                            Err(error) => AgentToCore::VirtualHdrResult {
                                request_id,
                                changed: false,
                                error: Some(format!("{error:#}")),
                            },
                        };
                        let _ = ctrl_tx.send(reply);
                    }
                    CoreToAgent::OverlayState { connected, summary } => {
                        let signed_in = process::logged_on(local_session);
                        tracing::debug!(
                            connected,
                            signed_in,
                            summary = %summary,
                            "session-agent overlay state updated"
                        );
                    }
                    CoreToAgent::AnnotationCommand {
                        request_id,
                        context,
                        ops,
                    } => {
                        let reply = handle_annotation(
                            &mut annotation_backend,
                            request_id,
                            context,
                            ops,
                            &cancel,
                        );
                        let _ = ctrl_tx.send(reply);
                    }
                    CoreToAgent::Shutdown => {
                        tracing::info!(generation = boot.generation, "session-agent received Shutdown");
                        return Ok(());
                    }
                }
            }

            // Propagate ring-buffer backpressure IDR latches to active encoders.
            if ring_keyframe_requested.swap(false, Ordering::AcqRel) {
                for active in streams.values() {
                    active.membership.request_keyframe();
                }
            }

            // Poll stream outputs, cursor updates, and pipeline endings.
            let mut ended_streams = Vec::new();
            for (&stream_id, active) in streams.iter_mut() {
                if let Some(output) = active.membership.output_changed() {
                    let _ = ctrl_tx.send(AgentToCore::StreamOutput { stream_id, output });
                }
                let cursor = active.membership.cursor();
                if cursor != active.last_cursor {
                    active.last_cursor = cursor.clone();
                    let _ = ctrl_tx.send(AgentToCore::StreamCursor { stream_id, cursor });
                }
                if let Some(reason) = active.membership.ended() {
                    let _ = ctrl_tx.send(AgentToCore::StreamEnded { stream_id, reason });
                    ended_streams.push(stream_id);
                }
            }
            for stream_id in ended_streams {
                if let Some(old) = streams.remove(&stream_id) {
                    old.forwarder.abort();
                }
            }

            // Periodic display topology refresh & heartbeat.
            let now = Instant::now();
            if now >= next_display_poll {
                next_display_poll = now + DISPLAY_POLL_INTERVAL;
                if let Ok(screens) = capture::screens()
                    && screens != cached_screens
                {
                    cached_screens = screens.clone();
                    let _ = ctrl_tx.send(AgentToCore::DisplayChanged { screens });
                }
            }
            if now >= next_heartbeat {
                next_heartbeat = now + HEARTBEAT_INTERVAL;
                let _ = ctrl_tx.send(AgentToCore::Heartbeat {
                    generation: boot.generation,
                });
            }

            // Flush prioritized control replies/events first, then best-effort audio packets.
            let mut sent_any = false;
            for _ in 0..16 {
                match ctrl_rx.try_recv() {
                    Ok(event) => {
                        session0::send_agent_to_core(&control_pipe, &event, &parent_alive)?;
                        sent_any = true;
                    }
                    Err(std_mpsc::TryRecvError::Empty) => break,
                    Err(std_mpsc::TryRecvError::Disconnected) => return Ok(()),
                }
            }
            for _ in 0..8 {
                match audio_out_rx.try_recv() {
                    Ok(event) => {
                        session0::send_agent_to_core(&control_pipe, &event, &parent_alive)?;
                        sent_any = true;
                    }
                    Err(std_mpsc::TryRecvError::Empty) | Err(std_mpsc::TryRecvError::Disconnected) => {
                        break;
                    }
                }
            }

            if !handled_any && !sent_any {
                let _ = control_pipe.available_within(2)?;
            }
        }
        Ok(())
    })();

    // Clean teardown: stop all encoders, audio capture, forwarders, and ring writer.
    stop.store(true, Ordering::Release);
    cancel.cancel();
    for (_, active) in std::mem::take(&mut streams) {
        active.forwarder.abort();
    }
    drop(audio_tx);
    drop(ring_tx);
    let _ = audio_thread.join();
    let _ = ring_thread.join();

    if let Err(error) = loop_result {
        tracing::info!(
            generation = boot.generation,
            error = %format!("{error:#}"),
            "session-agent control loop ended"
        );
    }
    Ok(())
}

fn connect_with_retry(
    pipe_name: &str,
    timeout: Duration,
    permitted: &impl Fn() -> bool,
) -> Result<Pipe> {
    let deadline = Instant::now() + timeout;
    loop {
        ensure!(permitted(), "session-agent startup cancelled");
        if let Some(pipe) = Pipe::client(pipe_name)? {
            return Ok(pipe);
        }
        ensure!(
            Instant::now() < deadline,
            "timed out waiting for bootstrap pipe {pipe_name}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn probe_capabilities(screens: &[capture::Screen], running: &impl Fn() -> bool) -> Vec<Capability> {
    let Some(screen) = screens.iter().find(|s| s.primary).or_else(|| screens.first()) else {
        return Vec::new();
    };
    let started = Instant::now();
    let active = || running() && started.elapsed() < PROBE_BUDGET;
    match (|| -> Result<Vec<Capability>> {
        let _runtime = encoder::Runtime::new()?;
        let mut desktop = capture::Desktop::open_selected(screen)?;
        encoder::probe(&mut desktop, &active)
    })() {
        Ok(caps) => caps,
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "session-agent encoder probe failed; continuing");
            Vec::new()
        }
    }
}

fn spawn_ring_writer(
    mut writer: MappedRingWriter,
    mut rx: tokio_mpsc::Receiver<(u64, Encoded)>,
    keyframe_flag: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) -> Result<(tokio::runtime::Handle, std::thread::JoinHandle<()>)> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .context("failed to build session-agent ring runtime")?;
    let handle = rt.handle().clone();
    let thread = std::thread::Builder::new()
        .name("session-agent-ring".into())
        .spawn(move || {
            rt.block_on(async move {
                let mut next_frame_id = 1u64;
                while !stop.load(Ordering::Acquire) {
                    let received = tokio::select! {
                        maybe = rx.recv() => match maybe {
                            Some(item) => Some(item),
                            None => break,
                        },
                        _ = tokio::time::sleep(Duration::from_millis(20)) => None,
                    };
                    if let Some((stream_id, frame)) = received {
                        let (now_qpc, qpc_freq) = query_qpc();
                        let now = Instant::now();
                        let timing = frame.timing.map(|t| WireTiming {
                            captured_qpc: instant_to_qpc(t.captured, now, now_qpc, qpc_freq),
                            encode_started_qpc: instant_to_qpc(
                                t.encode_started,
                                now,
                                now_qpc,
                                qpc_freq,
                            ),
                            encode_finished_qpc: instant_to_qpc(
                                t.encode_finished,
                                now,
                                now_qpc,
                                qpc_freq,
                            ),
                        });
                        let frame_ref =
                            RingFrameRef::from_encoded(stream_id, next_frame_id, &frame, timing);
                        next_frame_id = next_frame_id.wrapping_add(1);
                        match writer.write(&frame_ref) {
                            Ok(WriteOutcome::Written) => {}
                            Ok(WriteOutcome::DroppedBackpressure) => {
                                keyframe_flag.store(true, Ordering::Release);
                            }
                            Err(error) => {
                                tracing::debug!(%error, "session-agent ring write stopped");
                                break;
                            }
                        }
                    }
                    if writer.take_keyframe_requested() {
                        keyframe_flag.store(true, Ordering::Release);
                    }
                }
            });
        })
        .context("failed to spawn session-agent ring writer thread")?;
    Ok((handle, thread))
}

fn spawn_audio_worker(
    generation: u64,
    rx: std_mpsc::Receiver<AudioConfigCmd>,
    ctrl_outbound: std_mpsc::Sender<AgentToCore>,
    audio_outbound: std_mpsc::SyncSender<AgentToCore>,
    stop: Arc<AtomicBool>,
) -> Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("session-agent-audio".into())
        .spawn(move || {
            let mut config = AudioConfigCmd {
                enabled: false,
                device_id: None,
                exclude_calls: false,
                bitrate_bps: 192_000,
            };
            let mut devices: Option<loopback::Devices> = None;
            let mut endpoint: Option<loopback::Endpoint> = None;
            let mut stream: Option<loopback::Subscription> = None;
            let mut active_leave = loopback::Leave::Nothing;
            let mut next_check = Instant::now();
            let mut last_status: Option<(bool, String, String, Option<String>, Vec<AudioDeviceInfo>)> =
                None;

            let encoder_state = Arc::new(Mutex::new(None::<(u32, OpusEncoder, u32)>));

            while !stop.load(Ordering::Acquire) {
                while let Ok(next_cfg) = rx.try_recv() {
                    if next_cfg != config {
                        let need_reopen = next_cfg.device_id != config.device_id
                            || next_cfg.exclude_calls != config.exclude_calls
                            || !next_cfg.enabled;
                        config = next_cfg;
                        if need_reopen {
                            stream = None;
                            endpoint = None;
                            next_check = Instant::now();
                        }
                    }
                }

                if !config.enabled {
                    stream = None;
                    endpoint = None;
                    devices = None;
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }

                let now = Instant::now();
                let mut report_error: Option<String> = None;
                let mut device_list = Vec::new();
                if devices.is_none() {
                    match loopback::Devices::new() {
                        Ok(d) => devices = Some(d),
                        Err(err) => report_error = Some(format!("{err:#}")),
                    }
                }
                if let Some(monitor) = devices.as_ref() {
                    let change = monitor.changes(endpoint.as_ref().map(|e| e.id.as_str()));
                    if change.refresh || change.rebuild || now >= next_check || endpoint.is_none() {
                        if let Ok(list) = monitor.list() {
                            device_list = list
                                .into_iter()
                                .map(|ep| AudioDeviceInfo {
                                    name: ep.name(),
                                    id: ep.id,
                                })
                                .collect();
                        }
                        match monitor.endpoint(config.device_id.as_deref()) {
                            Ok(selected) => {
                                let different = endpoint.as_ref().map(|e| &e.id)
                                    != selected.as_ref().map(|e| &e.id);
                                if different || change.rebuild {
                                    stream = None;
                                }
                                endpoint = selected;
                            }
                            Err(err) => {
                                stream = None;
                                endpoint = None;
                                report_error = Some(format!("{err:#}"));
                            }
                        }
                        next_check = now + Duration::from_secs(2);
                    }
                }

                let desired_leave = if !config.exclude_calls {
                    loopback::Leave::Nothing
                } else if config.device_id.is_none()
                    && process_loopback::supported()
                    && let Some(pid) = process_loopback::control_center()
                {
                    loopback::Leave::Process(pid)
                } else {
                    loopback::Leave::Calls
                };
                if stream.is_some() && desired_leave != active_leave {
                    stream = None;
                }

                if stream.is_none()
                    && let Some(ep) = endpoint.as_ref()
                {
                    let enc_state = encoder_state.clone();
                    let out_tx = audio_outbound.clone();
                    let target_bps = config.bitrate_bps.clamp(32_000, 256_000);
                    let cb: loopback::Samples = Arc::new(move |pcm, _| {
                        let mut guard = enc_state.lock().unwrap_or_else(|e| e.into_inner());
                        let need_init = guard.as_ref().is_none_or(|(bps, _, _)| *bps != target_bps);
                        if need_init {
                            match OpusEncoder::new(
                                Channels::Stereo,
                                SampleRate::Hz48000,
                                Application::Audio,
                            ) {
                                Ok(mut enc) => {
                                    let _ = enc.set_bitrate(Bitrate::Value(target_bps));
                                    let _ = enc.set_complexity(6);
                                    *guard = Some((target_bps, enc, 0));
                                }
                                Err(_) => return,
                            }
                        }
                        let Some((_, enc, rtp_ts)) = guard.as_mut() else {
                            return;
                        };
                        let mut buf = [0u8; 4000];
                        if let Ok(len) = enc.encode_float_to_slice(&pcm, &mut buf) {
                            let ts = *rtp_ts;
                            *rtp_ts = rtp_ts.wrapping_add(BLOCK as u32);
                            let _ = out_tx.try_send(AgentToCore::AudioOpusFrame {
                                generation,
                                timestamp_rtp: ts,
                                opus: buf[..len].to_vec(),
                            });
                        }
                    });
                    match loopback::subscribe(ep, desired_leave, cb) {
                        Ok(sub) => {
                            active_leave = desired_leave;
                            stream = Some(sub);
                        }
                        Err(err) => {
                            report_error = Some(format!("{err:#}"));
                        }
                    }
                }

                let mut capturing = false;
                if let Some(sub) = stream.as_mut() {
                    if let Err(err) = sub.poll() {
                        report_error = Some(format!("{err:#}"));
                        stream = None;
                    } else {
                        capturing = sub.producing();
                    }
                }

                let ep_id = endpoint.as_ref().map(|e| e.id.clone()).unwrap_or_default();
                let ep_name = endpoint.as_ref().map(|e| e.name()).unwrap_or_default();
                let devices_snapshot = if device_list.is_empty() {
                    last_status
                        .as_ref()
                        .map(|s| s.4.clone())
                        .unwrap_or_default()
                } else {
                    device_list
                };
                let status_tuple = (
                    capturing,
                    ep_id.clone(),
                    ep_name.clone(),
                    report_error.clone(),
                    devices_snapshot.clone(),
                );
                if last_status.as_ref() != Some(&status_tuple) {
                    last_status = Some(status_tuple);
                    let _ = ctrl_outbound.send(AgentToCore::AudioStatus {
                        capturing,
                        endpoint_id: ep_id,
                        device: ep_name,
                        error: report_error,
                        devices: devices_snapshot,
                    });
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        })
        .context("failed to spawn session-agent audio thread")
}

fn handle_annotation(
    backend: &mut AnnotationBackend,
    request_id: u64,
    context: AnnotationContext,
    raw_ops: Vec<Vec<u8>>,
    cancel: &CancellationToken,
) -> AgentToCore {
    let mut decoded_ops = Vec::with_capacity(raw_ops.len());
    for raw in raw_ops {
        match crate::protocol::annotation::Annotation::decode(raw.as_slice()) {
            Ok(msg) => {
                if let Some(op) = msg.op {
                    decoded_ops.push(op);
                } else {
                    return AgentToCore::AnnotationResult {
                        request_id,
                        outcomes: Vec::new(),
                        error: Some("annotation frame missing op".into()),
                    };
                }
            }
            Err(error) => {
                return AgentToCore::AnnotationResult {
                    request_id,
                    outcomes: Vec::new(),
                    error: Some(format!("annotation decode failed: {error}")),
                };
            }
        }
    }
    let op_refs: Vec<&crate::protocol::annotation::Op> = decoded_ops.iter().collect();
    let host_context = AnnotationHostContext {
        allowed: context.allowed,
        current: context.current,
        screens: context.screens,
    };
    match backend.exchange(host_context, &op_refs, cancel) {
        Ok(outcomes) => AgentToCore::AnnotationResult {
            request_id,
            outcomes: outcomes
                .into_iter()
                .map(|res| res.err().map(map_refusal))
                .collect(),
            error: None,
        },
        Err(error) => AgentToCore::AnnotationResult {
            request_id,
            outcomes: Vec::new(),
            error: Some(format!("{error:#}")),
        },
    }
}

fn map_refusal(refusal: AnnotationHostRefusal) -> AnnotationRefusal {
    match refusal {
        AnnotationHostRefusal::SignedOut => AnnotationRefusal::SignedOut,
        AnnotationHostRefusal::Locked => AnnotationRefusal::Locked,
        AnnotationHostRefusal::NotAllowed => AnnotationRefusal::NotAllowed,
        AnnotationHostRefusal::Off => AnnotationRefusal::Off,
        AnnotationHostRefusal::Invalid => AnnotationRefusal::Invalid,
        AnnotationHostRefusal::Failed => AnnotationRefusal::Failed,
    }
}
