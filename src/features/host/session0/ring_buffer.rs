//! Lock-free single-producer / single-consumer (SPSC) shared-memory ring buffer
//! for compressed video frames (`session-agent` writer -> Session 0 `host-core` reader).
//!
//! Design guarantees:
//! - Zero-split framing: a wrap sentinel skips unused tail bytes so each frame
//!   header and payload is stored contiguously.
//! - Non-blocking backpressure: when unread bytes cross the high-watermark or the
//!   ring cannot fit a delta frame, the writer drops the delta frame immediately,
//!   increments `dropped_non_key`, and latches `KEYFRAME_REQUESTED` so the encoder
//!   never stalls on a slow consumer.
//! - Untrusted-peer hardening: every pointer offset, length, alignment, magic, and
//!   codec enum read from shared memory is validated before slicing or copying.

use crate::media::encoding::{Codec, Encoded, Format, FrameTiming, LtrOutput};
use crate::media::frame_meta::FrameMeta;
use crate::media::video_color::{HdrMetadata, VideoColorSpace};
use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub(crate) const MAGIC: [u8; 8] = *b"VVSHM001";
pub(crate) const VERSION: u32 = 1;
pub(crate) const HEADER_SIZE: usize = 64;
pub(crate) const RECORD_PREFIX_SIZE: usize = 8;
pub(crate) const FRAME_HEADER_SIZE: usize = 96;

/// Default shared-memory data region size: 16 MiB (absorbs 4K60 IDR bursts).
pub(crate) const DEFAULT_DATA_CAPACITY: usize = 16 * 1024 * 1024;
/// Minimum allowed ring data capacity (64 KiB).
pub(crate) const MIN_DATA_CAPACITY: usize = 64 * 1024;
/// Maximum allowed ring data capacity (256 MiB).
pub(crate) const MAX_DATA_CAPACITY: usize = 256 * 1024 * 1024;
/// Maximum encoded payload length for a single frame (8 MiB).
pub(crate) const MAX_FRAME_PAYLOAD: usize = 8 * 1024 * 1024;

const RECORD_FRAME: u32 = 0x5646_524D; // "VFRM"
const RECORD_WRAP: u32 = 0x5657_5250; // "VWRP"

const STATE_WRITER_CLOSED: u32 = 1 << 0;
const STATE_READER_CLOSED: u32 = 1 << 1;
const STATE_KEYFRAME_REQUESTED: u32 = 1 << 2;

const FRAME_FLAG_KEYFRAME: u32 = 1 << 0;
const FRAME_FLAG_IS_NEW: u32 = 1 << 1;
const FRAME_FLAG_HAS_TIMING: u32 = 1 << 2;
const FRAME_FLAG_HAS_META: u32 = 1 << 3;
const FRAME_FLAG_HAS_HDR: u32 = 1 << 4;
const FRAME_FLAG_HAS_LTR_MARKED: u32 = 1 << 5;
const FRAME_FLAG_HAS_LTR_USED: u32 = 1 << 6;

/// High-watermark ratio for non-keyframe backpressure (75% of capacity).
const BACKPRESSURE_NUM: usize = 3;
const BACKPRESSURE_DEN: usize = 4;

#[repr(C, align(64))]
struct RingHeader {
    magic: [u8; 8],
    version: u32,
    capacity: u32,
    generation: AtomicU64,
    write_pos: AtomicU64,
    read_pos: AtomicU64,
    state_flags: AtomicU32,
    dropped_non_key: AtomicU32,
    dropped_key: AtomicU32,
    reserved: [u32; 3],
}

const _: () = assert!(std::mem::size_of::<RingHeader>() == HEADER_SIZE);
const _: () = assert!(std::mem::align_of::<RingHeader>() == 64);

#[inline]
const fn align8(value: usize) -> Option<usize> {
    match value.checked_add(7) {
        Some(v) => Some(v & !7),
        None => None,
    }
}

/// Exact total shared-memory allocation size required for `data_capacity`.
pub(crate) fn required_total_bytes(data_capacity: usize) -> Result<usize, RingError> {
    if !(MIN_DATA_CAPACITY..=MAX_DATA_CAPACITY).contains(&data_capacity) || data_capacity % 8 != 0 {
        return Err(RingError::InvalidCapacity(data_capacity));
    }
    HEADER_SIZE
        .checked_add(data_capacity)
        .ok_or(RingError::InvalidCapacity(data_capacity))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum RingError {
    #[error("invalid ring buffer capacity: {0}")]
    InvalidCapacity(usize),
    #[error("shared-memory pointer is not 64-byte aligned")]
    MisalignedBuffer,
    #[error("shared-memory region too small: {0} bytes")]
    BufferTooSmall(usize),
    #[error("invalid ring buffer magic")]
    InvalidMagic,
    #[error("unsupported ring buffer version: {0}")]
    UnsupportedVersion(u32),
    #[error("ring buffer metadata corrupted")]
    Corrupt,
    #[error("frame payload too large: {0} bytes")]
    FrameTooLarge(usize),
    #[error("ring reader closed")]
    ReaderClosed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteOutcome {
    Written,
    /// Dropped without blocking due to consumer lag; `KEYFRAME_REQUESTED` is latched.
    DroppedBackpressure,
}

#[derive(Debug, PartialEq)]
pub(crate) enum ReadOutcome {
    Frame(RingFrame),
    Empty,
    /// Writer closed and all previously written frames have been drained.
    Closed,
}

/// QPC/monotonic timing ticks carried across process boundaries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct WireTiming {
    pub captured_qpc: i64,
    pub encode_started_qpc: i64,
    pub encode_finished_qpc: i64,
}

/// Complete compressed video frame transferred across the shared-memory ring.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RingFrame {
    pub stream_id: u64,
    pub frame_id: u64,
    pub timestamp_100ns: i64,
    pub keyframe: bool,
    pub is_new: bool,
    pub timing: Option<WireTiming>,
    pub format: Format,
    pub color: VideoColorSpace,
    pub meta: Option<FrameMeta>,
    pub ltr: LtrOutput,
    pub payload: Vec<u8>,
}

