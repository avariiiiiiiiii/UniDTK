//! Pure-Rust audio playback engine (`symphonia` + `cpal`).
//!
//! Replaces `libmpv-2.dll` for local audio playback:
//! - `SpscRing`: lock-free single-producer / single-consumer ring buffer of
//!   `8192` stereo `f32` frames (64 KiB) backed by `AtomicU32` bit-patterns.
//! - `audio-decode` worker thread: probes/decodes via `symphonia`, mixes to
//!   stereo `f32`, anti-aliases downsamples (`src > dst * 1.1`) through a
//!   2-pole Butterworth lowpass, and resamples via Catmull-Rom cubic spline
//!   with a 4-sample history window preserved across packet boundaries.
//! - `cpal` output callback: wait-free, allocation-free, mutex-free, log-free;
//!   drains stale audio cleanly via `seek_gen`, applies volume/ReplayGain/mute
//!   atomically, soft-clamps to `[-1.0, 1.0]`, and tracks `frames_consumed`.
//! - Lifecycle: owns `cpal::Stream` strictly on `audio-decode`, initializes
//!   WASAPI COM (`COINIT_MULTITHREADED`) with RAII cleanup, recovers from
//!   endpoint hotplug, supports gapless next-track pre-queue, and drops the
//!   stream + decoder on `stop()` or after 30 s of pause (`0 MB` idle state).

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::{
    collections::VecDeque,
    f64::consts::{PI, SQRT_2},
    fs::File,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use symphonia::core::{
    audio::{SampleBuffer, SignalSpec},
    codecs::{Decoder, DecoderOptions, CODEC_TYPE_NULL},
    errors::Error as SymphoniaError,
    formats::{FormatOptions, FormatReader, SeekMode, SeekTo},
    io::MediaSourceStream,
    meta::{MetadataOptions, MetadataRevision, StandardTagKey, Value as MetaValue},
    probe::Hint,
    units::{Time, TimeBase},
};
#[cfg(windows)]
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

/// Number of stereo `f32` frames stored in the lock-free SPSC ring buffer.
pub const RING_FRAMES: usize = 8192;
const RING_MASK: u64 = (RING_FRAMES as u64) - 1;
const IDLE_DROP_TIMEOUT: Duration = Duration::from_secs(30);
const DECODE_CHUNK_SLEEP: Duration = Duration::from_millis(5);
const PAUSED_POLL_INTERVAL: Duration = Duration::from_millis(200);
const SEEK_DRAIN_WAIT_MAX: Duration = Duration::from_millis(60);

/// Metadata returned when a track is probed and opened.
#[derive(Debug, Clone)]
pub struct TrackOpenInfo {
    pub duration_secs: f64,
    pub sample_rate: u32,
    pub replaygain_linear: f32,
}

/// Notification emitted when a pre-queued gapless next track begins playing.
#[derive(Debug, Clone)]
pub struct GaplessTransition {
    pub path: PathBuf,
    pub duration_secs: f64,
}

/// Lock-free single-producer / single-consumer ring buffer for stereo `f32` frames.
pub struct SpscRing {
    buf: Box<[AtomicU32]>,
    write_idx: AtomicU64,
    read_idx: AtomicU64,
}

impl SpscRing {
    pub fn new() -> Self {
        debug_assert!(RING_FRAMES.is_power_of_two());
        let mut raw = Vec::with_capacity(RING_FRAMES * 2);
        for _ in 0..(RING_FRAMES * 2) {
            raw.push(AtomicU32::new(0.0_f32.to_bits()));
        }
        Self {
            buf: raw.into_boxed_slice(),
            write_idx: AtomicU64::new(0),
            read_idx: AtomicU64::new(0),
        }
    }

    pub fn capacity_frames(&self) -> usize {
        RING_FRAMES
    }

    /// Free frames available for the single producer.
    pub fn write_available(&self) -> usize {
        let r = self.read_idx.load(Ordering::Acquire);
        let w = self.write_idx.load(Ordering::Relaxed);
        RING_FRAMES.saturating_sub(w.saturating_sub(r) as usize)
    }

    /// Readable frames available for the single consumer.
    pub fn read_available(&self) -> usize {
        let w = self.write_idx.load(Ordering::Acquire);
        let r = self.read_idx.load(Ordering::Relaxed);
        w.saturating_sub(r) as usize
    }

    pub fn write_position(&self) -> u64 {
        self.write_idx.load(Ordering::Acquire)
    }

    pub fn read_position(&self) -> u64 {
        self.read_idx.load(Ordering::Acquire)
    }

    pub fn is_empty(&self) -> bool {
        self.read_idx.load(Ordering::Acquire) == self.write_idx.load(Ordering::Acquire)
    }

    /// Push up to `frames.len()` stereo frames. Returns the number pushed.
    /// Must only be called by the single producer thread.
    pub fn push_frames(&self, frames: &[[f32; 2]]) -> usize {
        let avail = self.write_available();
        let count = avail.min(frames.len());
        if count == 0 {
            return 0;
        }
        let w = self.write_idx.load(Ordering::Relaxed);
        for (i, frame) in frames[..count].iter().enumerate() {
            let slot = ((w + i as u64) & RING_MASK) as usize * 2;
            self.buf[slot].store(frame[0].to_bits(), Ordering::Relaxed);
            self.buf[slot + 1].store(frame[1].to_bits(), Ordering::Relaxed);
        }
        self.write_idx.store(w + count as u64, Ordering::Release);
        count
    }

    /// Push one stereo frame. Returns `false` if the ring is currently full.
    pub fn try_push_frame(&self, frame: [f32; 2]) -> bool {
        self.push_frames(&[frame]) == 1
    }

    /// Pop up to `out.len()` stereo frames. Returns the number popped.
    /// Must only be called by the single consumer callback.
    pub fn pop_frames(&self, out: &mut [[f32; 2]]) -> usize {
        let w = self.write_idx.load(Ordering::Acquire);
        let r = self.read_idx.load(Ordering::Relaxed);
        let avail = w.saturating_sub(r) as usize;
        let count = avail.min(out.len());
        if count == 0 {
            return 0;
        }
        for (i, dst) in out[..count].iter_mut().enumerate() {
            let slot = ((r + i as u64) & RING_MASK) as usize * 2;
            dst[0] = f32::from_bits(self.buf[slot].load(Ordering::Relaxed));
            dst[1] = f32::from_bits(self.buf[slot + 1].load(Ordering::Relaxed));
        }
        self.read_idx.store(r + count as u64, Ordering::Release);
        count
    }

    /// Pop a single stereo frame (`None` when empty). Consumer-only.
    #[inline]
    pub fn try_pop_frame(&self) -> Option<[f32; 2]> {
        let w = self.write_idx.load(Ordering::Acquire);
        let r = self.read_idx.load(Ordering::Relaxed);
        if w <= r {
            return None;
        }
        let slot = (r & RING_MASK) as usize * 2;
        let l = f32::from_bits(self.buf[slot].load(Ordering::Relaxed));
        let ch_r = f32::from_bits(self.buf[slot + 1].load(Ordering::Relaxed));
        self.read_idx.store(r + 1, Ordering::Release);
        Some([l, ch_r])
    }

    /// Consumer-only drain executed inside `cpal` callback on `seek_gen` change.
    #[inline]
    pub fn drain_consumer(&self) {
        let w = self.write_idx.load(Ordering::Acquire);
        self.read_idx.store(w, Ordering::Release);
    }

    /// Reset indices ONLY while no `cpal::Stream` consumer callback is alive.
    pub fn reset_offline(&self) {
        self.read_idx.store(0, Ordering::Release);
        self.write_idx.store(0, Ordering::Release);
    }
}

impl Default for SpscRing {
    fn default() -> Self {
        Self::new()
    }
}

/// Two-pole Butterworth lowpass biquad filter (Direct Form II Transposed) per stereo channel.
/// Used before downsampling (`src_rate > dst_rate * 1.1`) to suppress aliasing.
#[derive(Debug, Clone)]
pub struct ButterworthLowpass {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: [f64; 2],
    z2: [f64; 2],
}

impl ButterworthLowpass {
    pub fn new(src_rate: u32, dst_rate: u32) -> Self {
        let cutoff = 0.45 * dst_rate as f64;
        let fc = (cutoff / src_rate.max(1) as f64).clamp(0.01, 0.49);
        let k = (PI * fc).tan();
        let k2 = k * k;
        let norm = 1.0 / (1.0 + SQRT_2 * k + k2);
        let b0 = k2 * norm;
        let b1 = 2.0 * b0;
        let b2 = b0;
        let a1 = 2.0 * (k2 - 1.0) * norm;
        let a2 = (1.0 - SQRT_2 * k + k2) * norm;
        Self {
            b0,
            b1,
            b2,
            a1,
            a2,
            z1: [0.0; 2],
            z2: [0.0; 2],
        }
    }

    pub fn reset(&mut self) {
        self.z1 = [0.0; 2];
        self.z2 = [0.0; 2];
    }

    #[inline]
    pub fn process_stereo(&mut self, frame: [f32; 2]) -> [f32; 2] {
        let mut out = [0.0_f32; 2];
        for ch in 0..2 {
            let x = frame[ch] as f64;
            let y = self.b0 * x + self.z1[ch];
            self.z1[ch] = self.b1 * x - self.a1 * y + self.z2[ch];
            self.z2[ch] = self.b2 * x - self.a2 * y;
            out[ch] = y as f32;
        }
        out
    }
}

/// Catmull-Rom cubic stereo resampler preserving a 4-sample sliding window across packets.
#[derive(Debug, Clone)]
pub struct CatmullRomResampler {
    src_rate: u32,
    dst_rate: u32,
    ratio: f64,
    pos: f64,
    started: bool,
    window: VecDeque<[f32; 2]>,
    lowpass: Option<ButterworthLowpass>,
}

impl CatmullRomResampler {
    pub fn new(src_rate: u32, dst_rate: u32) -> Self {
        let src_rate = src_rate.max(1);
        let dst_rate = dst_rate.max(1);
        let lowpass = if (src_rate as f64) > (dst_rate as f64) * 1.1 {
            Some(ButterworthLowpass::new(src_rate, dst_rate))
        } else {
            None
        };
        Self {
            src_rate,
            dst_rate,
            ratio: src_rate as f64 / dst_rate as f64,
            pos: 0.0,
            started: false,
            window: VecDeque::with_capacity(8),
            lowpass,
        }
    }

    pub fn is_passthrough(&self) -> bool {
        self.src_rate == self.dst_rate
    }

    pub fn reset(&mut self) {
        self.pos = 0.0;
        self.started = false;
        self.window.clear();
        if let Some(lp) = self.lowpass.as_mut() {
            lp.reset();
        }
    }

    pub fn push_block(&mut self, input: &[[f32; 2]], out: &mut Vec<[f32; 2]>) {
        if self.is_passthrough() {
            out.extend_from_slice(input);
            return;
        }
        for &raw in input {
            let filtered = match self.lowpass.as_mut() {
                Some(lp) => lp.process_stereo(raw),
                None => raw,
            };
            if !self.started {
                // Mirror the leading sample once as p0 so interpolation at t=0 starts on sample 0.
                self.window.push_back(filtered);
                self.started = true;
            }
            self.window.push_back(filtered);
            self.drain_ready(out);
        }
    }

    /// Flush remaining buffered edge samples at track EOF.
    pub fn flush(&mut self, out: &mut Vec<[f32; 2]>) {
        if self.is_passthrough() || !self.started || self.window.is_empty() {
            return;
        }
        let trailing = self.window.len().saturating_sub(1);
        if trailing == 0 {
            return;
        }
        let last = *self.window.back().unwrap_or(&[0.0, 0.0]);
        self.window.push_back(last);
        self.window.push_back(last);
        let mut popped = 0usize;
        loop {
            while self.pos >= 1.0 && self.window.len() >= 4 && popped < trailing {
                self.window.pop_front();
                self.pos -= 1.0;
                popped += 1;
            }
            if popped < trailing && self.pos < 1.0 && self.window.len() >= 4 {
                let sample = catmull_rom_stereo(
                    self.window[0],
                    self.window[1],
                    self.window[2],
                    self.window[3],
                    self.pos as f32,
                );
                out.push(sample);
                self.pos += self.ratio;
            } else {
                break;
            }
        }
        self.reset();
    }

    fn drain_ready(&mut self, out: &mut Vec<[f32; 2]>) {
        loop {
            while self.pos >= 1.0 && self.window.len() >= 4 {
                self.window.pop_front();
                self.pos -= 1.0;
            }
            if self.pos < 1.0 && self.window.len() >= 4 {
                let sample = catmull_rom_stereo(
                    self.window[0],
                    self.window[1],
                    self.window[2],
                    self.window[3],
                    self.pos as f32,
                );
                out.push(sample);
                self.pos += self.ratio;
            } else {
                break;
            }
        }
    }
}

#[inline]
fn catmull_rom_scalar(p0: f32, p1: f32, p2: f32, p3: f32, t: f32) -> f32 {
    let t2 = t * t;
    let t3 = t2 * t;
    0.5 * ((2.0 * p1)
        + (-p0 + p2) * t
        + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t2
        + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t3)
}

#[inline]
fn catmull_rom_stereo(p0: [f32; 2], p1: [f32; 2], p2: [f32; 2], p3: [f32; 2], t: f32) -> [f32; 2] {
    [
        catmull_rom_scalar(p0[0], p1[0], p2[0], p3[0], t),
        catmull_rom_scalar(p0[1], p1[1], p2[1], p3[1], t),
    ]
}

#[inline]
fn soft_clamp(x: f32) -> f32 {
    if !x.is_finite() {
        return 0.0;
    }
    if x > 0.98 {
        0.98 + 0.02 * ((x - 0.98) / 0.02).tanh()
    } else if x < -0.98 {
        -0.98 - 0.02 * ((-x - 0.98) / 0.02).tanh()
    } else {
        x
    }
}

/// Mix decoded interleaved multi-channel `f32` samples into stereo frames.
fn mix_interleaved_to_stereo(samples: &[f32], channels: usize, dst: &mut Vec<[f32; 2]>) {
    dst.clear();
    if channels == 0 || samples.is_empty() {
        return;
    }
    if channels == 1 {
        dst.reserve(samples.len());
        for &s in samples {
            dst.push([s, s]);
        }
        return;
    }
    let frames = samples.len() / channels;
    dst.reserve(frames);
    for frame in samples.chunks_exact(channels) {
        dst.push([frame[0], frame[1]]);
    }
}

#[derive(Default)]
struct ReplayGainTags {
    album_gain_db: Option<f32>,
    album_peak: Option<f32>,
    track_gain_db: Option<f32>,
    track_peak: Option<f32>,
}

impl ReplayGainTags {
    fn ingest_revision(&mut self, rev: &MetadataRevision) {
        for tag in rev.tags() {
            let key_upper = tag.key.trim().to_ascii_uppercase();
            match tag.std_key {
                Some(StandardTagKey::ReplayGainAlbumGain) => {
                    if let Some(db) = parse_gain_db(&tag.value) {
                        self.album_gain_db = Some(db);
                    }
                }
                Some(StandardTagKey::ReplayGainAlbumPeak) => {
                    if let Some(pk) = parse_peak_value(&tag.value) {
                        self.album_peak = Some(pk);
                    }
                }
                Some(StandardTagKey::ReplayGainTrackGain) => {
                    if let Some(db) = parse_gain_db(&tag.value) {
                        self.track_gain_db = Some(db);
                    }
                }
                Some(StandardTagKey::ReplayGainTrackPeak) => {
                    if let Some(pk) = parse_peak_value(&tag.value) {
                        self.track_peak = Some(pk);
                    }
                }
                _ => match key_upper.as_str() {
                    "REPLAYGAIN_ALBUM_GAIN" => {
                        if let Some(db) = parse_gain_db(&tag.value) {
                            self.album_gain_db = Some(db);
                        }
                    }
                    "REPLAYGAIN_ALBUM_PEAK" => {
                        if let Some(pk) = parse_peak_value(&tag.value) {
                            self.album_peak = Some(pk);
                        }
                    }
                    "REPLAYGAIN_TRACK_GAIN" => {
                        if let Some(db) = parse_gain_db(&tag.value) {
                            self.track_gain_db = Some(db);
                        }
                    }
                    "REPLAYGAIN_TRACK_PEAK" => {
                        if let Some(pk) = parse_peak_value(&tag.value) {
                            self.track_peak = Some(pk);
                        }
                    }
                    _ => {}
                },
            }
        }
    }

    /// Match the legacy `replaygain = "album"` policy: prefer album gain/peak, fall back to track.
    fn linear_gain(&self) -> f32 {
        let (gain_db, peak) = if let Some(db) = self.album_gain_db {
            (db, self.album_peak.or(self.track_peak))
        } else if let Some(db) = self.track_gain_db {
            (db, self.track_peak)
        } else {
            return 1.0;
        };
        let mut linear = 10.0_f32.powf(gain_db / 20.0);
        if let Some(pk) = peak {
            if pk > 0.0 && linear * pk > 1.0 {
                linear = 1.0 / pk;
            }
        }
        linear.clamp(0.05, 4.0)
    }
}

fn parse_gain_db(val: &MetaValue) -> Option<f32> {
    match val {
        MetaValue::Float(v) if v.is_finite() => Some(*v as f32),
        MetaValue::SignedInt(v) => Some(*v as f32),
        MetaValue::UnsignedInt(v) => Some(*v as f32),
        MetaValue::String(s) => parse_gain_db_str(s),
        _ => None,
    }
}

fn parse_peak_value(val: &MetaValue) -> Option<f32> {
    match val {
        MetaValue::Float(v) if v.is_finite() && *v > 0.0 => Some(*v as f32),
        MetaValue::String(s) => s.trim().parse::<f32>().ok().filter(|v| v.is_finite() && *v > 0.0),
        _ => None,
    }
}

/// Parse ReplayGain dB string such as `"-6.42 dB"`, `"+1.2 db"`, or `"-3.5"`.
pub fn parse_gain_db_str(raw: &str) -> Option<f32> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_suffix("dB")
        .or_else(|| trimmed.strip_suffix("db"))
        .or_else(|| trimmed.strip_suffix("DB"))
        .unwrap_or(trimmed)
        .trim();
    stripped.parse::<f32>().ok().filter(|v| v.is_finite())
}

