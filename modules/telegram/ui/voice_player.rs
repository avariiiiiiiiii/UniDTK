//! Inline voice notes and video notes: the TDLib waveform decoder, the playback-speed cycle,
//! the pure-Rust Ogg Opus → WAV decoder for Telegram `.oga` voice messages, and the one clip
//! an open message may hold.
//!
//! It draws nothing (the view paints the bars and circle overlays from shared `Theme`/`Look`
//! tokens, `r[theme.tokens-only]`) and runs Ogg Opus decoding on a background worker thread so
//! the UI thread never blocks (`r[kernel.no-blocking-main-thread]`).
//!
//! # Why in-process Ogg Opus decoding exists (`.oga`/Opus on Windows)
//!
//! [`rune::Player::audio`] decodes through Media Foundation on Windows (`core/rune/rune-media-av/
//! src/video/windows/mf.rs`). The optional Store *Web Media Extensions* package is MSIX-packaged
//! and its `FFmpegInteropByteStreamHandler` is not visible to unpackaged Win32 desktop processes,
//! so `IMFSourceReader` cannot open Telegram `.oga` voice notes out of the box. Decoding Ogg Opus
//! in-process with `opus-decoder` (pure safe Rust, zero C/FFI, works identically on Windows and
//! Android) produces a standard 48 kHz PCM `RIFF/WAVE` temp file in a few milliseconds that
//! `rune::Player::audio` plays natively with full seek, pause, mute, and `1×/1.5×/2×` speed
//! support — zero external codecs or `ffmpeg.exe` required. If an Ogg file carries a non-Opus
//! stream (e.g., Vorbis), the optional `ffmpeg` fallback is still attempted once.
//!
//! # One clip at a time
//!
//! The widget keeps a single `Option<InlineMedia>`: starting another voice note or circle while
//! the old handle is alive drops it, and `Drop` pauses that clip and removes any temporary
//! file. Switching chats or closing the panel therefore stops playback with no bookkeeping in
//! the view.

use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rune::{MediaStream, Player, PlayerState};
use rusty_opus::OpusDecoder;

/// Bars the inline voice row renders by default: 28 fits the row beside the timer at panel
/// width without turning the bars into a texture.
pub(crate) const WAVE_BARS: usize = 28;

/// Lowest bar height, so a silent sample still reads as a bar instead of a hole.
const BAR_FLOOR: f32 = 0.12;
/// Full-scale bar height.
const BAR_CEIL: f32 = 1.0;
/// TDLib packs one waveform sample into five bits.
const SAMPLE_BITS: usize = 5;
/// The five-bit sample mask.
const SAMPLE_MASK: u32 = 0x1f;
/// Highest sample value, and so the divisor that maps a sample onto [`BAR_FLOOR`]..=[`BAR_CEIL`].
const SAMPLE_MAX: f32 = 31.0;
/// Bounds the decode: TDLib sends at most ~100 samples, anything longer is noise.
const MAX_SAMPLES: usize = 4096;

/// A clip still loading after this long is treated as unplayable, like the media popup does.
const OPEN_LIMIT: Duration = Duration::from_secs(15);
/// The background transcode's own budget for a clip that lasts seconds.
const TRANSCODE_LIMIT: Duration = Duration::from_secs(25);
/// Extra slack before a worker that never reported back is written off.
const TRANSCODE_SLACK: Duration = Duration::from_secs(5);
/// A 44-byte WAV header is the least a successful transcode can leave behind.
const WAV_HEADER_BYTES: u64 = 44;

/// Wake cadence while the clip sounds (~14 Hz, so the progress bar moves smoothly) and while it
/// is still loading/decoding (~25 Hz, so in-process `.oga` decode hands off imperceptibly);
/// `None` otherwise (`r[shell.wake-schedule]`).
const WAKE_PLAYING: f64 = 1.0 / 14.0;
const WAKE_LOADING: f64 = 1.0 / 25.0;

/// `CREATE_NO_WINDOW`: the transcode never flashes a console.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

// ---------------------------------------------------------------------------------------------
// TDLib waveform
// ---------------------------------------------------------------------------------------------

/// Decodes `voice_note.waveform`/`video_note.waveform` into ready-to-paint bar heights.
///
/// TDLib sends base64 of the packed waveform: unsigned five-bit samples, least significant bits
/// first across the bytes (`bit_offset = index * 5`, low byte at `bit_offset / 8`, shifted by
/// `bit_offset % 8`, masked with `0x1f`). The sample count follows from the payload length, so a
/// payload that ends mid-byte contributes its padding sample as a low bar rather than an error.
///
/// The result always has exactly `target_bars` entries (at least one), each in
/// `BAR_FLOOR..=BAR_CEIL`: longer payloads are max-pooled so a loud moment in a bucket survives
/// the squeeze, shorter ones are interpolated, and a missing or malformed payload falls back to
/// a deterministic silhouette instead of an empty row.
pub(crate) fn decode_waveform(raw_b64: Option<&str>, target_bars: usize) -> Vec<f32> {
    let bars = target_bars.clamp(1, MAX_SAMPLES);
    let levels = raw_b64
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .and_then(decode_base64)
        .map(|bytes| unpack_five_bit(&bytes))
        .filter(|levels| !levels.is_empty())
        .map_or_else(|| fallback_levels(bars), |levels| resample(&levels, bars));
    levels.into_iter().map(normalize).collect()
}

/// Standard base64 (URL-safe accepted, whitespace ignored) to bytes; `None` on a foreign byte.
fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3 + 3);
    let mut acc = 0u32;
    let mut bits = 0u32;
    let mut digits = 0usize;
    for &byte in text.as_bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            break;
        }
        acc = (acc << 6) | u32::from(base64_digit(byte)?);
        bits += 6;
        digits += 1;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1u32 << bits) - 1;
        }
    }
    // One leftover character carries six bits and cannot close a byte, so the text is truncated.
    if digits % 4 == 1 {
        return None;
    }
    Some(out)
}

