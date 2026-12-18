//! Session 0 IPC-backed [`VideoPublisher`] and control-plane coordinator.
//!
//! Runs inside Session 0 `host-core` (`LocalService` + Service SID) and manages:
//! - Multi-subscriber stream sharing (`encode_group::choose` / `aggregate`),
//!   so multiple viewers watching the same display share one `session-agent`
//!   encoder and one ring-buffer stream.
//! - Fan-out of compressed frames received from the shared-memory [`RingFrame`]
//!   with monotonic RTP timestamp rebasing across hot `session-agent` swaps.
//! - Hot-reattachment and crash recovery: detaching an old `session-agent` keeps
//!   active [`VideoSubscription`]s alive and replays `StreamOpen` + `StreamVote`
//!   + `StreamKeyframe` as soon as the replacement `session-agent` attaches.
//! - Correlated control-plane RPCs (`SetVirtualHdr`, `AnnotationCommand`) that
//!   fail fast on agent detach instead of hanging until timeout.

use super::protocol::{
    AgentToCore, AnnotationContext, AnnotationRefusal, CoreToAgent,
};
use super::ring_buffer::RingFrame;
use crate::media::encoding::{Capability, Encoded};
use crate::media::publish::encode_group::{End, Joining, Key, Output, Vote};
use crate::media::publish::parameters::MIN_ENCODER_RATE;
use crate::media::publish::publisher::{VideoPublisher, VideoSubscription};
use crate::media::publish::recovery;
use crate::platform::cursor_shape::Snapshot as CursorSnapshot;
use anyhow::{Context, Result, anyhow};
use farwing_client_core::media::capture::{Screen, Source};
use farwing_client_core::media::publish::encode_group::{Choice, aggregate, choose};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, mpsc as std_mpsc};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// A member waiting for a keyframe asks again after this long.
const KEYFRAME_RETRY: Duration = Duration::from_secs(1);

/// Maximum negative QPC-to-Instant skew tolerated on a newly joined member's initial IDR frame.
const INITIAL_IDR_SKEW_TOLERANCE: Duration = Duration::from_millis(50);

/// Abstract downlink command sink to the currently attached `session-agent`.
pub(crate) trait CoreCommandSink: Send + Sync {
    fn send(&self, cmd: CoreToAgent) -> Result<()>;
}

struct AttachedAgent {
    generation: u64,
    session_id: u32,
    sink: Arc<dyn CoreCommandSink>,
}

struct StreamMember {
    observer: bool,
    av1_visible_size: bool,
    forwarded: Option<(u64, usize)>,
    vote: Option<Vote>,
    frames: mpsc::Sender<Encoded>,
    clock: Instant,
    awaiting: bool,
    asked: Option<Instant>,
    bytes: u64,
    last: Option<Instant>,
    last_ts_100ns: Option<i64>,
}

impl StreamMember {
    fn new(
        frames: mpsc::Sender<Encoded>,
        clock: Instant,
        observer: bool,
        av1_visible_size: bool,
    ) -> Self {
        Self {
            observer,
            av1_visible_size,
            forwarded: None,
            vote: None,
            frames,
            clock,
            awaiting: true,
            asked: None,
            bytes: 0,
            last: None,
            last_ts_100ns: None,
        }
    }

    fn active(&self) -> bool {
        self.vote.is_some_and(|v| v.peak >= MIN_ENCODER_RATE)
    }
}

struct StreamInner {
    size: (u32, u32),
    source: Source,
    gpu_compatibility: bool,
    members: BTreeMap<u64, StreamMember>,
    output_revision: u64,
    output: Option<(u64, Output)>,
    cursor: Option<CursorSnapshot>,
    end: Option<End>,
    last_sent_vote: Option<Option<Vote>>,
    /// Per-generation anchor mapping agent-relative `timestamp_100ns` to local `Instant`.
    gen_clock: Option<(u64, Instant)>,
}

struct IpcStream {
    stream_id: u64,
    key: Mutex<Key>,
    inner: Mutex<StreamInner>,
}

impl IpcStream {
    fn lock_key(&self) -> MutexGuard<'_, Key> {
        self.key.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_inner(&self) -> MutexGuard<'_, StreamInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn key(&self) -> Key {
        self.lock_key().clone()
    }

    fn aggregate_from(inner: &StreamInner) -> Option<Vote> {
        aggregate(
            inner.members.values().filter_map(|m| m.vote),
            MIN_ENCODER_RATE,
        )
    }

    fn aggregate(&self) -> Option<Vote> {
        Self::aggregate_from(&self.lock_inner())
    }

    fn av1_visible_size_from(inner: &StreamInner) -> bool {
        inner.members.values().all(|m| m.av1_visible_size)
    }
}

type HdrReply = std::result::Result<bool, String>;
type AnnotationReply = std::result::Result<Vec<Option<AnnotationRefusal>>, String>;

#[derive(Default)]
struct PublisherState {
    attached: Option<AttachedAgent>,
    screens: Vec<Screen>,
    capabilities: Vec<Capability>,
    streams: BTreeMap<u64, Arc<IpcStream>>,
    overlay_state: Option<(bool, String)>,
    pending_hdr: BTreeMap<u64, std_mpsc::SyncSender<HdrReply>>,
    pending_annotation: BTreeMap<u64, std_mpsc::SyncSender<AnnotationReply>>,
}

/// Session 0 IPC video publisher & control-plane state holder.
///
/// Lock discipline: `state` and `IpcStream::inner` are never held while calling
/// [`CoreCommandSink::send`], eliminating AB-BA deadlocks with the pipe I/O thread.
pub(crate) struct IpcVideoPublisher {
    state: Mutex<PublisherState>,
    next_id: AtomicU64,
    next_request_id: AtomicU64,
    transitioning: AtomicBool,
}

static ACTIVE_IPC_VIDEO: OnceLock<Arc<IpcVideoPublisher>> = OnceLock::new();

/// Install the process-wide Session 0 [`IpcVideoPublisher`] inside Session 0 `host-core`.
pub(crate) fn install_active(
    publisher: Arc<IpcVideoPublisher>,
) -> std::result::Result<(), Arc<IpcVideoPublisher>> {
    ACTIVE_IPC_VIDEO.set(publisher)
}