/// Borrowed view used by writers to avoid an extra allocation before copying into shared memory.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RingFrameRef<'a> {
    pub stream_id: u64,
    pub frame_id: u64,
    pub timestamp_100ns: i64,
    pub keyframe: bool,
    pub is_new: bool,
    pub timing: Option<WireTiming>,
    pub format: Format,
    pub color: VideoColorSpace,
    pub meta: Option<FrameMeta>,
    pub ltr: LtrOutput,
    pub payload: &'a [u8],
}

impl<'a> RingFrameRef<'a> {
    pub(crate) fn from_encoded(
        stream_id: u64,
        frame_id: u64,
        frame: &'a Encoded,
        timing: Option<WireTiming>,
    ) -> Self {
        Self {
            stream_id,
            frame_id,
            timestamp_100ns: frame.timestamp_100ns,
            keyframe: frame.keyframe,
            is_new: frame.is_new,
            timing,
            format: frame.format,
            color: frame.color,
            meta: frame.meta,
            ltr: frame.ltr,
            payload: &frame.data,
        }
    }
}

impl RingFrame {
    pub(crate) fn as_ref(&self) -> RingFrameRef<'_> {
        RingFrameRef {
            stream_id: self.stream_id,
            frame_id: self.frame_id,
            timestamp_100ns: self.timestamp_100ns,
            keyframe: self.keyframe,
            is_new: self.is_new,
            timing: self.timing,
            format: self.format,
            color: self.color,
            meta: self.meta,
            ltr: self.ltr,
            payload: &self.payload,
        }
    }

    /// Convert back to the host pipeline's [`Encoded`] frame.
    /// `now_qpc` and `qpc_freq` translate cross-process QPC ticks into local `Instant`s.
    pub(crate) fn into_encoded(self, now_qpc: i64, qpc_freq: i64) -> Encoded {
        let now = Instant::now();
        let timing = self.timing.and_then(|t| {
            if qpc_freq <= 0 {
                return None;
            }
            let to_instant = |qpc: i64| -> Instant {
                let delta_ticks = now_qpc.saturating_sub(qpc).max(0) as u128;
                let nanos = delta_ticks
                    .saturating_mul(1_000_000_000)
                    .checked_div(qpc_freq as u128)
                    .unwrap_or(0)
                    .min(u128::from(u64::MAX)) as u64;
                now.checked_sub(Duration::from_nanos(nanos)).unwrap_or(now)
            };
            let captured = to_instant(t.captured_qpc);
            let encode_started = to_instant(t.encode_started_qpc).max(captured);
            let encode_finished = to_instant(t.encode_finished_qpc).max(encode_started);
            Some(FrameTiming {
                captured,
                encode_started,
                encode_finished,
            })
        });
        Encoded {
            data: self.payload,
            keyframe: self.keyframe,
            timestamp_100ns: self.timestamp_100ns,
            is_new: self.is_new,
            timing,
            format: self.format,
            color: self.color,
            meta: self.meta,
            ltr: self.ltr,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RingStats {
    pub generation: u64,
    pub capacity: usize,
    pub unread_bytes: usize,
    pub dropped_non_key: u32,
    pub dropped_key: u32,
    pub keyframe_requested: bool,
    pub writer_closed: bool,
    pub reader_closed: bool,
}

fn codec_to_u8(codec: Codec) -> u8 {
    match codec {
        Codec::H264 => 0,
        Codec::H265 => 1,
        Codec::Av1 => 2,
    }
}

fn codec_from_u8(raw: u8) -> Result<Codec, RingError> {
    match raw {
        0 => Ok(Codec::H264),
        1 => Ok(Codec::H265),
        2 => Ok(Codec::Av1),
        _ => Err(RingError::Corrupt),
    }
}

fn encode_frame_header(frame: &RingFrameRef<'_>) -> [u8; FRAME_HEADER_SIZE] {
    let mut out = [0u8; FRAME_HEADER_SIZE];
    let mut flags = 0u32;
    if frame.keyframe {
        flags |= FRAME_FLAG_KEYFRAME;
    }
    if frame.is_new {
        flags |= FRAME_FLAG_IS_NEW;
    }
    let timing = match frame.timing {
        Some(t) => {
            flags |= FRAME_FLAG_HAS_TIMING;
            t
        }
        None => WireTiming::default(),
    };
    let meta = match frame.meta {
        Some(m) => {
            flags |= FRAME_FLAG_HAS_META;
            m
        }
        None => FrameMeta::default(),
    };
    let hdr = match frame.color.hdr_metadata {
        Some(h) => {
            flags |= FRAME_FLAG_HAS_HDR;
            h
        }
        None => HdrMetadata {
            max_luminance: 0,
            min_luminance: 0,
            chromaticity: [0; 8],
            max_content_light_level: 0,
            max_frame_average_light_level: 0,
        },
    };
    let ltr_marked = match frame.ltr.marked {
        Some(slot) => {
            flags |= FRAME_FLAG_HAS_LTR_MARKED;
            slot
        }
        None => 0,
    };
    let ltr_used = match frame.ltr.used {
        Some(slot) => {
            flags |= FRAME_FLAG_HAS_LTR_USED;
            slot
        }
        None => 0,
    };

    out[0..8].copy_from_slice(&frame.stream_id.to_le_bytes());
    out[8..16].copy_from_slice(&frame.frame_id.to_le_bytes());
    out[16..24].copy_from_slice(&frame.timestamp_100ns.to_le_bytes());
    out[24..32].copy_from_slice(&timing.captured_qpc.to_le_bytes());
    out[32..40].copy_from_slice(&timing.encode_started_qpc.to_le_bytes());
    out[40..48].copy_from_slice(&timing.encode_finished_qpc.to_le_bytes());
    out[48..52].copy_from_slice(&(frame.payload.len() as u32).to_le_bytes());
    out[52..56].copy_from_slice(&flags.to_le_bytes());

    out[56] = codec_to_u8(frame.format.codec);
    out[57] = frame.format.chroma;
    out[58] = frame.format.depth;
    out[59] = frame.color.primaries;
    out[60] = frame.color.transfer;
    out[61] = frame.color.matrix;
    out[62] = frame.color.range;
    out[63] = meta.flags;
    out[64] = meta.epoch;
    out[65] = ltr_marked;
    out[66] = ltr_used;
    out[67] = 0;

    out[68..70].copy_from_slice(&meta.frame_id.to_le_bytes());
    out[70..72].copy_from_slice(&meta.ref_id.to_le_bytes());
    out[72..74].copy_from_slice(&hdr.max_luminance.to_le_bytes());
    out[74..76].copy_from_slice(&hdr.min_luminance.to_le_bytes());
    for (idx, word) in hdr.chromaticity.iter().enumerate() {
        let pos = 76 + idx * 2;
        out[pos..pos + 2].copy_from_slice(&word.to_le_bytes());
    }
    out[92..94].copy_from_slice(&hdr.max_content_light_level.to_le_bytes());
    out[94..96].copy_from_slice(&hdr.max_frame_average_light_level.to_le_bytes());
    out
}

fn decode_frame_header(raw: &[u8; FRAME_HEADER_SIZE]) -> Result<(RingFrame, usize), RingError> {
    let stream_id = u64::from_le_bytes(raw[0..8].try_into().unwrap());
    let frame_id = u64::from_le_bytes(raw[8..16].try_into().unwrap());
    let timestamp_100ns = i64::from_le_bytes(raw[16..24].try_into().unwrap());
    let captured_qpc = i64::from_le_bytes(raw[24..32].try_into().unwrap());
    let encode_started_qpc = i64::from_le_bytes(raw[32..40].try_into().unwrap());
    let encode_finished_qpc = i64::from_le_bytes(raw[40..48].try_into().unwrap());
    let payload_len = u32::from_le_bytes(raw[48..52].try_into().unwrap()) as usize;
    let flags = u32::from_le_bytes(raw[52..56].try_into().unwrap());

    if payload_len > MAX_FRAME_PAYLOAD {
        return Err(RingError::Corrupt);
    }
    let format = Format {
        codec: codec_from_u8(raw[56])?,
        chroma: raw[57],
        depth: raw[58],
    };
    if !format.valid() {
        return Err(RingError::Corrupt);
    }

    let timing = (flags & FRAME_FLAG_HAS_TIMING != 0).then_some(WireTiming {
        captured_qpc,
        encode_started_qpc,
        encode_finished_qpc,
    });
    let meta = (flags & FRAME_FLAG_HAS_META != 0).then_some(FrameMeta {
        flags: raw[63],
        epoch: raw[64],
        frame_id: u16::from_le_bytes(raw[68..70].try_into().unwrap()),
        ref_id: u16::from_le_bytes(raw[70..72].try_into().unwrap()),
    });
    let hdr_metadata = (flags & FRAME_FLAG_HAS_HDR != 0).then(|| HdrMetadata {
        max_luminance: u16::from_le_bytes(raw[72..74].try_into().unwrap()),
        min_luminance: u16::from_le_bytes(raw[74..76].try_into().unwrap()),
        chromaticity: std::array::from_fn(|idx| {
            let pos = 76 + idx * 2;
            u16::from_le_bytes(raw[pos..pos + 2].try_into().unwrap())
        }),
        max_content_light_level: u16::from_le_bytes(raw[92..94].try_into().unwrap()),
        max_frame_average_light_level: u16::from_le_bytes(raw[94..96].try_into().unwrap()),
    });
    let color = VideoColorSpace {
        primaries: raw[59],
        transfer: raw[60],
        matrix: raw[61],
        range: raw[62],
        hdr_metadata,
    };
    let ltr = LtrOutput {
        marked: (flags & FRAME_FLAG_HAS_LTR_MARKED != 0).then_some(raw[65]),
        used: (flags & FRAME_FLAG_HAS_LTR_USED != 0).then_some(raw[66]),
    };

    Ok((
        RingFrame {
            stream_id,
            frame_id,
            timestamp_100ns,
            keyframe: flags & FRAME_FLAG_KEYFRAME != 0,
            is_new: flags & FRAME_FLAG_IS_NEW != 0,
            timing,
            format,
            color,
            meta,
            ltr,
            payload: Vec::new(),
        },
        payload_len,
    ))
}

/// Initialize a freshly mapped shared-memory buffer as an empty ring buffer.
///
/// # Safety
/// `base` must point to a valid, writable, 64-byte-aligned region of at least
/// `total_bytes`, exclusively owned during initialization.
pub(crate) unsafe fn init_memory(
    base: NonNull<u8>,
    total_bytes: usize,
    generation: u64,
) -> Result<usize, RingError> {
    if !(base.as_ptr() as usize).is_multiple_of(std::mem::align_of::<RingHeader>()) {
        return Err(RingError::MisalignedBuffer);
    }
    if total_bytes < HEADER_SIZE + MIN_DATA_CAPACITY {
        return Err(RingError::BufferTooSmall(total_bytes));
    }
    let data_capacity = (total_bytes - HEADER_SIZE) & !7;
    if !(MIN_DATA_CAPACITY..=MAX_DATA_CAPACITY).contains(&data_capacity) {
        return Err(RingError::InvalidCapacity(data_capacity));
    }
    unsafe {
        std::ptr::write_bytes(base.as_ptr(), 0, HEADER_SIZE);
        let header = &mut *base.as_ptr().cast::<RingHeader>();
        header.magic = MAGIC;
        header.version = VERSION;
        header.capacity = data_capacity as u32;
        header.generation = AtomicU64::new(generation);
        header.write_pos = AtomicU64::new(0);
        header.read_pos = AtomicU64::new(0);
        header.state_flags = AtomicU32::new(0);
        header.dropped_non_key = AtomicU32::new(0);
        header.dropped_key = AtomicU32::new(0);
        header.reserved = [0; 3];
    }
    Ok(data_capacity)
}

fn validate_mapped(base: NonNull<u8>, total_bytes: usize) -> Result<usize, RingError> {
    if !(base.as_ptr() as usize).is_multiple_of(std::mem::align_of::<RingHeader>()) {
        return Err(RingError::MisalignedBuffer);
    }
    if total_bytes < HEADER_SIZE + MIN_DATA_CAPACITY {
        return Err(RingError::BufferTooSmall(total_bytes));
    }
    let header = unsafe { &*base.as_ptr().cast::<RingHeader>() };
    if header.magic != MAGIC {
        return Err(RingError::InvalidMagic);
    }
    if header.version != VERSION {
        return Err(RingError::UnsupportedVersion(header.version));
    }
    let capacity = header.capacity as usize;
    if !(MIN_DATA_CAPACITY..=MAX_DATA_CAPACITY).contains(&capacity)
        || capacity % 8 != 0
        || HEADER_SIZE.checked_add(capacity).is_none_or(|n| n > total_bytes)
    {
        return Err(RingError::Corrupt);
    }
    Ok(capacity)
}

/// Raw non-owning SPSC producer attached to a validated shared-memory region.
pub(crate) struct RawRingWriter {
    base: NonNull<u8>,
    capacity: usize,
}

unsafe impl Send for RawRingWriter {}

impl RawRingWriter {
    /// Attach as the single producer for an initialized shared-memory ring buffer.
    ///
    /// # Safety
    /// `base` must remain valid for the lifetime of the returned writer and no
    /// other producer may write to the same ring concurrently.
    pub(crate) unsafe fn attach(base: NonNull<u8>, total_bytes: usize) -> Result<Self, RingError> {
        let capacity = validate_mapped(base, total_bytes)?;
        Ok(Self { base, capacity })
    }

    #[inline]
    fn header(&self) -> &RingHeader {
        unsafe { &*self.base.as_ptr().cast::<RingHeader>() }
    }

    #[inline]
    fn data_ptr(&self) -> *mut u8 {
        unsafe { self.base.as_ptr().add(HEADER_SIZE) }
    }

    pub(crate) fn capacity(&self) -> usize {
        self.capacity
    }

    pub(crate) fn stats(&self) -> RingStats {
        let header = self.header();
        let write_pos = header.write_pos.load(Ordering::Acquire);
        let read_pos = header.read_pos.load(Ordering::Acquire);
        let flags = header.state_flags.load(Ordering::Acquire);
        RingStats {
            generation: header.generation.load(Ordering::Acquire),
            capacity: self.capacity,
            unread_bytes: write_pos.saturating_sub(read_pos).min(self.capacity as u64) as usize,
            dropped_non_key: header.dropped_non_key.load(Ordering::Relaxed),
            dropped_key: header.dropped_key.load(Ordering::Relaxed),
            keyframe_requested: flags & STATE_KEYFRAME_REQUESTED != 0,
            writer_closed: flags & STATE_WRITER_CLOSED != 0,
            reader_closed: flags & STATE_READER_CLOSED != 0,
        }
    }

    /// Atomically consume any pending backpressure keyframe request.
    pub(crate) fn take_keyframe_requested(&self) -> bool {
        let prev = self
            .header()
            .state_flags
            .fetch_and(!STATE_KEYFRAME_REQUESTED, Ordering::AcqRel);
        prev & STATE_KEYFRAME_REQUESTED != 0
    }

    /// Mark the writer as closed so the reader drains pending frames and then sees `Closed`.
    pub(crate) fn close(&self) {
        self.header()
            .state_flags
            .fetch_or(STATE_WRITER_CLOSED, Ordering::Release);
    }

    /// Push one compressed frame into the shared-memory ring without blocking.
    pub(crate) fn write(&mut self, frame: &RingFrameRef<'_>) -> Result<WriteOutcome, RingError> {
        if frame.payload.len() > MAX_FRAME_PAYLOAD {
            return Err(RingError::FrameTooLarge(frame.payload.len()));
        }
        let header = self.header();
        let flags = header.state_flags.load(Ordering::Acquire);
        if flags & STATE_READER_CLOSED != 0 {
            return Err(RingError::ReaderClosed);
        }

        let padded_payload = align8(frame.payload.len()).ok_or(RingError::FrameTooLarge(frame.payload.len()))?;
        let record_len = RECORD_PREFIX_SIZE
            .checked_add(FRAME_HEADER_SIZE)
            .and_then(|v| v.checked_add(padded_payload))
            .ok_or(RingError::FrameTooLarge(frame.payload.len()))?;
        // Keep one prefix margin so a single record never exceeds capacity.
        if record_len + RECORD_PREFIX_SIZE > self.capacity {
            return Err(RingError::FrameTooLarge(frame.payload.len()));
        }

        let write_pos = header.write_pos.load(Ordering::Relaxed);
        let read_pos = header.read_pos.load(Ordering::Acquire);
        if write_pos < read_pos || !write_pos.is_multiple_of(8) || !read_pos.is_multiple_of(8) {
            return Err(RingError::Corrupt);
        }
        let used = (write_pos - read_pos) as usize;
        if used > self.capacity {
            return Err(RingError::Corrupt);
        }
        let free = self.capacity - used;

        let offset = (write_pos % (self.capacity as u64)) as usize;
        let tail = self.capacity - offset;
        let needs_wrap = tail < record_len;
        let advance = if needs_wrap {
            tail + record_len
        } else {
            record_len
        };

        let high_watermark = (self.capacity / BACKPRESSURE_DEN) * BACKPRESSURE_NUM;
        if !frame.keyframe && (used >= high_watermark || free < advance) {
            header.dropped_non_key.fetch_add(1, Ordering::Relaxed);
            header
                .state_flags
                .fetch_or(STATE_KEYFRAME_REQUESTED, Ordering::Release);
            return Ok(WriteOutcome::DroppedBackpressure);
        }
        if free < advance {
            header.dropped_key.fetch_add(1, Ordering::Relaxed);
            header
                .state_flags
                .fetch_or(STATE_KEYFRAME_REQUESTED, Ordering::Release);
            return Ok(WriteOutcome::DroppedBackpressure);
        }

        let data = self.data_ptr();
        let frame_offset = if needs_wrap {
            let mut wrap_prefix = [0u8; RECORD_PREFIX_SIZE];
            wrap_prefix[0..4].copy_from_slice(&RECORD_WRAP.to_le_bytes());
            wrap_prefix[4..8].copy_from_slice(&(tail as u32).to_le_bytes());
            unsafe {
                std::ptr::copy_nonoverlapping(
                    wrap_prefix.as_ptr(),
                    data.add(offset),
                    RECORD_PREFIX_SIZE,
                );
            }
            0usize
        } else {
            offset
        };

        let mut frame_prefix = [0u8; RECORD_PREFIX_SIZE];
        frame_prefix[0..4].copy_from_slice(&RECORD_FRAME.to_le_bytes());
        frame_prefix[4..8].copy_from_slice(&(record_len as u32).to_le_bytes());
        let encoded_header = encode_frame_header(frame);
        let pad_len = padded_payload - frame.payload.len();

        unsafe {
            let dst = data.add(frame_offset);
            std::ptr::copy_nonoverlapping(frame_prefix.as_ptr(), dst, RECORD_PREFIX_SIZE);
            std::ptr::copy_nonoverlapping(
                encoded_header.as_ptr(),
                dst.add(RECORD_PREFIX_SIZE),
                FRAME_HEADER_SIZE,
            );
            if !frame.payload.is_empty() {
                std::ptr::copy_nonoverlapping(
                    frame.payload.as_ptr(),
                    dst.add(RECORD_PREFIX_SIZE + FRAME_HEADER_SIZE),
                    frame.payload.len(),
                );
            }
            if pad_len > 0 {
                std::ptr::write_bytes(
                    dst.add(RECORD_PREFIX_SIZE + FRAME_HEADER_SIZE + frame.payload.len()),
                    0,
                    pad_len,
                );
            }
        }

        let next_write = write_pos
            .checked_add(advance as u64)
            .ok_or(RingError::Corrupt)?;
        header.write_pos.store(next_write, Ordering::Release);
        Ok(WriteOutcome::Written)
    }
}

/// Raw non-owning SPSC consumer attached to a validated shared-memory region.
pub(crate) struct RawRingReader {
    base: NonNull<u8>,
    capacity: usize,
}

unsafe impl Send for RawRingReader {}

impl RawRingReader {
    /// Attach as the single consumer for an initialized shared-memory ring buffer.
    ///
    /// # Safety
    /// `base` must remain valid for the lifetime of the returned reader and no
    /// other consumer may read from the same ring concurrently.
    pub(crate) unsafe fn attach(base: NonNull<u8>, total_bytes: usize) -> Result<Self, RingError> {
        let capacity = validate_mapped(base, total_bytes)?;
        Ok(Self { base, capacity })
    }

    #[inline]
    fn header(&self) -> &RingHeader {
        unsafe { &*self.base.as_ptr().cast::<RingHeader>() }
    }

    #[inline]
    fn data_ptr(&self) -> *const u8 {
        unsafe { self.base.as_ptr().add(HEADER_SIZE) }
    }

    pub(crate) fn stats(&self) -> RingStats {
        let header = self.header();
        let write_pos = header.write_pos.load(Ordering::Acquire);
        let read_pos = header.read_pos.load(Ordering::Acquire);
        let flags = header.state_flags.load(Ordering::Acquire);
        RingStats {
            generation: header.generation.load(Ordering::Acquire),
            capacity: self.capacity,
            unread_bytes: write_pos.saturating_sub(read_pos).min(self.capacity as u64) as usize,
            dropped_non_key: header.dropped_non_key.load(Ordering::Relaxed),
            dropped_key: header.dropped_key.load(Ordering::Relaxed),
            keyframe_requested: flags & STATE_KEYFRAME_REQUESTED != 0,
            writer_closed: flags & STATE_WRITER_CLOSED != 0,
            reader_closed: flags & STATE_READER_CLOSED != 0,
        }
    }

    /// Ask the producer to emit a keyframe on its next cycle.
    pub(crate) fn request_keyframe(&self) {
        self.header()
            .state_flags
            .fetch_or(STATE_KEYFRAME_REQUESTED, Ordering::Release);
    }

    /// Mark the reader as closed so any subsequent writer push fails cleanly with `ReaderClosed`.
    pub(crate) fn close(&self) {
        self.header()
            .state_flags
            .fetch_or(STATE_READER_CLOSED, Ordering::Release);
    }

    /// Read the next available compressed frame from the shared-memory ring.
    pub(crate) fn try_read(&mut self) -> Result<ReadOutcome, RingError> {
        let header = self.header();
        loop {
            let mut read_pos = header.read_pos.load(Ordering::Relaxed);
            let mut write_pos = header.write_pos.load(Ordering::Acquire);
            if write_pos < read_pos || !write_pos.is_multiple_of(8) || !read_pos.is_multiple_of(8) {
                return Err(RingError::Corrupt);
            }
            let mut unread = write_pos - read_pos;
            if unread > self.capacity as u64 {
                return Err(RingError::Corrupt);
            }
            if unread == 0 {
                let closed = header.state_flags.load(Ordering::Acquire) & STATE_WRITER_CLOSED != 0;
                if !closed {
                    return Ok(ReadOutcome::Empty);
                }
                // Re-read `write_pos` after observing `WRITER_CLOSED` to avoid missing
                // the final frame written just before close.
                write_pos = header.write_pos.load(Ordering::Acquire);
                if write_pos < read_pos {
                    return Err(RingError::Corrupt);
                }
                unread = write_pos - read_pos;
                if unread == 0 {
                    return Ok(ReadOutcome::Closed);
                }
                if unread > self.capacity as u64 {
                    return Err(RingError::Corrupt);
                }
            }

            if unread < RECORD_PREFIX_SIZE as u64 {
                return Err(RingError::Corrupt);
            }
            let offset = (read_pos % (self.capacity as u64)) as usize;
            if offset + RECORD_PREFIX_SIZE > self.capacity {
                return Err(RingError::Corrupt);
            }

            let data = self.data_ptr();
            let mut prefix = [0u8; RECORD_PREFIX_SIZE];
            unsafe {
                std::ptr::copy_nonoverlapping(data.add(offset), prefix.as_mut_ptr(), RECORD_PREFIX_SIZE);
            }
            let kind = u32::from_le_bytes(prefix[0..4].try_into().unwrap());
            let record_len = u32::from_le_bytes(prefix[4..8].try_into().unwrap()) as usize;
            if record_len < RECORD_PREFIX_SIZE
                || record_len % 8 != 0
                || (record_len as u64) > unread
                || offset + record_len > self.capacity
            {
                return Err(RingError::Corrupt);
            }

            match kind {
                RECORD_WRAP => {
                    if offset + record_len != self.capacity {
                        return Err(RingError::Corrupt);
                    }
                    read_pos = read_pos
                        .checked_add(record_len as u64)
                        .ok_or(RingError::Corrupt)?;
                    header.read_pos.store(read_pos, Ordering::Release);
                    continue;
                }
                RECORD_FRAME => {
                    if record_len < RECORD_PREFIX_SIZE + FRAME_HEADER_SIZE {
                        return Err(RingError::Corrupt);
                    }
                    let mut raw_header = [0u8; FRAME_HEADER_SIZE];
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            data.add(offset + RECORD_PREFIX_SIZE),
                            raw_header.as_mut_ptr(),
                            FRAME_HEADER_SIZE,
                        );
                    }
                    let (mut frame, payload_len) = decode_frame_header(&raw_header)?;
                    let expected_len = align8(payload_len)
                        .and_then(|p| RECORD_PREFIX_SIZE.checked_add(FRAME_HEADER_SIZE)?.checked_add(p))
                        .ok_or(RingError::Corrupt)?;
                    if expected_len != record_len {
                        return Err(RingError::Corrupt);
                    }
                    let mut payload = vec![0u8; payload_len];
                    if payload_len > 0 {
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                data.add(offset + RECORD_PREFIX_SIZE + FRAME_HEADER_SIZE),
                                payload.as_mut_ptr(),
                                payload_len,
                            );
                        }
                    }
                    frame.payload = payload;
                    read_pos = read_pos
                        .checked_add(record_len as u64)
                        .ok_or(RingError::Corrupt)?;
                    header.read_pos.store(read_pos, Ordering::Release);
                    return Ok(ReadOutcome::Frame(frame));
                }
                _ => return Err(RingError::Corrupt),
            }
        }
    }
}