fn base64_digit(byte: u8) -> Option<u8> {
    Some(match byte {
        b'A'..=b'Z' => byte - b'A',
        b'a'..=b'z' => byte - b'a' + 26,
        b'0'..=b'9' => byte - b'0' + 52,
        b'+' | b'-' => 62,
        b'/' | b'_' => 63,
        _ => return None,
    })
}

/// Unpacks the five-bit little-endian sample stream.
fn unpack_five_bit(bytes: &[u8]) -> Vec<f32> {
    let samples = (bytes.len() * 8 / SAMPLE_BITS).min(MAX_SAMPLES);
    let mut levels = Vec::with_capacity(samples);
    for index in 0..samples {
        let bit = index * SAMPLE_BITS;
        let byte = bit / 8;
        let shift = (bit % 8) as u32;
        let low = u32::from(bytes[byte]);
        // The last sample may straddle the end of the payload; its missing high bits are zero.
        let high = bytes.get(byte + 1).copied().map_or(0, u32::from);
        let sample = ((low | (high << 8)) >> shift) & SAMPLE_MASK;
        levels.push(sample as f32);
    }
    levels
}

/// Fits `levels` onto exactly `bars` entries: max-pooled when shrinking, interpolated when
/// growing, unchanged when the counts already match.
fn resample(levels: &[f32], bars: usize) -> Vec<f32> {
    let count = levels.len();
    if count == bars {
        return levels.to_vec();
    }
    let mut out = Vec::with_capacity(bars);
    if count > bars {
        for index in 0..bars {
            let start = index * count / bars;
            let end = ((index + 1) * count).div_ceil(bars).min(count);
            let end = end.max(start + 1).min(count);
            let mut peak = levels[start];
            for &level in &levels[start + 1..end] {
                peak = peak.max(level);
            }
            out.push(peak);
        }
    } else {
        let span = (count - 1) as f32;
        for index in 0..bars {
            let position = if bars == 1 {
                0.0
            } else {
                index as f32 * span / (bars - 1) as f32
            };
            let low = position.floor() as usize;
            let high = (low + 1).min(count - 1);
            let blend = position - low as f32;
            out.push(levels[low] * (1.0 - blend) + levels[high] * blend);
        }
    }
    out
}

/// A stable silhouette for a voice note that arrives without a waveform: two incommensurate
/// waves keep it irregular to the eye while staying identical between frames and runs.
fn fallback_levels(bars: usize) -> Vec<f32> {
    (0..bars)
        .map(|index| {
            let x = index as f32;
            let shape = (x * 0.62 + 0.4).sin().abs() * 0.55 + (x * 0.23 + 1.7).sin().abs() * 0.25;
            1.0 + shape * (SAMPLE_MAX - 1.0)
        })
        .collect()
}

/// Maps one five-bit sample onto a paint height; the floor keeps quiet syllables visible.
fn normalize(level: f32) -> f32 {
    let ratio = (level / SAMPLE_MAX).clamp(0.0, 1.0);
    BAR_FLOOR + (BAR_CEIL - BAR_FLOOR) * ratio
}

// ---------------------------------------------------------------------------------------------
// Playback speed
// ---------------------------------------------------------------------------------------------

/// The three speeds a voice note or circle cycles through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Speed {
    X1,
    X15,
    X2,
}

impl Speed {
    /// The next speed in the `1× → 1.5× → 2× → 1×` cycle.
    pub(crate) fn next(self) -> Self {
        match self {
            Self::X1 => Self::X15,
            Self::X15 => Self::X2,
            Self::X2 => Self::X1,
        }
    }

    /// The multiplier handed to [`Player::set_rate`].
    pub(crate) fn factor(self) -> f64 {
        match self {
            Self::X1 => 1.0,
            Self::X15 => 1.5,
            Self::X2 => 2.0,
        }
    }

    /// The label on the speed chip.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::X1 => "1×",
            Self::X15 => "1.5×",
            Self::X2 => "2×",
        }
    }
}

/// Which inline media a row holds, because a voice note and a circle render differently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InlineKind {
    Voice,
    VideoNote,
}

/// Result of the background Ogg decode worker: either in-memory WAV bytes (pure-Rust Opus,
/// zero temp files) or a temporary WAV path (optional `ffmpeg` fallback for non-Opus Ogg).
enum DecodedAudio {
    WavBytes(Arc<[u8]>),
    TempFile(PathBuf),
}

/// A running fallback decode: the worker's slot, its cancel flag and when it started.
struct Fallback {
    slot: Arc<Mutex<Option<Result<DecodedAudio, ()>>>>,
    stop: Arc<AtomicBool>,
    started: Instant,
}