/// Return the active Session 0 [`IpcVideoPublisher`] if this process is Session 0 `host-core`.
pub(crate) fn active() -> Option<Arc<IpcVideoPublisher>> {
    ACTIVE_IPC_VIDEO.get().cloned()
}

/// Whether this process is running with the Session 0 IPC video backend installed.
pub(crate) fn is_active() -> bool {
    ACTIVE_IPC_VIDEO.get().is_some()
}

impl Default for IpcVideoPublisher {
    fn default() -> Self {
        Self::new()
    }
}

impl IpcVideoPublisher {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(PublisherState::default()),
            next_id: AtomicU64::new(1),
            next_request_id: AtomicU64::new(1),
            transitioning: AtomicBool::new(false),
        }
    }

    /// Mark that the interactive session is transitioning so peer tracks freeze
    /// GoogCC bitrate estimation immediately without tearing down subscriptions.
    pub(crate) fn begin_transition(&self) {
        self.transitioning.store(true, Ordering::Release);
    }

    /// Clear the explicit transition flag after a replacement `session-agent` attaches.
    pub(crate) fn end_transition(&self) {
        self.transitioning.store(false, Ordering::Release);
    }

    /// True while a session transition is in flight OR while no `session-agent` is attached.
    pub(crate) fn is_transitioning(&self) -> bool {
        self.transitioning.load(Ordering::Acquire) || self.attached_info().is_none()
    }

    fn lock_state(&self) -> MutexGuard<'_, PublisherState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn send_commands(sink: Option<Arc<dyn CoreCommandSink>>, commands: Vec<CoreToAgent>) {
        let Some(sink) = sink else {
            return;
        };
        for cmd in commands {
            if let Err(error) = sink.send(cmd) {
                tracing::debug!(%error, "session0 ipc video command send failed");
                break;
            }
        }
    }

    /// Current attached generation & session ID, if any.
    pub(crate) fn attached_info(&self) -> Option<(u64, u32)> {
        self.lock_state()
            .attached
            .as_ref()
            .map(|a| (a.generation, a.session_id))
    }

    /// Cached interactive-session screens reported by the active `session-agent`.
    pub(crate) fn screens(&self) -> Vec<Screen> {
        self.lock_state().screens.clone()
    }

    /// Cached encoder capabilities reported by the active `session-agent`.
    pub(crate) fn capabilities(&self) -> Vec<Capability> {
        self.lock_state().capabilities.clone()
    }

    /// Active logical stream count (for diagnostics & tests).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn stream_count(&self) -> usize {
        self.lock_state().streams.len()
    }

    /// Bind a newly ready `session-agent` and replay all active streams + votes + IDR requests.
    pub(crate) fn attach_agent(
        &self,
        generation: u64,
        session_id: u32,
        sink: Arc<dyn CoreCommandSink>,
        screens: Vec<Screen>,
        capabilities: Vec<Capability>,
    ) {
        let now = Instant::now();
        let commands = {
            let mut state = self.lock_state();
            // Fail any stale RPCs left from a prior generation before switching.
            for (_, tx) in std::mem::take(&mut state.pending_hdr) {
                let _ = tx.try_send(Err("session-agent replaced".into()));
            }
            for (_, tx) in std::mem::take(&mut state.pending_annotation) {
                let _ = tx.try_send(Err("session-agent replaced".into()));
            }
            state.attached = Some(AttachedAgent {
                generation,
                session_id,
                sink: sink.clone(),
            });
            state.screens = screens.clone();
            state.capabilities = capabilities;

            let mut cmds = Vec::new();
            for stream in state.streams.values() {
                let mut key = stream.key();
                let mut inner = stream.lock_inner();
                if inner.end.is_some() {
                    continue;
                }
                if let Source::Screen(old_screen) = &inner.source {
                    if let Some(matched) = resolve_screen(old_screen, &screens) {
                        key.source = matched.device_name.clone();
                        *stream.lock_key() = key.clone();
                        inner.source = Source::Screen(matched);
                    }
                }
                for member in inner.members.values_mut() {
                    member.awaiting = true;
                    member.asked = Some(now);
                }
                inner.gen_clock = None;
                let vote = IpcStream::aggregate_from(&inner);
                inner.last_sent_vote = Some(vote);
                let av1_visible_size = IpcStream::av1_visible_size_from(&inner);
                cmds.push(CoreToAgent::StreamOpen {
                    stream_id: stream.stream_id,
                    key,
                    size: inner.size,
                    source: inner.source.clone(),
                    av1_visible_size,
                    gpu_compatibility: inner.gpu_compatibility,
                });
                if vote.is_some() {
                    cmds.push(CoreToAgent::StreamVote {
                        stream_id: stream.stream_id,
                        vote,
                    });
                }
                cmds.push(CoreToAgent::StreamKeyframe {
                    stream_id: stream.stream_id,
                });
            }
            if let Some((connected, summary)) = state.overlay_state.clone() {
                cmds.push(CoreToAgent::OverlayState { connected, summary });
            }
            cmds
        };
        self.transitioning.store(false, Ordering::Release);
        Self::send_commands(Some(sink), commands);
    }

    /// Detach the given `session-agent` generation without terminating live subscriptions.
    /// A stale detach for an older generation is ignored once a newer generation has attached.
    pub(crate) fn detach_agent(&self, generation: u64) {
        let mut state = self.lock_state();
        if state
            .attached
            .as_ref()
            .is_none_or(|a| a.generation != generation)
        {
            return;
        }
        state.attached = None;
        for (_, tx) in std::mem::take(&mut state.pending_hdr) {
            let _ = tx.try_send(Err("session-agent detached".into()));
        }
        for (_, tx) in std::mem::take(&mut state.pending_annotation) {
            let _ = tx.try_send(Err("session-agent detached".into()));
        }
        for stream in state.streams.values() {
            let mut inner = stream.lock_inner();
            for member in inner.members.values_mut() {
                member.awaiting = true;
                member.asked = None;
            }
            inner.last_sent_vote = None;
            inner.gen_clock = None;
        }
    }

    /// Request a fresh display enumeration from the active `session-agent`.
    pub(crate) fn sync_displays(&self) -> Result<()> {
        let sink = self
            .lock_state()
            .attached
            .as_ref()
            .map(|a| a.sink.clone())
            .context("session-agent not attached")?;
        sink.send(CoreToAgent::SyncDisplays)
    }

    /// Update the interactive-session participant overlay state (replayed on future attaches).
    pub(crate) fn set_overlay_state(&self, connected: bool, summary: String) {
        let sink = {
            let mut state = self.lock_state();
            state.overlay_state = Some((connected, summary.clone()));
            state.attached.as_ref().map(|a| a.sink.clone())
        };
        Self::send_commands(sink, vec![CoreToAgent::OverlayState { connected, summary }]);
    }

    /// Toggle HDR on a virtual display via the active `session-agent` with bounded wait.
    pub(crate) fn set_virtual_hdr(
        &self,
        identity: &str,
        enabled: bool,
        timeout: Duration,
    ) -> Result<bool> {
        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = std_mpsc::sync_channel(1);
        let sink = {
            let mut state = self.lock_state();
            let Some(sink) = state.attached.as_ref().map(|a| a.sink.clone()) else {
                anyhow::bail!("session-agent not attached");
            };
            state.pending_hdr.insert(request_id, tx);
            sink
        };
        if let Err(err) = sink.send(CoreToAgent::SetVirtualHdr {
            request_id,
            identity: identity.to_owned(),
            enabled,
        }) {
            self.lock_state().pending_hdr.remove(&request_id);
            return Err(err);
        }
        match rx.recv_timeout(timeout) {
            Ok(Ok(changed)) => Ok(changed),
            Ok(Err(message)) => Err(anyhow!(message)),
            Err(_) => {
                self.lock_state().pending_hdr.remove(&request_id);
                anyhow::bail!("session-agent SetVirtualHdr timed out")
            }
        }
    }

    /// Execute a batch of prost-encoded annotation ops in Session N via `session-agent`.
    pub(crate) fn exchange_annotation(
        &self,
        context: AnnotationContext,
        ops: Vec<Vec<u8>>,
        timeout: Duration,
    ) -> Result<Vec<Option<AnnotationRefusal>>> {
        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = std_mpsc::sync_channel(1);
        let sink = {
            let mut state = self.lock_state();
            let Some(sink) = state.attached.as_ref().map(|a| a.sink.clone()) else {
                anyhow::bail!("session-agent not attached");
            };
            state.pending_annotation.insert(request_id, tx);
            sink
        };
        if let Err(err) = sink.send(CoreToAgent::AnnotationCommand {
            request_id,
            context,
            ops,
        }) {
            self.lock_state().pending_annotation.remove(&request_id);
            return Err(err);
        }
        match rx.recv_timeout(timeout) {
            Ok(Ok(outcomes)) => Ok(outcomes),
            Ok(Err(message)) => Err(anyhow!(message)),
            Err(_) => {
                self.lock_state().pending_annotation.remove(&request_id);
                anyhow::bail!("session-agent AnnotationCommand timed out")
            }
        }
    }

    /// Handle one uplink control event from `session-agent` generation `generation`.
    /// Stale-generation events are ignored to prevent races across hot swaps.
    pub(crate) fn on_agent_event(&self, generation: u64, event: AgentToCore) {
        let mut state = self.lock_state();
        if state
            .attached
            .as_ref()
            .is_none_or(|a| a.generation != generation)
        {
            return;
        }
        match event {
            AgentToCore::DisplayChanged { screens } => {
                state.screens = screens;
            }
            AgentToCore::StreamOutput { stream_id, output } => {
                if let Some(stream) = state.streams.get(&stream_id) {
                    let mut inner = stream.lock_inner();
                    if inner
                        .output
                        .as_ref()
                        .is_some_and(|(_, current)| *current == output)
                    {
                        return;
                    }
                    inner.output_revision += 1;
                    inner.output = Some((inner.output_revision, output));
                }
            }
            AgentToCore::StreamCursor { stream_id, cursor } => {
                if let Some(stream) = state.streams.get(&stream_id) {
                    stream.lock_inner().cursor = cursor;
                }
            }
            AgentToCore::StreamEnded { stream_id, reason } => {
                if let Some(stream) = state.streams.get(&stream_id) {
                    stream.lock_inner().end = Some(reason);
                }
            }
            AgentToCore::VirtualHdrResult {
                request_id,
                changed,
                error,
            } => {
                if let Some(tx) = state.pending_hdr.remove(&request_id) {
                    let reply = match error {
                        Some(msg) => Err(msg),
                        None => Ok(changed),
                    };
                    let _ = tx.try_send(reply);
                }
            }
            AgentToCore::AnnotationResult {
                request_id,
                outcomes,
                error,
            } => {
                if let Some(tx) = state.pending_annotation.remove(&request_id) {
                    let reply = match error {
                        Some(msg) => Err(msg),
                        None => Ok(outcomes),
                    };
                    let _ = tx.try_send(reply);
                }
            }
            AgentToCore::AgentReady { .. }
            | AgentToCore::AudioOpusFrame { .. }
            | AgentToCore::AudioStatus { .. }
            | AgentToCore::FrameAvailable { .. }
            | AgentToCore::Heartbeat { .. } => {}
        }
    }

    /// Fan out one encoded video frame read from the shared-memory ring buffer.
    /// Returns the number of active subscribers that received the frame.
    pub(crate) fn on_ring_frame(
        &self,
        generation: u64,
        frame: RingFrame,
        now_qpc: i64,
        qpc_freq: i64,
    ) -> usize {
        let stream_id = frame.stream_id;
        let (sink, stream) = {
            let state = self.lock_state();
            let Some(attached) = state.attached.as_ref() else {
                return 0;
            };
            if attached.generation != generation {
                return 0;
            }
            let Some(stream) = state.streams.get(&stream_id).cloned() else {
                return 0;
            };
            (attached.sink.clone(), stream)
        };

        let encoded = frame.into_encoded(now_qpc, qpc_freq);
        let now = Instant::now();
        let captured = encoded.timing.map(|t| t.captured).unwrap_or(now);
        let offset = Duration::from_nanos(encoded.timestamp_100ns.max(0) as u64 * 100);

        let mut delivered = 0usize;
        let mut need_keyframe = false;
        {
            let mut inner = stream.lock_inner();
            if inner.end.is_some() {
                return 0;
            }
            let anchor = match inner.gen_clock {
                Some((g, anchor)) if g == generation => anchor,
                _ => {
                    let anchor = captured.checked_sub(offset).unwrap_or(captured);
                    inner.gen_clock = Some((generation, anchor));
                    anchor
                }
            };
            let frame_time = anchor + offset;
            let bytes = encoded.data.len() as u64;

            for member in inner.members.values_mut() {
                if !member.active() {
                    member.awaiting = true;
                    continue;
                }
                if member.awaiting && !encoded.keyframe {
                    if member
                        .asked
                        .is_none_or(|at| now.saturating_duration_since(at) >= KEYFRAME_RETRY)
                    {
                        member.asked = Some(now);
                        need_keyframe = true;
                    }
                    continue;
                }
                let since = if let Some(delta) = frame_time.checked_duration_since(member.clock) {
                    delta
                } else if encoded.keyframe
                    && member.clock.saturating_duration_since(frame_time)
                        <= INITIAL_IDR_SKEW_TOLERANCE
                {
                    Duration::ZERO
                } else {
                    continue;
                };
                let mut ts_100ns = (since.as_nanos() / 100) as i64;
                if let Some(prev) = member.last_ts_100ns
                    && ts_100ns <= prev
                {
                    ts_100ns = prev.saturating_add(1);
                }
                let rebased = Encoded {
                    data: encoded.data.clone(),
                    keyframe: encoded.keyframe,
                    timestamp_100ns: ts_100ns,
                    is_new: encoded.is_new,
                    timing: encoded.timing,
                    format: encoded.format,
                    color: encoded.color,
                    meta: encoded.meta,
                    ltr: Default::default(),
                };
                match member.frames.try_send(rebased) {
                    Ok(()) => {
                        if encoded.keyframe {
                            member.awaiting = false;
                            member.asked = None;
                        }
                        member.bytes = member.bytes.saturating_add(bytes);
                        member.last = Some(now);
                        member.last_ts_100ns = Some(ts_100ns);
                        delivered += 1;
                    }
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        member.awaiting = true;
                        if member
                            .asked
                            .is_none_or(|at| now.saturating_duration_since(at) >= KEYFRAME_RETRY)
                        {
                            member.asked = Some(now);
                            need_keyframe = true;
                        }
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {}
                }
            }
        }
        if need_keyframe {
            Self::send_commands(Some(sink), vec![CoreToAgent::StreamKeyframe { stream_id }]);
        }
        delivered
    }

    fn join_with(
        self: &Arc<Self>,
        key: Key,
        size: (u32, u32),
        limit: usize,
        any: bool,
        joining: Joining,
    ) -> Box<dyn VideoSubscription> {
        let member_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let member = StreamMember::new(joining.frames, joining.clock, false, joining.av1_visible_size);
        let (stream, sink, commands) = {
            let mut state = self.lock_state();
            let open: Vec<Arc<IpcStream>> = state
                .streams
                .values()
                .filter(|s| s.lock_inner().end.is_none())
                .cloned()
                .collect();
            let existing: Vec<(Key, (u32, u32))> = open
                .iter()
                .map(|s| (s.key(), s.lock_inner().size))
                .collect();
            let choice = match choose(&existing, &key, size, limit) {
                Choice::OverLimit if any => Choice::Create,
                choice => choice,
            };
            let sink = state.attached.as_ref().map(|a| a.sink.clone());
            match choice {
                Choice::Exact(index) | Choice::Closest(index) => {
                    let stream = open[index].clone();
                    let stream_id = stream.stream_id;
                    stream.lock_inner().members.insert(member_id, member);
                    let cmds = vec![CoreToAgent::StreamKeyframe { stream_id }];
                    (stream, sink, cmds)
                }
                Choice::Create | Choice::OverLimit => {
                    let stream_id = self.next_id.fetch_add(1, Ordering::Relaxed);
                    let stream = Arc::new(IpcStream {
                        stream_id,
                        key: Mutex::new(key.clone()),
                        inner: Mutex::new(StreamInner {
                            size,
                            source: joining.start.source.clone(),
                            gpu_compatibility: joining.start.gpu_compatibility,
                            members: BTreeMap::from([(member_id, member)]),
                            output_revision: 0,
                            output: None,
                            cursor: None,
                            end: None,
                            last_sent_vote: None,
                            gen_clock: None,
                        }),
                    });
                    state.streams.insert(stream_id, stream.clone());
                    let cmds = vec![CoreToAgent::StreamOpen {
                        stream_id,
                        key: key.clone(),
                        size,
                        source: joining.start.source,
                        av1_visible_size: joining.av1_visible_size,
                        gpu_compatibility: joining.start.gpu_compatibility,
                    }];
                    (stream, sink, cmds)
                }
            }
        };
        Self::send_commands(sink, commands);
        Box::new(IpcVideoSubscription {
            publisher: self.clone(),
            stream,
            member_id,
            wanted: key,
            output_seen: 0,
            bytes_seen: (Instant::now(), 0),
        })
    }

    fn retune_member(&self, stream: &Arc<IpcStream>, member_id: u64, key: &Key) -> bool {
        let (sink, cmd) = {
            let state = self.lock_state();
            let current = stream.key();
            let alone = {
                let inner = stream.lock_inner();
                inner.end.is_none()
                    && inner
                        .members
                        .iter()
                        .all(|(id, member)| *id == member_id || member.observer)
            };
            let elsewhere = state.streams.values().any(|other| {
                !Arc::ptr_eq(other, stream)
                    && other.lock_inner().end.is_none()
                    && other.key() == *key
            });
            if !current.can_retune_to(key) || !alone || elsewhere {
                return false;
            }
            *stream.lock_key() = key.clone();
            let sink = state.attached.as_ref().map(|a| a.sink.clone());
            (
                sink,
                CoreToAgent::StreamRetune {
                    stream_id: stream.stream_id,
                    key: key.clone(),
                },
            )
        };
        Self::send_commands(sink, vec![cmd]);
        true
    }

    fn update_vote(&self, stream: &Arc<IpcStream>, member_id: u64, vote: Option<Vote>) {
        let (sink, cmds) = {
            let state = self.lock_state();
            let mut inner = stream.lock_inner();
            let Some(member) = inner.members.get_mut(&member_id) else {
                return;
            };
            let was_active = member.active();
            member.vote = vote;
            let became_active_awaiting = !was_active && member.active() && member.awaiting;
            if became_active_awaiting {
                member.asked = Some(Instant::now());
            }
            let agg = IpcStream::aggregate_from(&inner);
            let mut cmds = Vec::new();
            if inner.last_sent_vote != Some(agg) {
                inner.last_sent_vote = Some(agg);
                cmds.push(CoreToAgent::StreamVote {
                    stream_id: stream.stream_id,
                    vote: agg,
                });
            }
            if became_active_awaiting {
                cmds.push(CoreToAgent::StreamKeyframe {
                    stream_id: stream.stream_id,
                });
            }
            if cmds.is_empty() {
                return;
            }
            let sink = state.attached.as_ref().map(|a| a.sink.clone());
            (sink, cmds)
        };
        Self::send_commands(sink, cmds);
    }

    fn request_keyframe_for(&self, stream: &Arc<IpcStream>, member_id: u64) {
        let sink = {
            let state = self.lock_state();
            let mut inner = stream.lock_inner();
            if let Some(member) = inner.members.get_mut(&member_id) {
                member.awaiting = true;
                member.asked = Some(Instant::now());
            }
            state.attached.as_ref().map(|a| a.sink.clone())
        };
        Self::send_commands(
            sink,
            vec![CoreToAgent::StreamKeyframe {
                stream_id: stream.stream_id,
            }],
        );
    }

    fn report_feedback(
        &self,
        stream: &Arc<IpcStream>,
        held: Option<recovery::Held>,
        request: Option<recovery::Request>,
        rtt: Option<Duration>,
    ) {
        if held.is_none() && request.is_none() && rtt.is_none() {
            return;
        }
        let sink = self.lock_state().attached.as_ref().map(|a| a.sink.clone());
        Self::send_commands(
            sink,
            vec![CoreToAgent::StreamFeedback {
                stream_id: stream.stream_id,
                held,
                request,
                rtt_us: rtt.map(|d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX)),
            }],
        );
    }

    fn leave(&self, stream: &Arc<IpcStream>, member_id: u64) {
        let (sink, commands) = {
            let mut state = self.lock_state();
            let mut inner = stream.lock_inner();
            inner.members.remove(&member_id);
            let empty = inner.members.values().all(|m| m.observer);
            let sink = state.attached.as_ref().map(|a| a.sink.clone());
            if empty {
                inner.end.get_or_insert(End::Stopped);
                drop(inner);
                state.streams.remove(&stream.stream_id);
                (
                    sink,
                    vec![CoreToAgent::StreamClose {
                        stream_id: stream.stream_id,
                    }],
                )
            } else {
                let agg = IpcStream::aggregate_from(&inner);
                let cmds = if inner.last_sent_vote != Some(agg) {
                    inner.last_sent_vote = Some(agg);
                    vec![CoreToAgent::StreamVote {
                        stream_id: stream.stream_id,
                        vote: agg,
                    }]
                } else {
                    Vec::new()
                };
                (sink, cmds)
            }
        };
        Self::send_commands(sink, commands);
    }
}