struct PendingTransition {
    switch_write_idx: u64,
    path: PathBuf,
    duration_secs: f64,
}

struct EngineShared {
    ring: SpscRing,
    paused: AtomicBool,
    mute: AtomicBool,
    volume_bits: AtomicU32,
    replaygain_bits: AtomicU32,
    next_replaygain_bits: AtomicU32,
    replaygain_switch_read_idx: AtomicU64,
    output_rate: AtomicU32,
    base_frame: AtomicU64,
    frames_consumed: AtomicU64,
    consumed_at_seek: AtomicU64,
    target_seek_gen: AtomicU64,
    cb_seek_gen: AtomicU64,
    seek_pending: AtomicBool,
    seek_pending_secs_bits: AtomicU64,
    duration_bits: AtomicU64,
    has_track: AtomicBool,
    decoder_eof: AtomicBool,
    stream_active: AtomicBool,
    stream_gen: AtomicU64,
    device_lost: AtomicBool,
    running: AtomicBool,
    pending_transitions: Mutex<VecDeque<PendingTransition>>,
    completed_transitions: Mutex<VecDeque<GaplessTransition>>,
}

impl EngineShared {
    fn new() -> Self {
        Self {
            ring: SpscRing::new(),
            paused: AtomicBool::new(true),
            mute: AtomicBool::new(false),
            volume_bits: AtomicU32::new(100.0_f32.to_bits()),
            replaygain_bits: AtomicU32::new(1.0_f32.to_bits()),
            next_replaygain_bits: AtomicU32::new(1.0_f32.to_bits()),
            replaygain_switch_read_idx: AtomicU64::new(u64::MAX),
            output_rate: AtomicU32::new(48_000),
            base_frame: AtomicU64::new(0),
            frames_consumed: AtomicU64::new(0),
            consumed_at_seek: AtomicU64::new(0),
            target_seek_gen: AtomicU64::new(0),
            cb_seek_gen: AtomicU64::new(0),
            seek_pending: AtomicBool::new(false),
            seek_pending_secs_bits: AtomicU64::new(0.0_f64.to_bits()),
            duration_bits: AtomicU64::new(0.0_f64.to_bits()),
            has_track: AtomicBool::new(false),
            decoder_eof: AtomicBool::new(false),
            stream_active: AtomicBool::new(false),
            stream_gen: AtomicU64::new(0),
            device_lost: AtomicBool::new(false),
            running: AtomicBool::new(false),
            pending_transitions: Mutex::new(VecDeque::new()),
            completed_transitions: Mutex::new(VecDeque::new()),
        }
    }

