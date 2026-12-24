# Native Audio Engine in `mp3-player` (`symphonia` + `cpal`)

This chapter describes how `mp3-player` decodes and plays local audio tracks in pure Rust without external `libmpv-2.dll` (removed in Wave 2, saving 114.75 MB on disk and keeping idle playback memory at 0 MB).

## Files

| File | Role |
| :--- | :--- |
| [modules/mp3-player/rust/playback/engine.rs](../../modules/mp3-player/rust/playback/engine.rs) | Pure-Rust playback engine: lock-free SPSC ring, decoder thread, Butterworth downsampling filter, Catmull-Rom resampler, ReplayGain parser, `cpal` WASAPI output. |
| [modules/mp3-player/rust/playback/player.rs](../../modules/mp3-player/rust/playback/player.rs) | `PlayerManager` queue/state controller, lock ordering (`announcements -> inner -> state -> clock`), gapless pre-queue, end-of-track monitor. |
| [modules/mp3-player/rust/audio.rs](../../modules/mp3-player/rust/audio.rs) | WASAPI loopback capture and 30 Hz `rustfft` spectrum emitter (`audio-bands`), paused automatically after 1.5 s with 0 UI subscribers (emitting a zero frame on pause). |
| [modules/mp3-player/rust/commands.rs](../../modules/mp3-player/rust/commands.rs) | Module lifecycle (`MP3_PLAYER_DEPENDENCIES`) and command table. |
| [modules/mp3-player/rust/sync/sync.rs](../../modules/mp3-player/rust/sync/sync.rs) | Track download pipeline; transcodes unsupported `.opus`/`.webm` files to `.m4a` via `ffmpeg.exe`. |

## Architecture

1. **Decoding (`symphonia 0.5`).** Enabled codecs: `mp3`, `flac`, `ogg`, `wav`, `aac`, `isomp4`, `alac`, and `vorbis`. Decoding runs on the dedicated `"audio-decode"` thread, which also mixes mono/multichannel audio to stereo `f32` and reads `REPLAYGAIN_ALBUM_GAIN` / `REPLAYGAIN_TRACK_GAIN` tags with peak clipping protection.
2. **Resampling.** When `src_rate == dst_rate`, frames pass straight through. Otherwise a cubic Catmull-Rom resampler preserves a 4-sample sliding window across packet seams (no clicks), preceded by a 2-pole Butterworth lowpass filter when downsampling (`src_rate > dst_rate * 1.1`).
3. **Lock-free SPSC ring (`8192` stereo `f32` frames, 64 KiB).** Stored as `AtomicU32` bit patterns with `Acquire`/`Release` single-owner indices (`write_idx` owned only by `"audio-decode"`, `read_idx` owned only by the `cpal` callback). `seek()` bumps `seek_gen` instead of touching ring indices from UI threads; the consumer drains stale frames safely.
4. **Wait-free output (`cpal 0.17` WASAPI shared mode).** The output callback executes with zero mutexes, zero allocations, and zero logging, applying atomic `volume`, `replaygain`, `mute`, and soft clamping to `[-1.0, 1.0]`. `cpal::Stream` is created and dropped exclusively on `"audio-decode"` under `COINIT_MULTITHREADED` (never while holding `PlayerInner`).
5. **EOF, gapless, hotplug, and idle drop.** End-of-track requires both `decoder_eof` (set after resampler flush) and an empty ring (`decoder_eof && ring_empty`). Gapless playback pre-queues the next track with a sample-accurate boundary frame. Output device switches trigger `device_lost` reconnect preserving position. Stopping or staying paused for `>30 s` drops both `cpal::Stream` and the decoder so playback holds 0 MB at rest; resuming transparently reopens and seeks to the saved position.

## Native UI popups

The Rune half draws its library/settings/graph overlays on the shell's canonical `surface::Morph` (`r[shell.one-morph](../reference/shell.md#r-shell.one-morph)`). The playlist right-click menu in `modules/mp3-player/native/library.rs` is a shell-owned local popup: it opens from the clicked tile/point patch in canvas coordinates, keeps its snapshot while folding back on Escape, outside press, cancel, rename or delete, and retargets from its live box when the confirm state changes its content.