impl VideoPublisher for Arc<IpcVideoPublisher> {
    fn join(
        &self,
        key: Key,
        size: (u32, u32),
        limit: usize,
        joining: Joining,
    ) -> Box<dyn VideoSubscription> {
        IpcVideoPublisher::join_with(self, key, size, limit, false, joining)
    }

    fn join_forwarded(
        &self,
        key: Key,
        size: (u32, u32),
        joining: Joining,
    ) -> Box<dyn VideoSubscription> {
        IpcVideoPublisher::join_with(self, key, size, 0, true, joining)
    }

    fn is_transitioning(&self) -> bool {
        IpcVideoPublisher::is_transitioning(self)
    }
}

struct IpcVideoSubscription {
    publisher: Arc<IpcVideoPublisher>,
    stream: Arc<IpcStream>,
    member_id: u64,
    wanted: Key,
    output_seen: u64,
    bytes_seen: (Instant, u64),
}

impl VideoSubscription for IpcVideoSubscription {
    fn wanted(&self) -> &Key {
        &self.wanted
    }

    fn group_key(&self) -> Key {
        self.stream.key()
    }

    fn retune(&mut self, key: &Key) -> bool {
        if self.publisher.retune_member(&self.stream, self.member_id, key) {
            self.wanted = key.clone();
            true
        } else {
            false
        }
    }