    fn advance_transitions(&self) {
        let current_read = self.ring.read_position();
        let Ok(mut pending) = self.pending_transitions.lock() else {
            return;
        };
        while let Some(front) = pending.front() {
            if current_read < front.switch_write_idx {
                break;
            }
            let tr = pending.pop_front().expect("checked front");
            let overshoot = current_read.saturating_sub(tr.switch_write_idx);
            let consumed = self.frames_consumed.load(Ordering::Acquire);
            self.consumed_at_seek
                .store(consumed.saturating_sub(overshoot), Ordering::Release);
            self.base_frame.store(0, Ordering::Release);
            self.duration_bits
                .store(tr.duration_secs.to_bits(), Ordering::Release);
            if let Ok(mut done) = self.completed_transitions.lock() {
                done.push_back(GaplessTransition {
                    path: tr.path,
                    duration_secs: tr.duration_secs,
                });
            }
        }
    }

    fn position_secs(&self) -> f64 {
        self.advance_transitions();
        if self.seek_pending.load(Ordering::Acquire) {
            return f64::from_bits(self.seek_pending_secs_bits.load(Ordering::Acquire));
        }
        let rate = self.output_rate.load(Ordering::Acquire).max(1) as f64;
        let base = self.base_frame.load(Ordering::Acquire);
        let consumed = self.frames_consumed.load(Ordering::Acquire);
        let at_seek = self.consumed_at_seek.load(Ordering::Acquire);
        let played = base.saturating_add(consumed.saturating_sub(at_seek));
        let secs = played as f64 / rate;
        let dur = self.duration_secs();
        if dur > 0.0 {
            secs.min(dur)
        } else {
            secs
        }
    }

    fn duration_secs(&self) -> f64 {
        f64::from_bits(self.duration_bits.load(Ordering::Acquire))
    }

    /// True ONLY once both the decoder has hit EOF (with no queued next track)
    /// AND the consumer has drained every buffered sample from the SPSC ring.
    fn is_eof(&self) -> bool {
        self.has_track.load(Ordering::Acquire)
            && self.decoder_eof.load(Ordering::Acquire)
            && self.ring.is_empty()
    }
}

enum EngineCmd {
    OpenTrack {
        path: PathBuf,
        start_secs: f64,
        reply: SyncSender<Result<TrackOpenInfo, String>>,
    },
    QueueNext {
        path: Option<PathBuf>,
    },
    SetPaused(bool),
    Seek {
        secs: f64,
        reply: SyncSender<Result<(), String>>,
    },
    Stop,
    Shutdown,
}

/// Pure-Rust audio playback engine driving `symphonia` decoding + `cpal` WASAPI output.
pub struct AudioEngine {
    shared: Arc<EngineShared>,
    worker: Mutex<Option<WorkerHandle>>,
}