/// Safe heap-backed aligned ring memory (for cross-platform tests and in-process harnesses).
pub(crate) struct OwnedRingMemory {
    ptr: NonNull<u8>,
    layout: Layout,
}

unsafe impl Send for OwnedRingMemory {}
unsafe impl Sync for OwnedRingMemory {}

impl OwnedRingMemory {
    pub(crate) fn new(data_capacity: usize, generation: u64) -> Result<Arc<Self>, RingError> {
        let total_bytes = required_total_bytes(data_capacity)?;
        let layout = Layout::from_size_align(total_bytes, std::mem::align_of::<RingHeader>())
            .map_err(|_| RingError::InvalidCapacity(data_capacity))?;
        let raw = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(raw).ok_or(RingError::InvalidCapacity(data_capacity))?;
        if let Err(err) = unsafe { init_memory(ptr, total_bytes, generation) } {
            unsafe { dealloc(ptr.as_ptr(), layout) };
            return Err(err);
        }
        Ok(Arc::new(Self { ptr, layout }))
    }

    pub(crate) fn total_bytes(&self) -> usize {
        self.layout.size()
    }

    pub(crate) fn as_non_null(&self) -> NonNull<u8> {
        self.ptr
    }

    pub(crate) fn split(self: Arc<Self>) -> Result<(OwnedRingWriter, OwnedRingReader), RingError> {
        let writer = unsafe { RawRingWriter::attach(self.ptr, self.total_bytes())? };
        let reader = unsafe { RawRingReader::attach(self.ptr, self.total_bytes())? };
        Ok((
            OwnedRingWriter {
                _backing: self.clone(),
                inner: writer,
            },
            OwnedRingReader {
                _backing: self,
                inner: reader,
            },
        ))
    }
}