    fn set_forwarded(&self, forwarded: Option<(u64, usize)>) -> bool {
        let mut inner = self.stream.lock_inner();
        let Some(member) = inner.members.get_mut(&self.member_id) else {
            return false;
        };
        let newly = forwarded.is_some() && member.forwarded != forwarded;
        member.forwarded = forwarded;
        newly
    }

    fn ended(&self) -> Option<End> {
        self.stream.lock_inner().end.clone()
    }

    fn vote(&self, vote: Option<Vote>) {
        self.publisher.update_vote(&self.stream, self.member_id, vote);
    }

    fn request_keyframe(&self) {
        self.publisher
            .request_keyframe_for(&self.stream, self.member_id);
    }

    fn report(
        &self,
        held: Option<recovery::Held>,
        request: Option<recovery::Request>,
        rtt: Option<Duration>,
    ) {
        self.publisher
            .report_feedback(&self.stream, held, request, rtt);
    }

    fn aggregate(&self) -> Option<Vote> {
        self.stream.aggregate()
    }

    fn has_others(&self) -> bool {
        self.stream.lock_inner().members.len() > 1
    }

    fn last_frame(&self) -> Option<Instant> {
        self.stream
            .lock_inner()
            .members
            .get(&self.member_id)
            .and_then(|m| m.last)
    }