struct WorkerHandle {
    tx: Sender<EngineCmd>,
    join: Option<JoinHandle<()>>,
}

impl AudioEngine {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(EngineShared::new()),
            worker: Mutex::new(None),
        }
    }

    fn ensure_worker_tx(&self) -> Result<Sender<EngineCmd>, String> {
        let mut guard = self.worker.lock().map_err(|e| e.to_string())?;
        if let Some(worker) = guard.as_ref() {
            return Ok(worker.tx.clone());
        }
        let (tx, rx) = mpsc::channel();
        let shared = Arc::clone(&self.shared);
        let join = thread::Builder::new()
            .name("audio-decode".to_string())
            .spawn(move || run_decode_thread(shared, rx))
            .map_err(|e| format!("failed to spawn audio-decode thread: {e}"))?;
        *guard = Some(WorkerHandle {
            tx: tx.clone(),
            join: Some(join),
        });
        Ok(tx)
    }

    fn existing_worker_tx(&self) -> Option<Sender<EngineCmd>> {
        self.worker
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|w| w.tx.clone()))
    }

    pub fn open_track(&self, path: &Path, start_secs: f64) -> Result<TrackOpenInfo, String> {
        let tx = self.ensure_worker_tx()?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(EngineCmd::OpenTrack {
            path: path.to_path_buf(),
            start_secs: start_secs.max(0.0),
            reply: reply_tx,
        })
        .map_err(|_| "audio-decode thread stopped".to_string())?;
        reply_rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|e| format!("audio open timeout: {e}"))?
    }

    /// Pre-queue (or clear with `None`) a track for gapless playback after the current one ends.
    pub fn queue_next(&self, path: Option<&Path>) {
        if let Some(tx) = self.existing_worker_tx() {
            let _ = tx.send(EngineCmd::QueueNext {
                path: path.map(Path::to_path_buf),
            });
        }
    }

    pub fn set_paused(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::Release);
        if let Some(tx) = self.existing_worker_tx() {
            let _ = tx.send(EngineCmd::SetPaused(paused));
        }
    }

    pub fn set_volume(&self, volume: f64) {
        let clamped = (volume as f32).clamp(0.0, 100.0);
        self.shared
            .volume_bits
            .store(clamped.to_bits(), Ordering::Release);
    }

    pub fn set_mute(&self, mute: bool) {
        self.shared.mute.store(mute, Ordering::Release);
    }

    pub fn seek(&self, secs: f64) -> Result<(), String> {
        let secs = secs.max(0.0);
        let Some(tx) = self.existing_worker_tx() else {
            return Err("audio engine is not active".to_string());
        };
        if !self.shared.has_track.load(Ordering::Acquire) {
            return Err("no active track to seek".to_string());
        }
        self.shared
            .seek_pending_secs_bits
            .store(secs.to_bits(), Ordering::Release);
        self.shared.seek_pending.store(true, Ordering::Release);
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if tx
            .send(EngineCmd::Seek {
                secs,
                reply: reply_tx,
            })
            .is_err()
        {
            self.shared.seek_pending.store(false, Ordering::Release);
            return Err("audio-decode thread stopped".to_string());
        }
        let res = reply_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|e| format!("audio seek timeout: {e}"))?;
        if res.is_err() {
            self.shared.seek_pending.store(false, Ordering::Release);
        }
        res
    }

    pub fn stop(&self) {
        self.shared.paused.store(true, Ordering::Release);
        self.shared.running.store(false, Ordering::Release);
        if let Some(tx) = self.existing_worker_tx() {
            let _ = tx.send(EngineCmd::Stop);
        }
    }

    pub fn is_active(&self) -> bool {
        self.shared.has_track.load(Ordering::Acquire) && !self.is_eof()
    }

    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::Acquire)
    }

    pub fn is_eof(&self) -> bool {
        self.shared.is_eof()
    }

    pub fn position_secs(&self) -> f64 {
        self.shared.position_secs()
    }

    pub fn duration_secs(&self) -> f64 {
        self.shared.duration_secs()
    }

    pub fn take_gapless_transitions(&self) -> Vec<GaplessTransition> {
        self.shared.advance_transitions();
        let Ok(mut done) = self.shared.completed_transitions.lock() else {
            return Vec::new();
        };
        done.drain(..).collect()
    }
}

impl Default for AudioEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.shared.paused.store(true, Ordering::Release);
        self.shared.running.store(false, Ordering::Release);
        if let Ok(mut guard) = self.worker.lock() {
            if let Some(mut worker) = guard.take() {
                let _ = worker.tx.send(EngineCmd::Shutdown);
                if let Some(join) = worker.join.take() {
                    let _ = join.join();
                }
            }
        }
    }
}

#[cfg(windows)]
struct ComGuard(bool);

#[cfg(windows)]
impl ComGuard {
    fn init() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok())
    }
}

#[cfg(windows)]
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// No-op COM guard on non-Windows (Android): there is no COM apartment.
#[cfg(not(windows))]
struct ComGuard;

#[cfg(not(windows))]
impl ComGuard {
    fn init() -> Self {
        Self
    }
}

struct SymphoniaTrack {
    path: PathBuf,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    src_rate: u32,
    time_base: Option<TimeBase>,
    duration_secs: f64,
    replaygain_linear: f32,
    skip_src_frames: usize,
}

impl SymphoniaTrack {
    fn open(path: &Path, start_secs: f64) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("failed to open '{}': {e}", path.display()))?;
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let format_opts = FormatOptions {
            enable_gapless: true,
            ..Default::default()
        };
        let mut probed = symphonia::default::get_probe()
            .format(&hint, mss, &format_opts, &MetadataOptions::default())
            .map_err(|e| format!("unsupported/corrupt audio '{}': {e}", path.display()))?;

        let mut rg = ReplayGainTags::default();
        if let Some(probed_meta) = probed.metadata.get() {
            if let Some(rev) = probed_meta.current() {
                rg.ingest_revision(rev);
            }
        }
        if let Some(rev) = probed.format.metadata().current() {
            rg.ingest_revision(rev);
        }
        let replaygain_linear = rg.linear_gain();

        let track = probed
            .format
            .default_track()
            .filter(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .or_else(|| {
                probed
                    .format
                    .tracks()
                    .iter()
                    .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            })
            .ok_or_else(|| format!("no supported audio track in '{}'", path.display()))?;

        let track_id = track.id;
        let codec_params = track.codec_params.clone();
        let src_rate = codec_params.sample_rate.unwrap_or(44_100);
        let time_base = codec_params.time_base;
        let duration_secs = match (codec_params.n_frames, time_base) {
            (Some(n_frames), Some(tb)) if n_frames > 0 => {
                let t = tb.calc_time(n_frames);
                t.seconds as f64 + t.frac
            }
            _ => match (codec_params.n_frames, codec_params.sample_rate) {
                (Some(n_frames), Some(sr)) if n_frames > 0 && sr > 0 => {
                    n_frames as f64 / sr as f64
                }
                _ => 0.0,
            },
        };

        let decoder = symphonia::default::get_codecs()
            .make(&codec_params, &DecoderOptions::default())
            .map_err(|e| format!("unsupported codec in '{}': {e}", path.display()))?;

        let mut opened = Self {
            path: path.to_path_buf(),
            format: probed.format,
            decoder,
            track_id,
            src_rate,
            time_base,
            duration_secs,
            replaygain_linear,
            skip_src_frames: 0,
        };
        if start_secs > 0.0 {
            let _ = opened.seek_to(start_secs);
        }
        Ok(opened)
    }

    fn seek_to(&mut self, target_secs: f64) -> Result<(), String> {
        let clamped = if self.duration_secs > 0.0 {
            target_secs.clamp(0.0, (self.duration_secs - 0.05).max(0.0))
        } else {
            target_secs.max(0.0)
        };
        let secs = clamped.trunc() as u64;
        let frac = clamped.fract();
        let seeked = self
            .format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time: Time::new(secs, frac),
                    track_id: Some(self.track_id),
                },
            )
            .map_err(|e| format!("seek failed: {e}"))?;
        self.decoder.reset();
        self.skip_src_frames = 0;
        if let Some(tb) = self.time_base {
            let actual_time = tb.calc_time(seeked.actual_ts);
            let actual_secs = actual_time.seconds as f64 + actual_time.frac;
            if clamped > actual_secs && (clamped - actual_secs) < 10.0 {
                self.skip_src_frames =
                    ((clamped - actual_secs) * self.src_rate as f64).round() as usize;
            }
        }
        Ok(())
    }
}