impl Fallback {
    /// Tells the worker to throw its output away instead of handing it over.
    fn cancel(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The single inline clip the widget holds: a voice note or a video note (circle).
pub(crate) struct InlineMedia {
    message_id: String,
    kind: InlineKind,
    clip: Option<Player>,
    want_play: bool,
    speed: Speed,
    muted: bool,
    opened: Instant,
    timed_out: bool,
    fallback_duration: f64,
    /// The trusted path the caller resolved, kept for the Ogg Opus decode / fallback.
    source: PathBuf,
    /// Temporary PCM WAV file produced from Ogg Opus, removed on drop.
    temp_wav: Option<PathBuf>,
    /// Whether the decode fallback has already been tried, so it runs at most once.
    retried: bool,
    /// Set once nothing can play the clip, so the row shows its error instead of a spinner.
    unplayable: bool,
    fallback: Option<Fallback>,
}

impl InlineMedia {
    /// Starts an inline voice note (`Player::audio`, so nothing is drawn by the player).
    ///
    /// `path` comes from the widget's own trusted-path check; this module never resolves or
    /// re-validates paths and never accepts a URL.
    pub(crate) fn start_voice(
        message_id: String,
        path: &Path,
        fallback_duration: f64,
    ) -> Result<Self, String> {
        Self::start(message_id, InlineKind::Voice, path, fallback_duration)
    }

    /// Starts an inline video note (circle): a muted-by-default video player, unmuted here so
    /// the row's mute control has something to toggle.
    pub(crate) fn start_video_note(
        message_id: String,
        path: &Path,
        fallback_duration: f64,
    ) -> Result<Self, String> {
        Self::start(message_id, InlineKind::VideoNote, path, fallback_duration)
    }

    fn start(
        message_id: String,
        kind: InlineKind,
        path: &Path,
        fallback_duration: f64,
    ) -> Result<Self, String> {
        if !path.is_file() {
            return Err("Медиафайл недоступен. Попробуйте загрузить его заново".into());
        }
        let fallback_duration = if fallback_duration.is_finite() {
            fallback_duration.max(0.0)
        } else {
            0.0
        };
        // On Windows, unpackaged desktop Media Foundation cannot open `.oga`/Opus streams directly;
        // decode Ogg Opus in-process on a background thread right away so playback starts cleanly
        // in milliseconds without a wasted Media Foundation error roundtrip.
        if cfg!(windows) && kind == InlineKind::Voice && ogg_family(path) {
            if let Some(fallback) = spawn_transcode(path.to_path_buf()) {
                return Ok(Self {
                    message_id,
                    kind,
                    clip: None,
                    want_play: true,
                    speed: Speed::X1,
                    muted: false,
                    opened: Instant::now(),
                    timed_out: false,
                    fallback_duration,
                    source: path.to_path_buf(),
                    temp_wav: None,
                    retried: true,
                    unplayable: false,
                    fallback: Some(fallback),
                });
            }
        }
        let clip = open(kind, path);
        clip.set_muted(false);
        clip.play();
        Ok(Self {
            message_id,
            kind,
            clip: Some(clip),
            want_play: true,
            speed: Speed::X1,
            muted: false,
            opened: Instant::now(),
            timed_out: false,
            fallback_duration,
            source: path.to_path_buf(),
            temp_wav: None,
            retried: false,
            unplayable: false,
            fallback: None,
        })
    }

    /// Whether this handle belongs to `message_id`; the widget reuses its row while true.
    pub(crate) fn is_message(&self, message_id: &str) -> bool {
        self.message_id == message_id
    }

    /// The message this clip belongs to, so the view can match the handle to its row.
    pub(crate) fn message_id(&self) -> &str {
        &self.message_id
    }

    pub(crate) fn kind(&self) -> InlineKind {
        self.kind
    }

    /// The clip itself, for `El::video(player, SurfaceFit::Fill)` on a circle.
    pub(crate) fn player(&self) -> Option<&Player> {
        self.clip.as_ref()
    }

    /// Plays, pauses, and restarts a finished clip from its beginning.
    pub(crate) fn toggle_play(&mut self) {
        self.collect_fallback();
        let Some(clip) = &self.clip else {
            self.want_play = !self.want_play;
            return;
        };
        match clip.state() {
            PlayerState::Playing => {
                self.want_play = false;
                clip.pause();
            }
            PlayerState::Ended => {
                self.want_play = true;
                clip.seek(0.0);
                clip.play();
            }
            _ => {
                self.want_play = true;
                clip.play();
            }
        }
    }

    pub(crate) fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        if let Some(clip) = &self.clip {
            clip.set_muted(self.muted);
        }
    }

    /// Advances the speed cycle and applies it to the clip; returns the new speed.
    pub(crate) fn cycle_speed(&mut self) -> Speed {
        self.speed = self.speed.next();
        // `set_rate` takes `f32` and clamps to 0.01x..=64x itself.
        if let Some(clip) = &self.clip {
            clip.set_rate(self.speed.factor() as f32);
        }
        self.speed
    }

    /// Seeks to `frac` of the clip; a drag on the row's progress track is the only caller.
    pub(crate) fn seek_fraction(&self, frac: f32) {
        if !frac.is_finite() {
            return;
        }
        let duration = self.duration();
        if duration <= 0.0 {
            return;
        }
        if let Some(clip) = &self.clip {
            clip.seek(f64::from(frac.clamp(0.0, 1.0)) * duration);
        }
    }

    /// How far the clip has played, `0.0..=1.0`, for the row's progress fill.
    pub(crate) fn progress(&self) -> f32 {
        let duration = self.duration();
        if duration <= 0.0 {
            return 0.0;
        }
        (self.current_time() / duration).clamp(0.0, 1.0) as f32
    }

    pub(crate) fn current_time(&self) -> f64 {
        let Some(clip) = &self.clip else {
            return 0.0;
        };
        let time = clip.time();
        if time.is_finite() && time > 0.0 {
            time
        } else {
            0.0
        }
    }

    /// The clip's own length, or the message's reported duration until it is known.
    pub(crate) fn duration(&self) -> f64 {
        self.clip
            .as_ref()
            .and_then(Player::duration)
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(self.fallback_duration)
    }

    pub(crate) fn is_playing(&self) -> bool {
        self.clip
            .as_ref()
            .is_some_and(|clip| matches!(clip.state(), PlayerState::Playing))
    }

    pub(crate) fn is_loading(&self) -> bool {
        self.fallback.is_some()
            || self
                .clip
                .as_ref()
                .is_some_and(|clip| matches!(clip.state(), PlayerState::Loading))
    }

    pub(crate) fn is_muted(&self) -> bool {
        self.muted
    }

    pub(crate) fn speed(&self) -> Speed {
        self.speed
    }

    /// The row's error text, or `None` while the clip is fine, buffering or decoding.
    ///
    /// The platform message behind [`PlayerState::Failed`] is never shown: it can name a local
    /// account or a path.
    pub(crate) fn error_text(&self) -> Option<&'static str> {
        if self.timed_out {
            return Some("Плеер не открыл файл вовремя");
        }
        if self.unplayable {
            return Some("Не удалось воспроизвести аудиофайл");
        }
        None
    }