impl Drop for OwnedRingMemory {
    fn drop(&mut self) {
        unsafe {
            dealloc(self.ptr.as_ptr(), self.layout);
        }
    }
}

pub(crate) struct OwnedRingWriter {
    _backing: Arc<OwnedRingMemory>,
    inner: RawRingWriter,
}

impl OwnedRingWriter {
    pub(crate) fn write(&mut self, frame: &RingFrameRef<'_>) -> Result<WriteOutcome, RingError> {
        self.inner.write(frame)
    }
    pub(crate) fn take_keyframe_requested(&self) -> bool {
        self.inner.take_keyframe_requested()
    }
    pub(crate) fn stats(&self) -> RingStats {
        self.inner.stats()
    }
    pub(crate) fn close(&self) {
        self.inner.close();
    }
}

impl Drop for OwnedRingWriter {
    fn drop(&mut self) {
        self.inner.close();
    }
}

pub(crate) struct OwnedRingReader {
    _backing: Arc<OwnedRingMemory>,
    inner: RawRingReader,
}

impl OwnedRingReader {
    pub(crate) fn try_read(&mut self) -> Result<ReadOutcome, RingError> {
        self.inner.try_read()
    }
    pub(crate) fn request_keyframe(&self) {
        self.inner.request_keyframe();
    }
    pub(crate) fn stats(&self) -> RingStats {
        self.inner.stats()
    }
    pub(crate) fn close(&self) {
        self.inner.close();
    }
}