struct SuspendedTrack {
    path: PathBuf,
    pos_secs: f64,
    duration_secs: f64,
}

struct DecodeState {
    stream: Option<cpal::Stream>,
    active_track: Option<SymphoniaTrack>,
    queued_next_path: Option<PathBuf>,
    suspended: Option<SuspendedTrack>,
    resampler: Option<CatmullRomResampler>,
    sample_buf: Option<(SampleBuffer<f32>, SignalSpec)>,
    stereo_scratch: Vec<[f32; 2]>,
    resampled_scratch: Vec<[f32; 2]>,
    pending_out: Vec<[f32; 2]>,
    pending_offset: usize,
    paused_since: Option<Instant>,
    last_hotplug_retry: Option<Instant>,
}

impl DecodeState {
    fn new() -> Self {
        Self {
            stream: None,
            active_track: None,
            queued_next_path: None,
            suspended: None,
            resampler: None,
            sample_buf: None,
            stereo_scratch: Vec::with_capacity(4096),
            resampled_scratch: Vec::with_capacity(4096),
            pending_out: Vec::with_capacity(4096),
            pending_offset: 0,
            paused_since: None,
            last_hotplug_retry: None,
        }
    }

    fn clear_audio_buffers(&mut self) {
        self.pending_out.clear();
        self.pending_offset = 0;
        self.stereo_scratch.clear();
        self.resampled_scratch.clear();
        if let Some(r) = self.resampler.as_mut() {
            r.reset();
        }
    }
}

fn run_decode_thread(shared: Arc<EngineShared>, rx: Receiver<EngineCmd>) {
    let _com = ComGuard::init();
    let mut state = DecodeState::new();

    loop {
        let has_work = state.active_track.is_some()
            && !shared.paused.load(Ordering::Acquire)
            && !shared.decoder_eof.load(Ordering::Acquire);

        let timeout = if has_work {
            Duration::ZERO
        } else if shared.paused.load(Ordering::Acquire)
            && (state.stream.is_some() || state.active_track.is_some())
        {
            PAUSED_POLL_INTERVAL
        } else {
            Duration::from_secs(3600)
        };

        let cmd = if timeout.is_zero() {
            match rx.try_recv() {
                Ok(c) => Some(c),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        } else {
            match rx.recv_timeout(timeout) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        };

        if let Some(cmd) = cmd {
            if !handle_command(&shared, &mut state, cmd) {
                break;
            }
            // Drain any extra queued commands immediately before decoding audio.
            while let Ok(extra) = rx.try_recv() {
                if !handle_command(&shared, &mut state, extra) {
                    drop(state.stream.take());
                    return;
                }
            }
        }

        // Check idle-drop after 30 s paused.
        if shared.paused.load(Ordering::Acquire) {
            let since = state.paused_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= IDLE_DROP_TIMEOUT
                && (state.stream.is_some() || state.active_track.is_some())
            {
                let saved_pos = shared.position_secs();
                if let Some(track) = state.active_track.take() {
                    state.suspended = Some(SuspendedTrack {
                        path: track.path,
                        pos_secs: saved_pos,
                        duration_secs: track.duration_secs,
                    });
                }
                drop(state.stream.take());
                shared.stream_active.store(false, Ordering::Release);
                shared.ring.reset_offline();
                state.clear_audio_buffers();
                if let Ok(mut pending) = shared.pending_transitions.lock() {
                    pending.clear();
                }
            }
            continue;
        }

        // Check device hotplug recovery (gated on stream_gen && !paused && running).
        if shared.device_lost.load(Ordering::Acquire)
            && state.active_track.is_some()
            && shared.running.load(Ordering::Acquire)
            && !shared.paused.load(Ordering::Acquire)
        {
            let can_retry = state
                .last_hotplug_retry
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(250));
            if can_retry {
                shared.device_lost.store(false, Ordering::Release);
                state.last_hotplug_retry = Some(Instant::now());
                let resume_pos = shared.position_secs();
                drop(state.stream.take());
                shared.stream_active.store(false, Ordering::Release);
                shared.ring.reset_offline();
                state.clear_audio_buffers();
                if let Ok(mut pending) = shared.pending_transitions.lock() {
                    pending.clear();
                }
                match open_cpal_output_stream(&shared) {
                    Ok((new_stream, dst_rate)) => {
                        state.stream = Some(new_stream);
                        shared.output_rate.store(dst_rate, Ordering::Release);
                        shared.stream_active.store(true, Ordering::Release);
                        if let Some(track) = state.active_track.as_mut() {
                            let _ = track.seek_to(resume_pos);
                            state.resampler =
                                Some(CatmullRomResampler::new(track.src_rate, dst_rate));
                        }
                        let base = (resume_pos * dst_rate as f64).round() as u64;
                        let consumed = shared.frames_consumed.load(Ordering::Acquire);
                        shared.consumed_at_seek.store(consumed, Ordering::Release);
                        shared.base_frame.store(base, Ordering::Release);
                    }
                    Err(_) => {
                        // Retry on next loop tick until an output device becomes available.
                        shared.device_lost.store(true, Ordering::Release);
                        thread::sleep(Duration::from_millis(250));
                        continue;
                    }
                }
            }
        }

        // Decode and push into SPSC when active.
        if state.active_track.is_some() && !shared.decoder_eof.load(Ordering::Acquire) {
            pump_decode_step(&shared, &mut state);
        }
    }

    drop(state.stream.take());
    shared.stream_active.store(false, Ordering::Release);
}

fn handle_command(
    shared: &Arc<EngineShared>,
    state: &mut DecodeState,
    cmd: EngineCmd,
) -> bool {
    match cmd {
        EngineCmd::Shutdown => return false,
        EngineCmd::Stop => {
            state.paused_since = None;
            state.suspended = None;
            state.queued_next_path = None;
            state.active_track = None;
            drop(state.stream.take());
            shared.stream_active.store(false, Ordering::Release);
            shared.ring.reset_offline();
            state.clear_audio_buffers();
            if let Ok(mut pending) = shared.pending_transitions.lock() {
                pending.clear();
            }
            shared.has_track.store(false, Ordering::Release);
            shared.decoder_eof.store(false, Ordering::Release);
            shared.running.store(false, Ordering::Release);
            shared.paused.store(true, Ordering::Release);
            shared.base_frame.store(0, Ordering::Release);
            shared.duration_bits.store(0.0_f64.to_bits(), Ordering::Release);
            shared
                .replaygain_switch_read_idx
                .store(u64::MAX, Ordering::Release);
            shared.seek_pending.store(false, Ordering::Release);
        }
        EngineCmd::QueueNext { path } => {
            state.queued_next_path = path;
        }
        EngineCmd::SetPaused(paused) => {
            shared.paused.store(paused, Ordering::Release);
            if paused {
                state.paused_since = Some(Instant::now());
            } else {
                state.paused_since = None;
                if state.active_track.is_none() {
                    if let Some(susp) = state.suspended.take() {
                        if let Err(err) = restore_suspended_track(shared, state, susp) {
                            unidtk_api::log(format!("audio: failed to resume idle stream: {err}"));
                        }
                    }
                }
            }
        }
        EngineCmd::OpenTrack {
            path,
            start_secs,
            reply,
        } => {
            let res = open_and_start_track(shared, state, &path, start_secs);
            let _ = reply.send(res);
        }
        EngineCmd::Seek { secs, reply } => {
            let res = perform_seek(shared, state, secs);
            let _ = reply.send(res);
        }
    }
    true
}