    /// When the shell should next draw this row (`r[shell.wake-schedule]`), or `None` when
    /// nothing can change without input.
    pub(crate) fn wake(&self) -> Option<f64> {
        if self.timed_out || self.unplayable {
            return None;
        }
        if self.fallback.is_some() {
            return Some(WAKE_LOADING);
        }
        match self.clip.as_ref().map(Player::state) {
            Some(PlayerState::Playing) => Some(WAKE_PLAYING),
            Some(PlayerState::Loading) => Some(WAKE_LOADING),
            _ => None,
        }
    }

    /// Advances the row: collects a finished decode, starts the one-shot Ogg fallback and
    /// enforces the open timeout. Returns whether a repaint is due.
    pub(crate) fn tick(&mut self) -> bool {
        if self.collect_fallback() {
            return true;
        }
        if !self.retried
            && self
                .clip
                .as_ref()
                .is_some_and(|clip| matches!(clip.state(), PlayerState::Failed(_)))
        {
            self.retried = true;
            if ogg_family(&self.source) && self.start_fallback() {
                return true;
            }
            self.unplayable = true;
            return true;
        }
        if self.retried
            && self.fallback.is_none()
            && !self.unplayable
            && self
                .clip
                .as_ref()
                .is_some_and(|clip| matches!(clip.state(), PlayerState::Failed(_)))
        {
            self.unplayable = true;
            return true;
        }
        if self.fallback_expired() {
            self.unplayable = true;
            return true;
        }
        if !self.timed_out
            && self.opened.elapsed() >= OPEN_LIMIT
            && self
                .clip
                .as_ref()
                .is_some_and(|clip| matches!(clip.state(), PlayerState::Loading))
        {
            self.timed_out = true;
            if let Some(clip) = &self.clip {
                clip.pause();
            }
            return true;
        }
        self.fallback.is_some()
            || self.clip.as_ref().is_some_and(|clip| {
                matches!(clip.state(), PlayerState::Loading | PlayerState::Playing)
            })
    }

    /// Stops the clip without dropping the row, so opening another keeps its scroll position.
    #[allow(dead_code)]
    pub(crate) fn pause(&mut self) {
        self.want_play = false;
        if let Some(clip) = &self.clip {
            clip.pause();
        }
    }

    /// Takes the worker's result once it is ready and swaps the clip over to the temporary file.
    fn collect_fallback(&mut self) -> bool {
        let picked = match &self.fallback {
            Some(fallback) => fallback
                .slot
                .try_lock()
                .ok()
                .and_then(|mut slot| slot.take()),
            None => return false,
        };
        let Some(picked) = picked else {
            return false;
        };
        self.fallback = None;
        match picked {
            Ok(decoded) => {
                self.adopt(decoded);
                true
            }
            Err(()) => {
                self.unplayable = true;
                true
            }
        }
    }

    /// Replaces the clip with one opened on the decoded PCM WAV (in-memory stream or temp file).
    fn adopt(&mut self, decoded: DecodedAudio) {
        let clip = match decoded {
            DecodedAudio::WavBytes(bytes) => {
                Player::audio_stream(MediaStream::from_bytes(bytes, "audio/wav", "wav"))
            }
            DecodedAudio::TempFile(path) => {
                let clip = open(self.kind, &path);
                self.temp_wav = Some(path);
                clip
            }
        };
        clip.set_muted(self.muted);
        clip.set_rate(self.speed.factor() as f32);
        if self.want_play {
            clip.play();
        }
        self.clip = Some(clip);
        self.opened = Instant::now();
    }

    /// Starts the background Ogg Opus → WAV decode worker.
    fn start_fallback(&mut self) -> bool {
        match spawn_transcode(self.source.clone()) {
            Some(fallback) => {
                self.fallback = Some(fallback);
                true
            }
            None => false,
        }
    }

    /// Whether a worker that should have reported back by now is written off.
    fn fallback_expired(&mut self) -> bool {
        let expired = self
            .fallback
            .as_ref()
            .is_some_and(|fallback| fallback.started.elapsed() > TRANSCODE_LIMIT + TRANSCODE_SLACK);
        if expired {
            if let Some(fallback) = self.fallback.take() {
                fallback.cancel();
            }
        }
        expired
    }
}

impl Drop for InlineMedia {
    fn drop(&mut self) {
        // A circle's surface may outlive the row until the next scene commits, so stop the sound
        // here rather than waiting for the last clone of the handle.
        if let Some(clip) = &self.clip {
            clip.pause();
        }
        if let Some(fallback) = self.fallback.take() {
            fallback.cancel();
            // The worker deletes a cancelled output by itself; collect one it already published
            // between the last tick and this drop, so nothing is left in `%TEMP%`.
            let orphan = fallback
                .slot
                .try_lock()
                .ok()
                .and_then(|mut slot| slot.take());
            if let Some(Ok(DecodedAudio::TempFile(path))) = orphan {
                let _ = std::fs::remove_file(path);
            }
        }
        if let Some(path) = self.temp_wav.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Clip opening, pure-Rust Ogg Opus → WAV decode, and optional `ffmpeg` fallback
// ---------------------------------------------------------------------------------------------

/// Opus always decodes internally at 48 kHz (RFC 7845).
const OPUS_SAMPLE_RATE: u32 = 48_000;
/// Maximum Opus packet duration is 120 ms = 5760 samples per channel at 48 kHz (RFC 6716).
const OPUS_MAX_FRAME_SAMPLES: usize = 5760;
/// Cap decoded voice length at 60 minutes per clip so a corrupt file cannot exhaust memory.
const MAX_DECODED_SAMPLES_PER_CH: usize = OPUS_SAMPLE_RATE as usize * 3600;

/// Opens a clip of `kind` on a trusted local path.
fn open(kind: InlineKind, path: &Path) -> Player {
    match kind {
        InlineKind::Voice => Player::audio(path),
        InlineKind::VideoNote => Player::file(path),
    }
}

/// Whether the file extension is in the Ogg/Opus container family.
fn ogg_family(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "ogg" | "oga" | "opus" | "ogx" | "ogv" | "ogm"
            )
        })
}