impl Drop for OwnedRingReader {
    fn drop(&mut self) {
        self.inner.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_frame(frame_id: u64, keyframe: bool, payload_len: usize) -> RingFrame {
        let payload = (0..payload_len)
            .map(|i| ((frame_id as usize).wrapping_add(i).wrapping_mul(31) & 0xff) as u8)
            .collect();
        RingFrame {
            stream_id: 7,
            frame_id,
            timestamp_100ns: (frame_id as i64) * 166_667,
            keyframe,
            is_new: true,
            timing: Some(WireTiming {
                captured_qpc: 10_000_000 + (frame_id as i64) * 166_667,
                encode_started_qpc: 10_000_500 + (frame_id as i64) * 166_667,
                encode_finished_qpc: 10_002_500 + (frame_id as i64) * 166_667,
            }),
            format: Format {
                codec: Codec::H265,
                chroma: 1,
                depth: 10,
            },
            color: VideoColorSpace {
                primaries: 9,
                transfer: 16,
                matrix: 9,
                range: 2,
                hdr_metadata: Some(HdrMetadata {
                    max_luminance: 1000,
                    min_luminance: 50,
                    chromaticity: [34000, 16000, 13250, 34500, 7500, 3000, 15635, 16450],
                    max_content_light_level: 1000,
                    max_frame_average_light_level: 400,
                }),
            },
            meta: Some(FrameMeta {
                flags: 0x15,
                epoch: 3,
                frame_id: (frame_id & 0xffff) as u16,
                ref_id: (frame_id.saturating_sub(1) & 0xffff) as u16,
            }),
            ltr: LtrOutput {
                marked: Some(1),
                used: Some(0),
            },
            payload,
        }
    }

    #[test]
    fn round_trip_preserves_full_encoded_metadata_and_hdr() {
        let mem = OwnedRingMemory::new(MIN_DATA_CAPACITY, 42).unwrap();
        let (mut writer, mut reader) = mem.split().unwrap();
        assert_eq!(writer.stats().generation, 42);
        assert_eq!(reader.try_read().unwrap(), ReadOutcome::Empty);

        // Odd payload length exercises 8-byte padding.
        let frame = sample_frame(1, true, 1337);
        assert_eq!(writer.write(&frame.as_ref()).unwrap(), WriteOutcome::Written);

        let ReadOutcome::Frame(got) = reader.try_read().unwrap() else {
            panic!("expected frame");
        };
        assert_eq!(got, frame);
        assert_eq!(reader.try_read().unwrap(), ReadOutcome::Empty);

        // Verify conversion into `Encoded` preserves every field.
        let encoded = got.into_encoded(10_200_000, 10_000_000);
        assert!(encoded.keyframe);
        assert_eq!(encoded.data.len(), 1337);
        assert_eq!(encoded.format, frame.format);
        assert_eq!(encoded.color, frame.color);
        assert_eq!(encoded.meta, frame.meta);
        assert_eq!(encoded.ltr, frame.ltr);
        assert!(encoded.timing.is_some());
    }

    #[test]
    fn wrap_around_handles_tail_sentinel_and_multiple_cycles() {
        let mem = OwnedRingMemory::new(MIN_DATA_CAPACITY, 1).unwrap();
        let (mut writer, mut reader) = mem.split().unwrap();

        // 13 KiB frames force a wrap every ~4 frames inside a 64 KiB ring.
        for id in 0..40u64 {
            let frame = sample_frame(id, id % 5 == 0, 13_003 + (id as usize % 7));
            assert_eq!(writer.write(&frame.as_ref()).unwrap(), WriteOutcome::Written);
            let ReadOutcome::Frame(got) = reader.try_read().unwrap() else {
                panic!("expected frame {id}");
            };
            assert_eq!(got, frame);
        }
        assert_eq!(reader.try_read().unwrap(), ReadOutcome::Empty);
        assert_eq!(writer.stats().dropped_non_key, 0);
    }

    #[test]
    fn backpressure_drops_delta_frames_and_latches_keyframe_request() {
        let mem = OwnedRingMemory::new(MIN_DATA_CAPACITY, 7).unwrap();
        let (mut writer, mut reader) = mem.split().unwrap();

        // Fill past 75% watermark (48 KiB of 64 KiB) with keyframes.
        for id in 0..4u64 {
            let kf = sample_frame(id, true, 12_500);
            assert_eq!(writer.write(&kf.as_ref()).unwrap(), WriteOutcome::Written);
        }
        assert!(writer.stats().unread_bytes >= (MIN_DATA_CAPACITY * 3) / 4);

        // Delta frame must drop without blocking and request a keyframe.
        let delta = sample_frame(4, false, 4_000);
        assert_eq!(
            writer.write(&delta.as_ref()).unwrap(),
            WriteOutcome::DroppedBackpressure
        );
        assert_eq!(writer.stats().dropped_non_key, 1);
        assert!(writer.take_keyframe_requested());
        assert!(!writer.take_keyframe_requested());

        // A small keyframe still fits below 100% capacity.
        let small_kf = sample_frame(5, true, 4_000);
        assert_eq!(
            writer.write(&small_kf.as_ref()).unwrap(),
            WriteOutcome::Written
        );

        // Drain all 5 written frames in exact FIFO order.
        let mut ids = Vec::new();
        while let ReadOutcome::Frame(f) = reader.try_read().unwrap() {
            ids.push(f.frame_id);
        }
        assert_eq!(ids, vec![0, 1, 2, 3, 5]);
    }

    #[test]
    fn writer_and_reader_close_teardown_semantics() {
        let mem = OwnedRingMemory::new(MIN_DATA_CAPACITY, 9).unwrap();
        let (mut writer, mut reader) = mem.split().unwrap();

        let f1 = sample_frame(10, true, 256);
        assert_eq!(writer.write(&f1.as_ref()).unwrap(), WriteOutcome::Written);
        drop(writer);

        // Unread frame must still be drained before observing Closed.
        let ReadOutcome::Frame(got) = reader.try_read().unwrap() else {
            panic!("expected buffered frame before close");
        };
        assert_eq!(got.frame_id, 10);
        assert_eq!(reader.try_read().unwrap(), ReadOutcome::Closed);

        // Reader close causes writer to fail immediately.
        let mem2 = OwnedRingMemory::new(MIN_DATA_CAPACITY, 10).unwrap();
        let (mut writer2, reader2) = mem2.split().unwrap();
        drop(reader2);
        let f2 = sample_frame(11, true, 128);
        assert_eq!(
            writer2.write(&f2.as_ref()).unwrap_err(),
            RingError::ReaderClosed
        );
    }

    #[test]
    fn corrupt_header_and_record_lengths_are_rejected_without_panic() {
        let mem = OwnedRingMemory::new(MIN_DATA_CAPACITY, 1).unwrap();
        // Corrupt magic
        unsafe {
            *mem.as_non_null().as_ptr() = b'X';
            assert_eq!(
                RawRingReader::attach(mem.as_non_null(), mem.total_bytes()).err(),
                Some(RingError::InvalidMagic)
            );
            *mem.as_non_null().as_ptr() = MAGIC[0];
        }

        // Corrupt record_len beyond unread window
        let (mut writer, mut reader) = mem.clone().split().unwrap();
        let f = sample_frame(1, true, 64);
        writer.write(&f.as_ref()).unwrap();
        unsafe {
            let data = mem.as_non_null().as_ptr().add(HEADER_SIZE);
            let bogus_len = (MIN_DATA_CAPACITY as u32) + 64;
            std::ptr::copy_nonoverlapping(bogus_len.to_le_bytes().as_ptr(), data.add(4), 4);
        }
        assert_eq!(reader.try_read().unwrap_err(), RingError::Corrupt);
    }

    #[test]
    fn concurrent_spsc_stress_transfers_5000_frames_intact() {
        let mem = OwnedRingMemory::new(256 * 1024, 99).unwrap();
        let (mut writer, mut reader) = mem.split().unwrap();
        let total_frames = 5_000u64;

        let producer = std::thread::spawn(move || {
            let mut sent_ids = Vec::new();
            for id in 0..total_frames {
                let key = id % 30 == 0 || writer.take_keyframe_requested();
                let len = if key { 8_192 + (id as usize % 511) } else { 1_024 + (id as usize % 257) };
                let frame = sample_frame(id, key, len);
                loop {
                    match writer.write(&frame.as_ref()).unwrap() {
                        WriteOutcome::Written => {
                            sent_ids.push(id);
                            break;
                        }
                        WriteOutcome::DroppedBackpressure => {
                            if !key {
                                break;
                            }
                            std::thread::yield_now();
                        }
                    }
                }
            }
            writer.close();
            sent_ids
        });

        let mut received = Vec::new();
        loop {
            match reader.try_read().unwrap() {
                ReadOutcome::Frame(frame) => {
                    let expected = sample_frame(frame.frame_id, frame.keyframe, frame.payload.len());
                    assert_eq!(frame.payload, expected.payload);
                    assert_eq!(frame.timestamp_100ns, expected.timestamp_100ns);
                    received.push(frame.frame_id);
                }
                ReadOutcome::Empty => std::thread::yield_now(),
                ReadOutcome::Closed => break,
            }
        }
        let sent_ids = producer.join().unwrap();
        assert_eq!(received, sent_ids);
        assert!(received.len() >= 100);
    }

    #[test]
    fn exact_tail_boundary_and_eight_byte_wrap_sentinel() {
        let mem = OwnedRingMemory::new(MIN_DATA_CAPACITY, 55).unwrap();
        let (mut writer, mut reader) = mem.split().unwrap();

        // Record size = 8 (prefix) + 96 (header) + align8(payload).
        // Choose payload so 1 record = 1024 bytes -> 64 records fit exact 65536 bytes.
        let exact_payload = 1024 - RECORD_PREFIX_SIZE - FRAME_HEADER_SIZE;
        for id in 0..64u64 {
            let f = sample_frame(id, id == 0, exact_payload);
            assert_eq!(writer.write(&f.as_ref()).unwrap(), WriteOutcome::Written);
            let ReadOutcome::Frame(got) = reader.try_read().unwrap() else {
                panic!("expected exact frame {id}");
            };
            assert_eq!(got.frame_id, id);
        }
        // Next frame should start cleanly at offset 0 without any wrap sentinel.
        let f64 = sample_frame(64, true, exact_payload);
        assert_eq!(writer.write(&f64.as_ref()).unwrap(), WriteOutcome::Written);
        let ReadOutcome::Frame(got64) = reader.try_read().unwrap() else {
            panic!("expected frame 64");
        };
        assert_eq!(got64.frame_id, 64);

        // Now leave exactly 8 bytes at the tail so the wrap sentinel is 8 bytes.
        // We already consumed 1024 bytes after offset 0; remaining tail is 65536 - 1024 = 64512.
        // Write 62 frames of 1024 bytes (63488) + 1 frame of 1016 bytes -> leaves 8 bytes at tail.
        for id in 65..127u64 {
            let f = sample_frame(id, false, exact_payload);
            assert_eq!(writer.write(&f.as_ref()).unwrap(), WriteOutcome::Written);
            assert!(matches!(reader.try_read().unwrap(), ReadOutcome::Frame(_)));
        }
        let leave_eight = sample_frame(127, false, 1016 - RECORD_PREFIX_SIZE - FRAME_HEADER_SIZE);
        assert_eq!(
            writer.write(&leave_eight.as_ref()).unwrap(),
            WriteOutcome::Written
        );
        assert!(matches!(reader.try_read().unwrap(), ReadOutcome::Frame(_)));

        // Writing a normal frame now must emit an 8-byte RECORD_WRAP and place frame at offset 0.
        let wrapped = sample_frame(128, true, 500);
        assert_eq!(
            writer.write(&wrapped.as_ref()).unwrap(),
            WriteOutcome::Written
        );
        let ReadOutcome::Frame(got128) = reader.try_read().unwrap() else {
            panic!("expected wrapped frame 128");
        };
        assert_eq!(got128, wrapped);
    }

    #[test]
    fn rejects_oversized_frame_invalid_codec_and_bad_wrap_sentinel() {
        let mem = OwnedRingMemory::new(MIN_DATA_CAPACITY, 3).unwrap();
        let (mut writer, mut reader) = mem.clone().split().unwrap();

        // Oversized payload > capacity must fail without corrupting ring state.
        let huge = sample_frame(1, true, MIN_DATA_CAPACITY);
        assert_eq!(
            writer.write(&huge.as_ref()).unwrap_err(),
            RingError::FrameTooLarge(MIN_DATA_CAPACITY)
        );
        assert_eq!(reader.try_read().unwrap(), ReadOutcome::Empty);

        // Corrupt codec byte in a written frame.
        let f = sample_frame(2, true, 32);
        assert_eq!(writer.write(&f.as_ref()).unwrap(), WriteOutcome::Written);
        unsafe {
            let data = mem.as_non_null().as_ptr().add(HEADER_SIZE);
            // Codec byte is at RECORD_PREFIX_SIZE + 56.
            *data.add(RECORD_PREFIX_SIZE + 56) = 99;
        }
        assert_eq!(reader.try_read().unwrap_err(), RingError::Corrupt);

        // Bad wrap sentinel that does not span to exact end of ring must be rejected.
        let mem2 = OwnedRingMemory::new(MIN_DATA_CAPACITY, 4).unwrap();
        let (mut writer2, mut reader2) = mem2.clone().split().unwrap();
        let f2 = sample_frame(3, true, 64);
        assert_eq!(writer2.write(&f2.as_ref()).unwrap(), WriteOutcome::Written);
        unsafe {
            let data = mem2.as_non_null().as_ptr().add(HEADER_SIZE);
            std::ptr::copy_nonoverlapping(RECORD_WRAP.to_le_bytes().as_ptr(), data, 4);
            std::ptr::copy_nonoverlapping(16u32.to_le_bytes().as_ptr(), data.add(4), 4);
        }
        assert_eq!(reader2.try_read().unwrap_err(), RingError::Corrupt);
    }
}