fn open_and_start_track(
    shared: &Arc<EngineShared>,
    state: &mut DecodeState,
    path: &Path,
    start_secs: f64,
) -> Result<TrackOpenInfo, String> {
    let track = SymphoniaTrack::open(path, start_secs)?;

    // Ensure a live cpal output stream exists before resetting SPSC timing.
    if state.stream.is_none() {
        let (stream, dst_rate) = open_cpal_output_stream(shared)?;
        state.stream = Some(stream);
        shared.output_rate.store(dst_rate, Ordering::Release);
        shared.stream_active.store(true, Ordering::Release);
    }

    let dst_rate = shared.output_rate.load(Ordering::Acquire).max(1);
    drain_ring_for_track_switch(shared, state, start_secs, dst_rate);

    let info = TrackOpenInfo {
        duration_secs: track.duration_secs,
        sample_rate: track.src_rate,
        replaygain_linear: track.replaygain_linear,
    };

    state.suspended = None;
    state.queued_next_path = None;
    state.paused_since = None;
    state.sample_buf = None;
    state.resampler = Some(CatmullRomResampler::new(track.src_rate, dst_rate));
    state.active_track = Some(track);

    shared
        .replaygain_bits
        .store(info.replaygain_linear.to_bits(), Ordering::Release);
    shared
        .replaygain_switch_read_idx
        .store(u64::MAX, Ordering::Release);
    shared
        .duration_bits
        .store(info.duration_secs.to_bits(), Ordering::Release);
    shared.decoder_eof.store(false, Ordering::Release);
    shared.has_track.store(true, Ordering::Release);
    shared.paused.store(false, Ordering::Release);
    shared.running.store(true, Ordering::Release);
    shared.seek_pending.store(false, Ordering::Release);

    Ok(info)
}

fn restore_suspended_track(
    shared: &Arc<EngineShared>,
    state: &mut DecodeState,
    susp: SuspendedTrack,
) -> Result<(), String> {
    let _ = open_and_start_track(shared, state, &susp.path, susp.pos_secs)?;
    Ok(())
}

fn perform_seek(
    shared: &Arc<EngineShared>,
    state: &mut DecodeState,
    secs: f64,
) -> Result<(), String> {
    if state.active_track.is_none() {
        if let Some(mut susp) = state.suspended.take() {
            let clamped = if susp.duration_secs > 0.0 {
                secs.clamp(0.0, susp.duration_secs)
            } else {
                secs.max(0.0)
            };
            susp.pos_secs = clamped;
            let dst_rate = shared.output_rate.load(Ordering::Acquire).max(1);
            let base = (clamped * dst_rate as f64).round() as u64;
            shared
                .consumed_at_seek
                .store(shared.frames_consumed.load(Ordering::Acquire), Ordering::Release);
            shared.base_frame.store(base, Ordering::Release);
            shared.seek_pending.store(false, Ordering::Release);
            state.suspended = Some(susp);
            return Ok(());
        }
        return Err("no active track to seek".to_string());
    }

    let dst_rate = shared.output_rate.load(Ordering::Acquire).max(1);
    let track = state.active_track.as_mut().expect("checked is_some");
    let clamped = if track.duration_secs > 0.0 {
        secs.clamp(0.0, track.duration_secs)
    } else {
        secs.max(0.0)
    };
    track.seek_to(clamped)?;

    drain_ring_for_track_switch(shared, state, clamped, dst_rate);
    if let Some(r) = state.resampler.as_mut() {
        r.reset();
    }
    shared.decoder_eof.store(false, Ordering::Release);
    shared
        .replaygain_switch_read_idx
        .store(u64::MAX, Ordering::Release);
    shared.seek_pending.store(false, Ordering::Release);
    Ok(())
}