/// Starts the background decode worker: tries pure-Rust SIMD Ogg Opus → in-memory WAV first
/// (zero external binaries, zero temp files) and falls back to `ffmpeg` only if the Ogg stream
/// uses a non-Opus codec and `ffmpeg` is installed.
fn spawn_transcode(source: PathBuf) -> Option<Fallback> {
    let slot = Arc::new(Mutex::new(None));
    let stop = Arc::new(AtomicBool::new(false));
    let worker_slot = Arc::clone(&slot);
    let worker_stop = Arc::clone(&stop);
    std::thread::Builder::new()
        .name("tg-voice-decode".into())
        .spawn(move || {
            let result = match decode_ogg_opus_file_to_wav_bytes(&source, &worker_stop) {
                Ok(wav) if !worker_stop.load(Ordering::Relaxed) => {
                    Ok(DecodedAudio::WavBytes(Arc::from(wav)))
                }
                _ if !worker_stop.load(Ordering::Relaxed) => {
                    if let Some(ffmpeg) = find_ffmpeg() {
                        let target = temp_wav_path();
                        let ok = run_ffmpeg(&ffmpeg, &source, &target)
                            && !worker_stop.load(Ordering::Relaxed);
                        if ok {
                            Ok(DecodedAudio::TempFile(target))
                        } else {
                            let _ = std::fs::remove_file(&target);
                            Err(())
                        }
                    } else {
                        Err(())
                    }
                }
                _ => Err(()),
            };
            if let Ok(mut slot) = worker_slot.lock() {
                *slot = Some(result);
            }
        })
        .ok()?;
    Some(Fallback {
        slot,
        stop,
        started: Instant::now(),
    })
}

/// Decodes a standard RFC 3533 / RFC 7845 Ogg Opus file into an in-memory 48 kHz 16-bit PCM
/// `RIFF/WAVE` byte buffer.
pub(crate) fn decode_ogg_opus_file_to_wav_bytes(
    source: &Path,
    cancel: &AtomicBool,
) -> Result<Vec<u8>, String> {
    let bytes = std::fs::read(source).map_err(|err| format!("read source: {err}"))?;
    let (channels, pcm) = decode_ogg_opus_bytes(&bytes, cancel)?;
    build_pcm_wav_bytes(channels as u16, OPUS_SAMPLE_RATE, &pcm)
}

/// Parses an in-memory Ogg Opus bitstream into `(channels, interleaved_i16_pcm)` at 48 kHz.
fn decode_ogg_opus_bytes(bytes: &[u8], cancel: &AtomicBool) -> Result<(usize, Vec<i16>), String> {
    let mut cursor = 0usize;
    let mut opus_serial: Option<u32> = None;
    let mut header_stage: u8 = 0; // 0 = awaiting OpusHead, 1 = awaiting OpusTags, 2 = audio
    let mut channels = 1usize;
    let mut pre_skip = 0usize;
    let mut skip_remaining = 0usize;
    let mut gain_scale = 1.0f32;
    let mut decoder: Option<OpusDecoder> = None;
    let mut packet_buf: Vec<u8> = Vec::new();
    let mut frame_buf: Vec<f32> = Vec::new();
    let mut pcm: Vec<i16> = Vec::new();
    let mut eos_granule: Option<u64> = None;

    while cursor + 27 <= bytes.len() {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        // Locate the next `OggS` page capture pattern.
        if &bytes[cursor..cursor + 4] != b"OggS" {
            match bytes[cursor + 1..].windows(4).position(|w| w == b"OggS") {
                Some(offset) => {
                    cursor += 1 + offset;
                    continue;
                }
                None => break,
            }
        }
        if bytes[cursor + 4] != 0 {
            return Err("unsupported Ogg page version".into());
        }
        let header_type = bytes[cursor + 5];
        let granule = i64::from_le_bytes(
            bytes[cursor + 6..cursor + 14]
                .try_into()
                .map_err(|_| "truncated granule")?,
        );
        let serial = u32::from_le_bytes(
            bytes[cursor + 14..cursor + 18]
                .try_into()
                .map_err(|_| "truncated serial")?,
        );
        let num_segments = bytes[cursor + 26] as usize;
        let seg_start = cursor + 27;
        let seg_end = seg_start + num_segments;
        if seg_end > bytes.len() {
            break;
        }
        let segments = &bytes[seg_start..seg_end];
        let body_len: usize = segments.iter().map(|&s| s as usize).sum();
        let body_start = seg_end;
        let body_end = body_start + body_len;
        if body_end > bytes.len() {
            break;
        }
        let body = &bytes[body_start..body_end];
        cursor = body_end;

        // If we already locked onto the Opus logical bitstream, skip pages from other streams.
        if let Some(wanted) = opus_serial {
            if serial != wanted {
                continue;
            }
        }

        // If this page does not continue a packet from the prior page, drop any incomplete tail.
        if (header_type & 0x01) == 0 {
            packet_buf.clear();
        }

        let mut off = 0usize;
        for &lacing in segments {
            let len = lacing as usize;
            packet_buf.extend_from_slice(&body[off..off + len]);
            off += len;
            if lacing < 255 {
                let pkt = std::mem::take(&mut packet_buf);
                match header_stage {
                    0 => {
                        // RFC 7845 §5.1: OpusHead identification header (minimum 19 bytes).
                        if pkt.len() >= 19 && &pkt[..8] == b"OpusHead" {
                            let ch = pkt[9] as usize;
                            let mapping = pkt[18];
                            if (ch != 1 && ch != 2) || mapping != 0 {
                                return Err(format!("unsupported Opus layout: ch={ch} map={mapping}"));
                            }
                            opus_serial = Some(serial);
                            channels = ch;
                            pre_skip = u16::from_le_bytes([pkt[10], pkt[11]]) as usize;
                            skip_remaining = pre_skip;
                            let gain_q8 = i16::from_le_bytes([pkt[16], pkt[17]]);
                            gain_scale = if gain_q8 == 0 {
                                1.0
                            } else {
                                10.0f32.powf(f32::from(gain_q8) / (20.0 * 256.0))
                            };
                            decoder = Some(
                                OpusDecoder::new(OPUS_SAMPLE_RATE as i32, channels)
                                    .map_err(|err| format!("OpusDecoder::new: {err:?}"))?,
                            );
                            frame_buf.resize(OPUS_MAX_FRAME_SAMPLES * channels, 0.0);
                            header_stage = 1;
                        }
                    }
                    1 => {
                        // RFC 7845 §5.2: OpusTags comment header.
                        if pkt.len() >= 8 && &pkt[..8] == b"OpusTags" {
                            header_stage = 2;
                        } else {
                            return Err("expected OpusTags header".into());
                        }
                    }
                    _ => {
                        if pkt.is_empty() {
                            continue;
                        }
                        let dec = decoder.as_mut().ok_or("missing Opus decoder")?;
                        let samples_per_ch = dec
                            .decode(&pkt, OPUS_MAX_FRAME_SAMPLES, &mut frame_buf)
                            .map_err(|err| format!("Opus decode: {err:?}"))?;
                        let drop = skip_remaining.min(samples_per_ch);
                        skip_remaining -= drop;
                        let start = drop * channels;
                        let end = samples_per_ch * channels;
                        if end > start {
                            let max_total = MAX_DECODED_SAMPLES_PER_CH * channels;
                            let room = max_total.saturating_sub(pcm.len());
                            let take = (end - start).min(room);
                            let scale = 32767.0 * gain_scale;
                            pcm.extend(frame_buf[start..start + take].iter().map(|&sample| {
                                (sample * scale)
                                    .round()
                                    .clamp(f32::from(i16::MIN), f32::from(i16::MAX))
                                    as i16
                            }));
                            if pcm.len() >= max_total {
                                break;
                            }
                        }
                    }
                }
            }
        }

        if opus_serial == Some(serial) && (header_type & 0x04) != 0 {
            if granule > 0 {
                eos_granule = Some(granule as u64);
            }
            break;
        }
    }

    if header_stage < 2 || pcm.is_empty() {
        return Err("no Opus audio frames decoded".into());
    }
    if let Some(granule) = eos_granule {
        let wanted_samples = granule.saturating_sub(pre_skip as u64) as usize;
        let wanted_values = wanted_samples.saturating_mul(channels);
        if wanted_values > 0 && wanted_values < pcm.len() {
            pcm.truncate(wanted_values);
        }
    }
    Ok((channels, pcm))
}