    fn delivered_rate(&mut self) -> Option<u64> {
        let bytes = self
            .stream
            .lock_inner()
            .members
            .get(&self.member_id)
            .map_or(0, |m| m.bytes);
        let now = Instant::now();
        let (at, seen) = self.bytes_seen;
        let elapsed = now.saturating_duration_since(at);
        if elapsed < Duration::from_secs(1) {
            return None;
        }
        self.bytes_seen = (now, bytes);
        Some(((bytes.saturating_sub(seen)) as f64 * 8.0 / elapsed.as_secs_f64()) as u64)
    }

    fn output_changed(&mut self) -> Option<Output> {
        let inner = self.stream.lock_inner();
        let (revision, output) = inner.output.as_ref()?;
        if *revision == self.output_seen {
            return None;
        }
        self.output_seen = *revision;
        Some(output.clone())
    }

    fn cursor(&self) -> Option<CursorSnapshot> {
        self.stream.lock_inner().cursor.clone()
    }
}

impl Drop for IpcVideoSubscription {
    fn drop(&mut self) {
        self.publisher.leave(&self.stream, self.member_id);
    }
}

fn resolve_screen(old: &Screen, candidates: &[Screen]) -> Option<Screen> {
    if let Some(id) = old.identity.as_deref()
        && let Some(found) = candidates
            .iter()
            .find(|s| s.identity.as_deref() == Some(id))
    {
        return Some(found.clone());
    }
    if let Some(found) = candidates.iter().find(|s| s.device_name == old.device_name) {
        return Some(found.clone());
    }
    candidates
        .iter()
        .find(|s| s.primary)
        .or_else(|| candidates.first())
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::host::session0::ring_buffer::{
        OwnedRingMemory, ReadOutcome, RingFrameRef, WriteOutcome,
    };
    use crate::media::encoding::{Backend, Format, LtrOutput};
    use crate::media::geometry::Tier;
    use crate::media::publish::{encode_group, parameters::Target, pipeline};
    use crate::media::video_color::VideoColorSpace;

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

    fn test_screen(name: &str, width: u32, height: u32) -> Screen {
        Screen {
            id: 0,
            device_name: name.into(),
            display_name: "Primary".into(),
            width,
            height,
            left: 0,
            top: 0,
            primary: true,
            fps: 60,
            dpi_scale: Some(100),
            hdr: false,
            adapter: 10,
            render_adapter: Some(10),
            identity: Some("monitor-a".into()),
        }
    }

    fn test_key(source: &str, fps: u32) -> Key {
        Key {
            source: source.into(),
            adapter: 10,
            backend: Backend::Nvidia,
            format: Format::AVC,
            hdr: false,
            maximum: (1920, 1080),
            fps,
            cursor: true,
            cinema: false,
            target: Target::Tier(Tier::P1080),
            isolated: 0,
            low: false,
        }
    }

    fn sdr_color() -> VideoColorSpace {
        VideoColorSpace {
            primaries: 1,
            transfer: 1,
            matrix: 1,
            range: 1,
            hdr_metadata: None,
        }
    }

    fn make_joining(tx: mpsc::Sender<Encoded>, screen: Screen) -> Joining {
        Joining {
            frames: tx,
            clock: Instant::now(),
            av1_visible_size: true,
            start: pipeline::Start {
                source: Source::Screen(screen),
                gpu_compatibility: false,
            },
        }
    }

    #[test]
    fn multi_subscriber_ring_fanout_retune_and_vote_aggregation() {
        let publisher = Arc::new(IpcVideoPublisher::new());
        let sink = Arc::new(RecordingSink::default());
        let screen = test_screen(r"\\.\DISPLAY1", 1920, 1080);
        publisher.attach_agent(1, 1, sink.clone(), vec![screen.clone()], vec![]);

        let (tx_a, mut rx_a) = mpsc::channel(8);
        let (tx_b, mut rx_b) = mpsc::channel(8);
        let key = test_key(r"\\.\DISPLAY1", 60);

        let mut sub_a = VideoPublisher::join(
            &publisher,
            key.clone(),
            (1920, 1080),
            encode_group::MAX_ENCODERS,
            make_joining(tx_a, screen.clone()),
        );
        let cmds = sink.take();
        assert_eq!(cmds.len(), 1);
        let stream_id = match &cmds[0] {
            CoreToAgent::StreamOpen { stream_id, .. } => *stream_id,
            other => panic!("expected StreamOpen, got {other:?}"),
        };

        // Single subscriber retunes in place.
        assert!(sub_a.retune(&test_key(r"\\.\DISPLAY1", 30)));
        assert_eq!(sub_a.wanted().fps, 30);
        assert_eq!(
            sink.take(),
            vec![CoreToAgent::StreamRetune {
                stream_id,
                key: test_key(r"\\.\DISPLAY1", 30),
            }]
        );

        // Second subscriber joins exact retuned key -> shares stream_id and requests keyframe.
        let sub_b = VideoPublisher::join(
            &publisher,
            test_key(r"\\.\DISPLAY1", 30),
            (1920, 1080),
            encode_group::MAX_ENCODERS,
            make_joining(tx_b, screen),
        );
        assert!(sub_a.has_others());
        assert!(sub_b.has_others());
        assert_eq!(publisher.stream_count(), 1);
        assert_eq!(sink.take(), vec![CoreToAgent::StreamKeyframe { stream_id }]);
        // Shared subscriber cannot retune in place.
        assert!(!sub_a.retune(&test_key(r"\\.\DISPLAY1", 60)));

        // Vote aggregation picks minimum peak & fps across active subscribers,
        // and immediately requests a keyframe as each awaiting subscriber becomes active.
        sub_a.vote(Some(Vote {
            peak: 8_000_000,
            ratio: 0.1,
            fps: 60,
        }));
        sub_b.vote(Some(Vote {
            peak: 3_500_000,
            ratio: 0.3,
            fps: 30,
        }));
        let vote_cmds = sink.take();
        assert!(vote_cmds.contains(&CoreToAgent::StreamVote {
            stream_id,
            vote: Some(Vote {
                peak: 3_500_000,
                ratio: 0.3,
                fps: 30,
            }),
        }));
        assert_eq!(
            vote_cmds
                .iter()
                .filter(|c| **c == CoreToAgent::StreamKeyframe { stream_id })
                .count(),
            2,
            "each newly active awaiting subscriber should trigger an immediate IDR request"
        );

        // Send a delta before IDR (must be dropped while awaiting) then IDR + delta over real SHM ring.
        let mem = OwnedRingMemory::new(256 * 1024, 1).unwrap();
        let (mut writer, mut reader) = mem.split().unwrap();

        let write_and_pump =
            |writer: &mut crate::features::host::session0::ring_buffer::OwnedRingWriter,
             reader: &mut crate::features::host::session0::ring_buffer::OwnedRingReader,
             frame_id: u64,
             ts_100ns: i64,
             keyframe: bool,
             payload: &[u8]|
             -> usize {
                let outcome = writer
                    .write(&RingFrameRef {
                        stream_id,
                        frame_id,
                        timestamp_100ns: ts_100ns,
                        keyframe,
                        is_new: true,
                        timing: None,
                        format: Format::AVC,
                        color: sdr_color(),
                        meta: None,
                        ltr: LtrOutput::default(),
                        payload,
                    })
                    .unwrap();
                assert_eq!(outcome, WriteOutcome::Written);
                match reader.try_read().unwrap() {
                    ReadOutcome::Frame(frame) => publisher.on_ring_frame(1, frame, 0, 0),
                    other => panic!("expected frame, got {other:?}"),
                }
            };

        // Pre-IDR delta ignored for awaiting members.
        assert_eq!(write_and_pump(&mut writer, &mut reader, 1, 0, false, b"delta0"), 0);
        assert!(rx_a.try_recv().is_err());
        assert!(rx_b.try_recv().is_err());

        // IDR delivered to both subscribers.
        assert_eq!(write_and_pump(&mut writer, &mut reader, 2, 166_667, true, b"idr1"), 2);
        let a1 = rx_a.try_recv().unwrap();
        let b1 = rx_b.try_recv().unwrap();
        assert!(a1.keyframe && a1.data == b"idr1");
        assert!(b1.keyframe && b1.data == b"idr1");

        // Subsequent delta delivered to both with advancing timestamps.
        assert_eq!(write_and_pump(&mut writer, &mut reader, 3, 333_334, false, b"delta2"), 2);
        let a2 = rx_a.try_recv().unwrap();
        let b2 = rx_b.try_recv().unwrap();
        assert!(!a2.keyframe && a2.data == b"delta2");
        assert!(a2.timestamp_100ns > a1.timestamp_100ns);
        assert!(b2.timestamp_100ns > b1.timestamp_100ns);

        // Dropping one subscriber keeps the stream open; dropping the last closes it.
        drop(sub_b);
        assert_eq!(publisher.stream_count(), 1);
        let _ = sink.take();
        drop(sub_a);
        assert_eq!(publisher.stream_count(), 0);
        assert_eq!(sink.take(), vec![CoreToAgent::StreamClose { stream_id }]);
    }

    #[test]
    fn hot_agent_swap_preserves_subscriptions_replays_streams_and_rejects_stale_generation() {
        let publisher = Arc::new(IpcVideoPublisher::new());
        let sink1 = Arc::new(RecordingSink::default());
        let screen1 = test_screen(r"\\.\DISPLAY1", 1920, 1080);
        publisher.attach_agent(1, 1, sink1.clone(), vec![screen1.clone()], vec![]);

        let (tx, mut rx) = mpsc::channel(16);
        let sub = VideoPublisher::join(
            &publisher,
            test_key(r"\\.\DISPLAY1", 60),
            (1920, 1080),
            encode_group::MAX_ENCODERS,
            make_joining(tx, screen1),
        );
        let stream_id = match &sink1.take()[0] {
            CoreToAgent::StreamOpen { stream_id, .. } => *stream_id,
            other => panic!("expected StreamOpen, got {other:?}"),
        };
        sub.vote(Some(Vote {
            peak: 6_000_000,
            ratio: 0.0,
            fps: 60,
        }));
        let _ = sink1.take();

        // Deliver initial IDR on generation 1.
        let delivered = publisher.on_ring_frame(
            1,
            RingFrame {
                stream_id,
                frame_id: 1,
                timestamp_100ns: 1_000_000,
                keyframe: true,
                is_new: true,
                timing: None,
                format: Format::AVC,
                color: sdr_color(),
                meta: None,
                ltr: LtrOutput::default(),
                payload: b"gen1-idr".to_vec(),
            },
            0,
            0,
        );
        assert_eq!(delivered, 1);
        let f1 = rx.try_recv().unwrap();

        // Simulate session-agent crash / Session 1 -> Session 2 switch.
        publisher.detach_agent(1);
        assert!(sub.ended().is_none(), "detach must NOT end live subscriptions");

        // Late events/frames from dying gen 1 must be ignored.
        publisher.on_agent_event(
            1,
            AgentToCore::StreamEnded {
                stream_id,
                reason: End::Failed("old agent died".into()),
            },
        );
        assert!(sub.ended().is_none());

        // Replacement session-agent (gen 2, Session 2) attaches with a new device name matching identity.
        let sink2 = Arc::new(RecordingSink::default());
        let screen2 = test_screen(r"\\.\DISPLAY2", 2560, 1440);
        publisher.attach_agent(2, 2, sink2.clone(), vec![screen2], vec![]);
        let replayed = sink2.take();
        assert_eq!(replayed.len(), 3);
        match &replayed[0] {
            CoreToAgent::StreamOpen {
                stream_id: id, key, ..
            } => {
                assert_eq!(*id, stream_id);
                assert_eq!(key.source, r"\\.\DISPLAY2");
            }
            other => panic!("expected StreamOpen replay, got {other:?}"),
        }
        assert!(matches!(
            replayed[1],
            CoreToAgent::StreamVote {
                stream_id: id,
                vote: Some(_)
            } if id == stream_id
        ));
        assert_eq!(replayed[2], CoreToAgent::StreamKeyframe { stream_id });

        // Late detach for gen 1 must NOT detach gen 2.
        publisher.detach_agent(1);
        assert_eq!(publisher.attached_info(), Some((2, 2)));

        // Gen 2 delta before IDR is gated; gen 2 IDR with reset timestamp_100ns=0 stays monotonic!
        assert_eq!(
            publisher.on_ring_frame(
                2,
                RingFrame {
                    stream_id,
                    frame_id: 1,
                    timestamp_100ns: 0,
                    keyframe: false,
                    is_new: true,
                    timing: None,
                    format: Format::AVC,
                    color: sdr_color(),
                    meta: None,
                    ltr: LtrOutput::default(),
                    payload: b"gen2-delta-early".to_vec(),
                },
                0,
                0,
            ),
            0
        );
        assert_eq!(
            publisher.on_ring_frame(
                2,
                RingFrame {
                    stream_id,
                    frame_id: 2,
                    timestamp_100ns: 0,
                    keyframe: true,
                    is_new: true,
                    timing: None,
                    format: Format::AVC,
                    color: sdr_color(),
                    meta: None,
                    ltr: LtrOutput::default(),
                    payload: b"gen2-idr".to_vec(),
                },
                0,
                0,
            ),
            1
        );
        let f2 = rx.try_recv().unwrap();
        assert!(f2.keyframe && f2.data == b"gen2-idr");
        assert!(
            f2.timestamp_100ns > f1.timestamp_100ns,
            "RTP timestamp must remain strictly monotonic across hot agent swap ({} > {})",
            f2.timestamp_100ns,
            f1.timestamp_100ns
        );
    }

    #[test]
    fn virtual_hdr_and_annotation_rpcs_correlate_and_fail_fast_on_detach() {
        let publisher = Arc::new(IpcVideoPublisher::new());
        let sink = Arc::new(RecordingSink::default());
        publisher.attach_agent(1, 1, sink.clone(), vec![], vec![]);

        let pub_clone = publisher.clone();
        let sink_clone = sink.clone();
        let responder = std::thread::spawn(move || {
            loop {
                for cmd in sink_clone.take() {
                    if let CoreToAgent::SetVirtualHdr { request_id, .. } = cmd {
                        pub_clone.on_agent_event(
                            1,
                            AgentToCore::VirtualHdrResult {
                                request_id,
                                changed: true,
                                error: None,
                            },
                        );
                        return;
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        assert!(
            publisher
                .set_virtual_hdr("virtual-0", true, Duration::from_secs(2))
                .unwrap()
        );
        responder.join().unwrap();

        // Detaching mid-RPC must wake the waiter immediately rather than waiting for timeout.
        let pub_clone = publisher.clone();
        let sink_clone = sink.clone();
        let detacher = std::thread::spawn(move || {
            loop {
                if sink_clone
                    .take()
                    .iter()
                    .any(|c| matches!(c, CoreToAgent::AnnotationCommand { .. }))
                {
                    pub_clone.detach_agent(1);
                    return;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        let started = Instant::now();
        let err = publisher
            .exchange_annotation(
                AnnotationContext::default(),
                vec![vec![0x08, 0x01]],
                Duration::from_secs(5),
            )
            .unwrap_err();
        assert!(err.to_string().contains("detached"));
        assert!(started.elapsed() < Duration::from_secs(2));
        detacher.join().unwrap();
    }

    #[test]
    fn ring_backpressure_stress_recovers_with_idr_without_stalling() {
        let publisher = Arc::new(IpcVideoPublisher::new());
        let sink = Arc::new(RecordingSink::default());
        let screen = test_screen(r"\\.\DISPLAY1", 1920, 1080);
        publisher.attach_agent(1, 1, sink.clone(), vec![screen.clone()], vec![]);

        let (tx, mut rx) = mpsc::channel(128);
        let sub = VideoPublisher::join(
            &publisher,
            test_key(r"\\.\DISPLAY1", 60),
            (1920, 1080),
            encode_group::MAX_ENCODERS,
            make_joining(tx, screen),
        );
        let stream_id = match &sink.take()[0] {
            CoreToAgent::StreamOpen { stream_id, .. } => *stream_id,
            other => panic!("expected StreamOpen, got {other:?}"),
        };
        sub.vote(Some(Vote {
            peak: 10_000_000,
            ratio: 0.0,
            fps: 60,
        }));

        // Small 64 KiB ring: burst 16 KiB delta frames until backpressure triggers.
        let mem = OwnedRingMemory::new(64 * 1024, 1).unwrap();
        let (mut writer, mut reader) = mem.split().unwrap();
        let chunk = vec![0xABu8; 16 * 1024];
        let mut dropped = 0u32;
        for i in 0..8u64 {
            let outcome = writer
                .write(&RingFrameRef {
                    stream_id,
                    frame_id: i + 1,
                    timestamp_100ns: (i as i64) * 166_667,
                    keyframe: i == 0,
                    is_new: true,
                    timing: None,
                    format: Format::AVC,
                    color: sdr_color(),
                    meta: None,
                    ltr: LtrOutput::default(),
                    payload: &chunk,
                })
                .unwrap();
            if outcome == WriteOutcome::DroppedBackpressure {
                dropped += 1;
            }
        }
        assert!(dropped > 0, "expected backpressure drops on unread ring");
        assert!(
            writer.take_keyframe_requested(),
            "backpressure must latch keyframe request for encoder recovery"
        );

        // Drain unread frames into publisher, then send fresh IDR to recover cleanly.
        let mut drained = 0usize;
        while let ReadOutcome::Frame(frame) = reader.try_read().unwrap() {
            drained += publisher.on_ring_frame(1, frame, 0, 0);
        }
        assert!(drained >= 1);
        assert_eq!(
            writer
                .write(&RingFrameRef {
                    stream_id,
                    frame_id: 100,
                    timestamp_100ns: 2_000_000,
                    keyframe: true,
                    is_new: true,
                    timing: None,
                    format: Format::AVC,
                    color: sdr_color(),
                    meta: None,
                    ltr: LtrOutput::default(),
                    payload: b"recovery-idr".as_slice(),
                })
                .unwrap(),
            WriteOutcome::Written
        );
        let ReadOutcome::Frame(idr) = reader.try_read().unwrap() else {
            panic!("expected recovery IDR");
        };
        assert_eq!(publisher.on_ring_frame(1, idr, 0, 0), 1);
        let mut last = None;
        while let Ok(frame) = rx.try_recv() {
            last = Some(frame);
        }
        assert_eq!(last.unwrap().data, b"recovery-idr");
    }

    #[test]
    fn transition_flag_freezes_and_resumes_cleanly_across_agent_swap() {
        let publisher = Arc::new(IpcVideoPublisher::new());
        // Before any agent attaches, publisher reports transitioning (freezes GoogCC).
        assert!(VideoPublisher::is_transitioning(&publisher));

        let sink1 = Arc::new(RecordingSink::default());
        publisher.attach_agent(1, 1, sink1.clone(), vec![test_screen("display-0", 1920, 1080)], vec![]);
        assert!(!VideoPublisher::is_transitioning(&publisher));

        // Explicit begin_transition freezes immediately even before old agent detaches.
        publisher.begin_transition();
        assert!(VideoPublisher::is_transitioning(&publisher));

        publisher.detach_agent(1);
        assert!(VideoPublisher::is_transitioning(&publisher));

        // Attaching replacement agent automatically clears transitioning.
        let sink2 = Arc::new(RecordingSink::default());
        publisher.attach_agent(2, 2, sink2.clone(), vec![test_screen("display-0", 1920, 1080)], vec![]);
        assert!(!VideoPublisher::is_transitioning(&publisher));

        // Explicit end_transition is idempotent.
        publisher.end_transition();
        assert!(!VideoPublisher::is_transitioning(&publisher));
    }
}