/// Synchronize with the live `cpal` callback using `seek_gen` so pre-seek audio
/// is atomically drained by the consumer without producer/consumer index races.
fn drain_ring_for_track_switch(
    shared: &Arc<EngineShared>,
    state: &mut DecodeState,
    target_secs: f64,
    dst_rate: u32,
) {
    state.clear_audio_buffers();
    if let Ok(mut pending) = shared.pending_transitions.lock() {
        pending.clear();
    }

    let target_gen = shared.target_seek_gen.fetch_add(1, Ordering::AcqRel) + 1;
    let mut drained = false;
    if state.stream.is_some() && !shared.device_lost.load(Ordering::Acquire) {
        let start = Instant::now();
        while start.elapsed() < SEEK_DRAIN_WAIT_MAX {
            if shared.cb_seek_gen.load(Ordering::Acquire) == target_gen {
                drained = true;
                break;
            }
            if shared.device_lost.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    if !drained {
        // Callback is stalled/paused-at-driver or offline: drop stream cleanly so
        // no consumer callback is alive before resetting indices offline.
        drop(state.stream.take());
        shared.stream_active.store(false, Ordering::Release);
        shared.ring.reset_offline();
        shared.cb_seek_gen.store(target_gen, Ordering::Release);
        let consumed = shared.frames_consumed.load(Ordering::Acquire);
        shared.consumed_at_seek.store(consumed, Ordering::Release);
    }

    let base = (target_secs.max(0.0) * dst_rate.max(1) as f64).round() as u64;
    shared.base_frame.store(base, Ordering::Release);

    if state.stream.is_none() {
        if let Ok((new_stream, actual_rate)) = open_cpal_output_stream(shared) {
            state.stream = Some(new_stream);
            shared.output_rate.store(actual_rate, Ordering::Release);
            shared.stream_active.store(true, Ordering::Release);
            let actual_base = (target_secs.max(0.0) * actual_rate.max(1) as f64).round() as u64;
            shared.base_frame.store(actual_base, Ordering::Release);
        }
    }
}

fn pump_decode_step(shared: &Arc<EngineShared>, state: &mut DecodeState) {
    // 1. Flush any previously decoded/resampled frames left over from when the ring was full.
    if state.pending_offset < state.pending_out.len() {
        let slice = &state.pending_out[state.pending_offset..];
        let pushed = shared.ring.push_frames(slice);
        state.pending_offset += pushed;
        if state.pending_offset < state.pending_out.len() {
            thread::sleep(DECODE_CHUNK_SLEEP);
            return;
        }
        state.pending_out.clear();
        state.pending_offset = 0;
    }

    // Wait if ring is already comfortably filled (> 75% full).
    if shared.ring.write_available() < RING_FRAMES / 4 {
        thread::sleep(DECODE_CHUNK_SLEEP);
        return;
    }

    let Some(track) = state.active_track.as_mut() else {
        return;
    };

    let decoded_channels = match track.format.next_packet() {
        Ok(packet) => {
            if packet.track_id() != track.track_id {
                return;
            }
            match track.decoder.decode(&packet) {
                Ok(decoded) => {
                    let spec = *decoded.spec();
                    let capacity = decoded.capacity() as u64;
                    let need_alloc = match state.sample_buf.as_ref() {
                        Some((buf, prev_spec)) => {
                            *prev_spec != spec
                                || buf.capacity() < decoded.frames() * spec.channels.count()
                        }
                        None => true,
                    };
                    if need_alloc {
                        state.sample_buf = Some((SampleBuffer::<f32>::new(capacity, spec), spec));
                    }
                    if let Some((sample_buf, _)) = state.sample_buf.as_mut() {
                        sample_buf.copy_interleaved_ref(decoded);
                        Some(spec.channels.count().max(1))
                    } else {
                        None
                    }
                }
                Err(SymphoniaError::IoError(_)) | Err(SymphoniaError::DecodeError(_)) => {
                    // Skip corrupt packet and continue decoding subsequent frames.
                    return;
                }
                Err(SymphoniaError::ResetRequired) => {
                    track.decoder.reset();
                    return;
                }
                Err(_) => {
                    finish_or_advance_track(shared, state);
                    return;
                }
            }
        }
        Err(SymphoniaError::IoError(ref err)) if err.kind() == ErrorKind::UnexpectedEof => {
            finish_or_advance_track(shared, state);
            return;
        }
        Err(SymphoniaError::ResetRequired) => {
            if let Some(t) = state.active_track.as_mut() {
                t.decoder.reset();
            }
            return;
        }
        Err(_) => {
            finish_or_advance_track(shared, state);
            return;
        }
    };
    if let Some(src_channels) = decoded_channels {
        push_decoded_buffer(shared, state, src_channels);
    }
}

fn push_decoded_buffer(
    shared: &Arc<EngineShared>,
    state: &mut DecodeState,
    src_channels: usize,
) {
    let Some((sample_buf, _)) = state.sample_buf.as_ref() else {
        return;
    };
    let mut raw_samples = sample_buf.samples();

    if let Some(track) = state.active_track.as_mut() {
        if track.skip_src_frames > 0 {
            let total_frames = raw_samples.len() / src_channels;
            let to_skip = track.skip_src_frames.min(total_frames);
            track.skip_src_frames -= to_skip;
            raw_samples = &raw_samples[to_skip * src_channels..];
        }
    }
    if raw_samples.is_empty() {
        return;
    }

    mix_interleaved_to_stereo(raw_samples, src_channels, &mut state.stereo_scratch);

    // Android: feed the visualizer from the decoded PCM (no WASAPI loopback there).
    // Mix to mono and push into the spectrum tap; the audio.rs capture loop
    // drains it into the FFT ring.
    #[cfg(not(windows))]
    {
        if let Some(track) = state.active_track.as_ref() {
            let mono: Vec<f32> = if src_channels <= 1 {
                raw_samples.to_vec()
            } else {
                raw_samples
                    .chunks_exact(src_channels)
                    .map(|frame| {
                        frame.iter().sum::<f32>() / src_channels as f32
                    })
                    .collect()
            };
            if !mono.is_empty() {
                crate::audio::push_spectrum_samples(&mono, track.src_rate);
            }
        }
    }

    state.resampled_scratch.clear();
    if let Some(resampler) = state.resampler.as_mut() {
        resampler.push_block(&state.stereo_scratch, &mut state.resampled_scratch);
    } else {
        state.resampled_scratch.extend_from_slice(&state.stereo_scratch);
    }

    if state.resampled_scratch.is_empty() {
        return;
    }
    let pushed = shared.ring.push_frames(&state.resampled_scratch);
    if pushed < state.resampled_scratch.len() {
        state.pending_out.clear();
        state
            .pending_out
            .extend_from_slice(&state.resampled_scratch[pushed..]);
        state.pending_offset = 0;
    }
}

fn finish_or_advance_track(shared: &Arc<EngineShared>, state: &mut DecodeState) {
    // Flush resampler tail before ending or transitioning gaplessly.
    if let Some(resampler) = state.resampler.as_mut() {
        state.resampled_scratch.clear();
        resampler.flush(&mut state.resampled_scratch);
        if !state.resampled_scratch.is_empty() {
            let pushed = shared.ring.push_frames(&state.resampled_scratch);
            if pushed < state.resampled_scratch.len() {
                state.pending_out.clear();
                state
                    .pending_out
                    .extend_from_slice(&state.resampled_scratch[pushed..]);
                state.pending_offset = 0;
                // Let pump_decode_step drain pending_out before switching tracks / raising EOF.
                if let Some(next_path) = state.queued_next_path.take() {
                    if !try_gapless_switch(shared, state, next_path) {
                        shared.decoder_eof.store(true, Ordering::Release);
                    }
                    return;
                }
                shared.decoder_eof.store(true, Ordering::Release);
                return;
            }
        }
    }

    if let Some(next_path) = state.queued_next_path.take() {
        if try_gapless_switch(shared, state, next_path) {
            return;
        }
    }
    shared.decoder_eof.store(true, Ordering::Release);
}

fn try_gapless_switch(
    shared: &Arc<EngineShared>,
    state: &mut DecodeState,
    next_path: PathBuf,
) -> bool {
    let Ok(next_track) = SymphoniaTrack::open(&next_path, 0.0) else {
        return false;
    };
    let switch_idx = shared.ring.write_position()
        + (state.pending_out.len().saturating_sub(state.pending_offset)) as u64;
    let dst_rate = shared.output_rate.load(Ordering::Acquire).max(1);
    let next_rg = next_track.replaygain_linear;
    let next_dur = next_track.duration_secs;

    if state
        .active_track
        .as_ref()
        .is_none_or(|prev| prev.src_rate != next_track.src_rate)
    {
        state.resampler = Some(CatmullRomResampler::new(next_track.src_rate, dst_rate));
    }
    state.sample_buf = None;
    state.active_track = Some(next_track);

    shared
        .next_replaygain_bits
        .store(next_rg.to_bits(), Ordering::Release);
    shared
        .replaygain_switch_read_idx
        .store(switch_idx, Ordering::Release);
    if let Ok(mut pending) = shared.pending_transitions.lock() {
        pending.push_back(PendingTransition {
            switch_write_idx: switch_idx,
            path: next_path,
            duration_secs: next_dur,
        });
    }
    shared.decoder_eof.store(false, Ordering::Release);
    true
}

fn open_cpal_output_stream(shared: &Arc<EngineShared>) -> Result<(cpal::Stream, u32), String> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| "no default audio output device".to_string())?;
    let supported = device
        .default_output_config()
        .map_err(|e| format!("failed to query default output config: {e}"))?;
    let sample_rate = supported.sample_rate();
    let channels = (supported.channels() as usize).max(1);
    let sample_format = supported.sample_format();
    let config = supported.config();

    let my_gen = shared.stream_gen.fetch_add(1, Ordering::AcqRel) + 1;
    let stream = match sample_format {
        cpal::SampleFormat::F32 => build_typed_stream::<f32>(&device, &config, channels, shared, my_gen)?,
        cpal::SampleFormat::I16 => build_typed_stream::<i16>(&device, &config, channels, shared, my_gen)?,
        cpal::SampleFormat::U16 => build_typed_stream::<u16>(&device, &config, channels, shared, my_gen)?,
        cpal::SampleFormat::I32 => build_typed_stream::<i32>(&device, &config, channels, shared, my_gen)?,
        cpal::SampleFormat::I24 => {
            build_typed_stream::<cpal::I24>(&device, &config, channels, shared, my_gen)?
        }
        cpal::SampleFormat::F64 => build_typed_stream::<f64>(&device, &config, channels, shared, my_gen)?,
        _ => build_typed_stream::<f32>(&device, &config, channels, shared, my_gen)?,
    };

    stream
        .play()
        .map_err(|e| format!("failed to start audio output stream: {e}"))?;
    Ok((stream, sample_rate))
}