/// Builds a standard 44-byte header `RIFF/WAVE` byte buffer from interleaved 16-bit PCM samples.
fn build_pcm_wav_bytes(channels: u16, sample_rate: u32, pcm: &[i16]) -> Result<Vec<u8>, String> {
    let data_bytes = u32::try_from(pcm.len().saturating_mul(2))
        .map_err(|_| "WAV payload exceeds 4 GiB RIFF limit")?;
    let riff_size = data_bytes
        .checked_add(36)
        .ok_or("WAV RIFF header size overflow")?;
    let block_align = channels.saturating_mul(2);
    let byte_rate = sample_rate.saturating_mul(u32::from(block_align));

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &sample in pcm {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    Ok(out)
}

/// Finds `ffmpeg.exe` beside the application's own binaries first, then on `PATH`.
fn find_ffmpeg() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    if let Some(directory) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    {
        let beside = directory.join(name);
        if beside.is_file() {
            return Some(beside);
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
}

/// A unique WAV path in the user's temp directory.
fn temp_wav_path() -> PathBuf {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "unidtk-tg-voice-{}-{nanos}-{sequence}.wav",
        std::process::id()
    ))
}

/// Transcodes `source` to a mono 48 kHz PCM WAV, waiting at most [`TRANSCODE_LIMIT`].
///
/// The source is the caller's already-validated absolute path and is passed as a single
/// argument after `-i`, never through a shell and never as an option, so a crafted name cannot
/// reach the command line as a switch.
fn run_ffmpeg(ffmpeg: &Path, source: &Path, target: &Path) -> bool {
    let mut command = std::process::Command::new(ffmpeg);
    command
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(source)
        .args([
            "-vn",
            "-sn",
            "-dn",
            "-ac",
            "1",
            "-ar",
            "48000",
            "-c:a",
            "pcm_s16le",
            "-f",
            "wav",
        ])
        .arg(target)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let deadline = Instant::now() + TRANSCODE_LIMIT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success() && file_len(target) > WAV_HEADER_BYTES,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |metadata| metadata.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Expectation tolerance for normalized bars; the vectors below are printed to six decimals.
    const EPSILON: f32 = 1e-5;

    fn assert_bars(actual: &[f32], expected: &[f32]) {
        assert_eq!(actual.len(), expected.len(), "bar count");
        for (index, (got, want)) in actual.iter().zip(expected).enumerate() {
            assert!(
                (got - want).abs() < EPSILON,
                "bar {index}: got {got}, want {want}"
            );
        }
    }

    fn assert_in_range(bars: &[f32]) {
        for (index, bar) in bars.iter().enumerate() {
            assert!(
                bar.is_finite() && *bar >= BAR_FLOOR - EPSILON && *bar <= BAR_CEIL + EPSILON,
                "bar {index} left 0.12..=1.0: {bar}"
            );
        }
    }

    /// TDLib packing, written out independently of the decoder: five-bit samples, least
    /// significant bit first, then standard base64 — the vectors below were produced by that
    /// rule outside this crate and are pasted in as constants.
    #[test]
    fn packed_vectors_decode_to_expected_bars() {
        // 16 silent samples: 10 zero bytes, base64 as standard padding produces it.
        assert_bars(&decode_waveform(Some("AAAAAAAAAAAAAA=="), 16), &[0.12; 16]);
        // 8 full-scale samples: 40 set bits, 5 bytes of 0xff.
        assert_bars(&decode_waveform(Some("//////8="), 8), &[1.0; 8]);
        // 16 samples alternating silence and full scale survive as a crisp comb.
        let comb = decode_waveform(Some("4IMPPvjggw8++A=="), 16);
        let expected: Vec<f32> = (0..16)
            .map(|index| if index % 2 == 0 { 0.12 } else { 1.0 })
            .collect();
        assert_bars(&comb, &expected);
        // Throughput matters: one voice row must not cost more than a few microseconds.
        let started = Instant::now();
        for _ in 0..1000 {
            std::hint::black_box(decode_waveform(Some("4IMPPvjggw8++A=="), 28));
        }
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "1000 waveform decodes took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn ramp_of_thirty_two_samples_is_the_identity_mapping() {
        let bars = decode_waveform(Some("IIhBijkoqcWaezDKSau9OOvNu/8="), 32);
        let expected = [
            0.120000, 0.148387, 0.176774, 0.205161, 0.233548, 0.261935, 0.290323, 0.318710,
            0.347097, 0.375484, 0.403871, 0.432258, 0.460645, 0.489032, 0.517419, 0.545806,
            0.574194, 0.602581, 0.630968, 0.659355, 0.687742, 0.716129, 0.744516, 0.772903,
            0.801290, 0.829677, 0.858065, 0.886452, 0.914839, 0.943226, 0.971613, 1.000000,
        ];
        assert_bars(&bars, &expected);
    }

    #[test]
    fn longer_payloads_are_max_pooled_to_the_target_bars() {
        let ramp = decode_waveform(Some("IIhBijkoqcWaezDKSau9OOvNu/8="), 28);
        let expected = [
            0.148387, 0.176774, 0.205161, 0.233548, 0.261935, 0.290323, 0.318710, 0.375484,
            0.403871, 0.432258, 0.460645, 0.489032, 0.517419, 0.545806, 0.602581, 0.630968,
            0.659355, 0.687742, 0.716129, 0.744516, 0.772903, 0.829677, 0.858065, 0.886452,
            0.914839, 0.943226, 0.971613, 1.000000,
        ];
        assert_bars(&ramp, &expected);

        // 80 samples from a long voice note, squeezed onto 28 bars.
        let long = decode_waveform(
            Some("oKhHsx+oycuDWbDqT5KbuIvDot2gqEezH6jJy4NZsOpPkpu4i8Oi3aCoR7MfqMnLg1k="),
            28,
        );
        let expected = [
            0.403871, 0.829677, 0.971613, 0.772903, 0.914839, 0.716129, 1.000000, 0.517419,
            0.943226, 0.943226, 0.886452, 0.886452, 0.829677, 0.971613, 0.630968, 0.914839,
            0.574194, 1.000000, 1.000000, 0.943226, 0.943226, 0.744516, 0.886452, 0.687742,
            0.971613, 0.630968, 0.914839, 0.432258,
        ];
        assert_bars(&long, &expected);
        assert_in_range(&long);
    }

    #[test]
    fn short_payloads_are_interpolated_up_to_the_target_bars() {
        let bars = decode_waveform(Some("Iz376SI="), WAVE_BARS);
        let expected = [
            0.205161, 0.249319, 0.293477, 0.337634, 0.381792, 0.425950, 0.470108, 0.514265,
            0.560526, 0.612043, 0.663560, 0.715078, 0.772903, 0.839140, 0.905376, 0.971613,
            0.953740, 0.872784, 0.791828, 0.710872, 0.640430, 0.574194, 0.507957, 0.441720,
            0.388100, 0.336583, 0.285066, 0.233548,
        ];
        assert_eq!(bars.len(), WAVE_BARS);
        assert_bars(&bars, &expected);
    }

    #[test]
    fn a_payload_that_ends_mid_byte_still_yields_bounded_bars() {
        // 7 bytes carry 11 five-bit samples; the last one is padding and reads as silence.
        let bars = decode_waveform(Some("4IMPPvjggw8="), 12);
        assert_eq!(bars.len(), 12);
        assert_in_range(&bars);
        assert!((bars[0] - 0.12).abs() < EPSILON);
        assert!((bars[1] - 1.0).abs() < EPSILON);
    }

    #[test]
    fn missing_or_malformed_waveforms_fall_back_to_a_stable_pattern() {
        for raw in [
            None,
            Some(""),
            Some("   "),
            Some("not base64!"),
            Some("="),
            Some("A"),
            Some("ж"),
        ] {
            let bars = decode_waveform(raw, WAVE_BARS);
            assert_eq!(bars.len(), WAVE_BARS, "bars for {raw:?}");
            assert_in_range(&bars);
            // Deterministic: the same row must not shimmer between two frames.
            assert_eq!(bars, decode_waveform(raw, WAVE_BARS), "stable for {raw:?}");
            let lowest = bars.iter().cloned().fold(f32::MAX, f32::min);
            let highest = bars.iter().cloned().fold(f32::MIN, f32::max);
            assert!(
                highest - lowest > 0.05,
                "fallback silhouette is flat for {raw:?}"
            );
        }
    }

    #[test]
    fn target_bar_count_is_always_honoured() {
        assert_eq!(decode_waveform(Some("4IMPPvjggw8++A=="), 0).len(), 1);
        assert_eq!(decode_waveform(None, 0).len(), 1);
        assert_eq!(decode_waveform(Some("4IMPPvjggw8++A=="), 1).len(), 1);
        assert_eq!(decode_waveform(Some("4IMPPvjggw8++A=="), 36).len(), 36);
        assert_eq!(decode_waveform(Some("//////8="), 36).len(), 36);
        assert_eq!(decode_waveform(None, MAX_SAMPLES * 2).len(), MAX_SAMPLES);
    }

    #[test]
    fn speed_cycles_through_three_steps_and_back() {
        assert_eq!(Speed::X1.next(), Speed::X15);
        assert_eq!(Speed::X15.next(), Speed::X2);
        assert_eq!(Speed::X2.next(), Speed::X1);
        assert_eq!(Speed::X1.next().next().next(), Speed::X1);
    }

    #[test]
    fn speed_labels_and_factors_match_playback_rates() {
        assert_eq!(Speed::X1.factor(), 1.0);
        assert_eq!(Speed::X15.factor(), 1.5);
        assert_eq!(Speed::X2.factor(), 2.0);
        assert_eq!(Speed::X1.label(), "1×");
        assert_eq!(Speed::X15.label(), "1.5×");
        assert_eq!(Speed::X2.label(), "2×");
        // The factors must stay inside what `Player::set_rate` accepts.
        for speed in [Speed::X1, Speed::X15, Speed::X2] {
            let rate = speed.factor() as f32;
            assert!((0.01..=64.0).contains(&rate), "rate {rate}");
        }
    }

    #[test]
    fn only_ogg_family_paths_get_the_transcode_fallback() {
        assert!(ogg_family(Path::new(r"C:\cache\voice.oga")));
        assert!(ogg_family(Path::new(r"C:\cache\voice.OGG")));
        assert!(ogg_family(Path::new("voice.opus")));
        assert!(!ogg_family(Path::new(r"C:\cache\voice.mp3")));
        assert!(!ogg_family(Path::new(r"C:\cache\voice")));
    }

    #[test]
    fn the_transcode_target_is_unique_and_shared_by_its_cancel_flag() {
        let first = temp_wav_path();
        let second = temp_wav_path();
        assert_ne!(first, second);
        assert_eq!(
            first.extension().and_then(|value| value.to_str()),
            Some("wav")
        );
        let fallback = Fallback {
            slot: Arc::new(Mutex::new(None)),
            stop: Arc::new(AtomicBool::new(false)),
            started: Instant::now(),
        };
        fallback.cancel();
        assert!(fallback.stop.load(Ordering::Relaxed));
    }

    /// Builds one minimal RFC 3533 Ogg page carrying `packets` (each <= 254 bytes).
    fn make_ogg_page(serial: u32, seq: u32, flags: u8, granule: i64, packets: &[&[u8]]) -> Vec<u8> {
        let mut page = Vec::new();
        page.extend_from_slice(b"OggS");
        page.push(0); // version
        page.push(flags);
        page.extend_from_slice(&granule.to_le_bytes());
        page.extend_from_slice(&serial.to_le_bytes());
        page.extend_from_slice(&seq.to_le_bytes());
        page.extend_from_slice(&0u32.to_le_bytes()); // CRC unchecked by demuxer
        page.push(packets.len() as u8);
        for pkt in packets {
            assert!(pkt.len() < 255);
            page.push(pkt.len() as u8);
        }
        for pkt in packets {
            page.extend_from_slice(pkt);
        }
        page
    }

    #[test]
    fn ogg_opus_decoder_produces_valid_wav_and_honours_preskip_and_eos() {
        // Minimal mono RFC 7845 OpusHead: version 1, 1 ch, pre_skip 312, 48 kHz, gain 0, map 0.
        let mut opus_head = Vec::new();
        opus_head.extend_from_slice(b"OpusHead");
        opus_head.push(1);
        opus_head.push(1);
        opus_head.extend_from_slice(&312u16.to_le_bytes());
        opus_head.extend_from_slice(&48_000u32.to_le_bytes());
        opus_head.extend_from_slice(&0i16.to_le_bytes());
        opus_head.push(0);

        // Minimal OpusTags comment header.
        let mut opus_tags = Vec::new();
        opus_tags.extend_from_slice(b"OpusTags");
        opus_tags.extend_from_slice(&4u32.to_le_bytes());
        opus_tags.extend_from_slice(b"test");
        opus_tags.extend_from_slice(&0u32.to_le_bytes());

        // RFC 6716 Table 2: TOC 0xFC = CELT-only FB, 20 ms (960 samples), mono, 1 frame, DTX/silence.
        let opus_frame: &[u8] = &[0xFC, 0xFF, 0xFE];

        let mut ogg = Vec::new();
        ogg.extend_from_slice(&make_ogg_page(42, 0, 0x02, 0, &[&opus_head]));
        ogg.extend_from_slice(&make_ogg_page(42, 1, 0x00, 0, &[&opus_tags]));
        // Two 20 ms frames = 1920 raw samples; EOS granule 1500 minus pre_skip 312 => 1188 samples.
        ogg.extend_from_slice(&make_ogg_page(42, 2, 0x04, 1500, &[opus_frame, opus_frame]));

        let cancel = AtomicBool::new(false);
        let (channels, pcm) = decode_ogg_opus_bytes(&ogg, &cancel).expect("valid Ogg Opus");
        assert_eq!(channels, 1);
        assert_eq!(pcm.len(), 1500 - 312);

        let wav = build_pcm_wav_bytes(channels as u16, OPUS_SAMPLE_RATE, &pcm).expect("build wav");
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(wav.len(), 44 + pcm.len() * 2);
    }

    #[test]
    fn ogg_opus_decoder_rejects_non_opus_bytes() {
        let cancel = AtomicBool::new(false);
        assert!(decode_ogg_opus_bytes(b"not an ogg file at all", &cancel).is_err());
    }
}