fn build_typed_stream<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    channels: usize,
    shared: &Arc<EngineShared>,
    my_gen: u64,
) -> Result<cpal::Stream, String>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    let cb_shared = Arc::clone(shared);
    let err_shared = Arc::clone(shared);
    let mut local_cb_gen = cb_shared.cb_seek_gen.load(Ordering::Acquire);

    device
        .build_output_stream(
            config,
            move |data: &mut [T], _| {
                let target_gen = cb_shared.target_seek_gen.load(Ordering::Acquire);
                if local_cb_gen != target_gen {
                    cb_shared.ring.drain_consumer();
                    let consumed = cb_shared.frames_consumed.load(Ordering::Relaxed);
                    cb_shared.consumed_at_seek.store(consumed, Ordering::Release);
                    local_cb_gen = target_gen;
                    cb_shared.cb_seek_gen.store(target_gen, Ordering::Release);
                    for s in data.iter_mut() {
                        *s = T::EQUILIBRIUM;
                    }
                    return;
                }

                if cb_shared.paused.load(Ordering::Acquire) {
                    for s in data.iter_mut() {
                        *s = T::EQUILIBRIUM;
                    }
                    return;
                }

                let muted = cb_shared.mute.load(Ordering::Acquire);
                let vol = (f32::from_bits(cb_shared.volume_bits.load(Ordering::Acquire)) / 100.0)
                    .clamp(0.0, 1.0);
                let mut rg = f32::from_bits(cb_shared.replaygain_bits.load(Ordering::Acquire));
                let mut switch_idx = cb_shared.replaygain_switch_read_idx.load(Ordering::Acquire);

                let mut consumed_now = 0_u64;
                for frame_out in data.chunks_mut(channels) {
                    let cur_read = cb_shared.ring.read_position();
                    if switch_idx != u64::MAX && cur_read >= switch_idx {
                        rg = f32::from_bits(cb_shared.next_replaygain_bits.load(Ordering::Acquire));
                        cb_shared
                            .replaygain_bits
                            .store(rg.to_bits(), Ordering::Release);
                        cb_shared
                            .replaygain_switch_read_idx
                            .store(u64::MAX, Ordering::Release);
                        switch_idx = u64::MAX;
                    }

                    if let Some([l, r]) = cb_shared.ring.try_pop_frame() {
                        consumed_now += 1;
                        if muted || vol <= 0.0 {
                            for s in frame_out.iter_mut() {
                                *s = T::EQUILIBRIUM;
                            }
                        } else {
                            let gain = vol * rg;
                            let out_l = soft_clamp(l * gain);
                            let out_r = soft_clamp(r * gain);
                            if channels == 1 {
                                frame_out[0] = T::from_sample(soft_clamp(0.5 * (out_l + out_r)));
                            } else {
                                frame_out[0] = T::from_sample(out_l);
                                frame_out[1] = T::from_sample(out_r);
                                for extra in frame_out[2..].iter_mut() {
                                    *extra = T::EQUILIBRIUM;
                                }
                            }
                        }
                    } else {
                        for s in frame_out.iter_mut() {
                            *s = T::EQUILIBRIUM;
                        }
                    }
                }
                if consumed_now > 0 {
                    cb_shared
                        .frames_consumed
                        .fetch_add(consumed_now, Ordering::Release);
                }
            },
            move |_err| {
                if err_shared.stream_gen.load(Ordering::Acquire) == my_gen {
                    err_shared.device_lost.store(true, Ordering::Release);
                }
            },
            None,
        )
        .map_err(|e| format!("build_output_stream failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spsc_wrap_around_preserves_exact_samples() {
        let ring = SpscRing::new();
        assert_eq!(ring.capacity_frames(), RING_FRAMES);
        assert!(ring.is_empty());

        let total = RING_FRAMES * 3 + 517;
        let mut produced = 0usize;
        let mut consumed = 0usize;
        let mut out = [[0.0_f32; 2]; 257];

        while consumed < total {
            let chunk = (total - produced).min(313);
            if chunk > 0 && ring.write_available() >= chunk {
                let batch: Vec<[f32; 2]> = (produced..produced + chunk)
                    .map(|i| [i as f32, -(i as f32)])
                    .collect();
                let n = ring.push_frames(&batch);
                produced += n;
            }
            let popped = ring.pop_frames(&mut out);
            for frame in &out[..popped] {
                assert_eq!(frame[0], consumed as f32);
                assert_eq!(frame[1], -(consumed as f32));
                consumed += 1;
            }
        }
        assert!(ring.is_empty());
        assert_eq!(ring.read_position(), total as u64);
        assert_eq!(ring.write_position(), total as u64);
    }

    #[test]
    fn spsc_seek_gen_drain_discards_stale_frames() {
        let shared = EngineShared::new();
        let stale: Vec<[f32; 2]> = (0..1024).map(|i| [i as f32, 1.0]).collect();
        assert_eq!(shared.ring.push_frames(&stale), 1024);

        shared.target_seek_gen.fetch_add(1, Ordering::AcqRel);
        assert_ne!(
            shared.cb_seek_gen.load(Ordering::Acquire),
            shared.target_seek_gen.load(Ordering::Acquire)
        );

        // Simulate cpal consumer detecting seek_gen mismatch.
        shared.ring.drain_consumer();
        let new_gen = shared.target_seek_gen.load(Ordering::Acquire);
        shared.cb_seek_gen.store(new_gen, Ordering::Release);

        assert!(shared.ring.is_empty());
        assert_eq!(shared.ring.write_available(), RING_FRAMES);
    }

    #[test]
    fn catmull_rom_continuous_across_packet_seams() {
        let mut full = Vec::new();
        let mut whole_resampler = CatmullRomResampler::new(44_100, 48_000);
        let signal: Vec<[f32; 2]> = (0..2000)
            .map(|i| {
                let phase = 2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 44_100.0;
                [phase.sin(), phase.cos()]
            })
            .collect();
        whole_resampler.push_block(&signal, &mut full);
        whole_resampler.flush(&mut full);

        let mut chunked = Vec::new();
        let mut seam_resampler = CatmullRomResampler::new(44_100, 48_000);
        for chunk in signal.chunks(113) {
            seam_resampler.push_block(chunk, &mut chunked);
        }
        seam_resampler.flush(&mut chunked);

        assert_eq!(full.len(), chunked.len());
        for (a, b) in full.iter().zip(chunked.iter()) {
            assert!((a[0] - b[0]).abs() < 1e-6);
            assert!((a[1] - b[1]).abs() < 1e-6);
        }
    }

    #[test]
    fn downsample_96k_to_48k_enables_butterworth_lowpass_and_attenuates_highs() {
        let mut resampler = CatmullRomResampler::new(96_000, 48_000);
        assert!(resampler.lowpass.is_some());

        // High-frequency tone near 40 kHz (above 48 kHz Nyquist of 24 kHz).
        let input: Vec<[f32; 2]> = (0..4096)
            .map(|i| {
                let s = (2.0 * std::f32::consts::PI * 40_000.0 * (i as f32) / 96_000.0).sin();
                [s, s]
            })
            .collect();
        let mut out = Vec::new();
        resampler.push_block(&input, &mut out);
        assert!(!out.is_empty());

        // Steady-state amplitude after filter settling should be strongly attenuated (< 0.15).
        let peak = out[out.len() / 2..]
            .iter()
            .map(|f| f[0].abs())
            .fold(0.0_f32, f32::max);
        assert!(peak < 0.15, "expected >16dB attenuation at 40kHz, got peak={peak}");
    }

    #[test]
    fn eof_requires_both_decoder_eof_and_empty_ring() {
        let shared = EngineShared::new();
        shared.has_track.store(true, Ordering::Release);
        assert_eq!(shared.ring.push_frames(&[[0.5, -0.5]; 4]), 4);

        shared.decoder_eof.store(true, Ordering::Release);
        assert!(!shared.is_eof(), "must not report EOF while ring still holds frames");

        let mut tmp = [[0.0; 2]; 4];
        assert_eq!(shared.ring.pop_frames(&mut tmp), 4);
        assert!(shared.is_eof(), "must report EOF once decoder_eof && ring_empty");
    }

    #[test]
    fn replaygain_tag_parsing_prefers_album_and_clamps_peak() {
        assert_eq!(parse_gain_db_str("-6.00 dB"), Some(-6.0));
        assert_eq!(parse_gain_db_str("+2.5db"), Some(2.5));

        let mut tags = ReplayGainTags {
            album_gain_db: Some(6.0),
            album_peak: Some(0.95),
            track_gain_db: Some(-3.0),
            track_peak: Some(0.5),
        };
        // +6 dB (~1.995x) * 0.95 peak > 1.0, so linear gain must clamp to 1 / 0.95.
        let linear = tags.linear_gain();
        assert!((linear - (1.0 / 0.95)).abs() < 1e-4);

        tags.album_gain_db = None;
        let track_linear = tags.linear_gain();
        assert!((track_linear - 10.0_f32.powf(-3.0 / 20.0)).abs() < 1e-5);
    }
}
