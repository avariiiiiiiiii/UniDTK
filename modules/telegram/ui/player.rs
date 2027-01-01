//! Local, on-demand media playback. The widget holds at most one handle so
//! virtualized rows never decode files and closing the panel releases playback.

use std::{
    fmt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use rune::{
    el::{col, el, row, spacer, text, El},
    Color, Family, Player, PlayerState, SurfaceFit, TextStyle,
};
use unidtk_ui::{
    theme::Theme,
    widget::{Act, View},
};

use super::Telegram;

const OPEN_LIMIT: Duration = Duration::from_secs(15);
const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;
/// Everything the video card draws around the picture: 12 pt padding twice, three 10 pt gaps,
/// the 31 pt header, the 4 pt progress track and the 31 pt control row. The picture gets the
/// rest, so the controls always fit inside the card instead of being clipped by it.
const VIDEO_CHROME_H: f32 = 120.0;
const AUDIO_CARD_H: f32 = 148.0;
const VIDEO_CARD_H: f32 = 436.0;

/// The player popup's own box, shared by the opening morph and the drawn card so the two never
/// disagree about its height.
pub(super) fn card_rect(video: bool) -> unidtk_ui::widget::Placement {
    let h = if video { VIDEO_CARD_H } else { AUDIO_CARD_H };
    unidtk_ui::widget::Placement {
        x: (crate::PANEL_W - crate::PLAYER_W) * 0.5,
        y: ((crate::PANEL_H - h) * 0.5).max(0.0),
        w: crate::PLAYER_W,
        h,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Audio,
    Video,
    Still,
}

impl Kind {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "voice" | "audio" => Some(Self::Audio),
            "video" | "video_note" | "videoNote" | "animation" => Some(Self::Video),
            _ => None,
        }
    }

    fn accepts(self, path: &Path) -> bool {
        let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
            return false;
        };
        let ext = ext.to_ascii_lowercase();
        match self {
            Self::Audio => matches!(
                ext.as_str(),
                "ogg"
                    | "oga"
                    | "opus"
                    | "mp3"
                    | "m4a"
                    | "aac"
                    | "wav"
                    | "wma"
                    | "flac"
                    | "aif"
                    | "aiff"
                    | "webm"
            ),
            Self::Video => matches!(ext.as_str(), "mp4" | "m4v" | "mov" | "webm" | "mkv" | "gif"),
            Self::Still => matches!(
                ext.as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "avif"
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PlaybackError {
    UnsupportedKind,
    UnsupportedFormat,
    Unavailable,
    OutsideCache,
    TooLarge,
}

impl fmt::Display for PlaybackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnsupportedKind | Self::UnsupportedFormat => {
                "Встроенный плеер не поддерживает этот формат"
            }
            Self::Unavailable => "Медиафайл недоступен. Попробуйте загрузить его заново",
            Self::OutsideCache => "Не удалось подтвердить, что файл находится в кэше Telegram",
            Self::TooLarge => "Файл слишком большой для встроенного плеера",
        })
    }
}

/// A path selected by Telegram and resolved beneath its local cache. No URL,
/// UNC or device path may be passed to the OS decoder.
///
/// `outgoing_source` attests that the path is the local file of a message the
/// user sent from this PC. TDLib references such `inputFileLocal` sources in
/// place instead of copying them into `files_directory`, so they legitimately
/// lie outside the cache root; incoming messages never carry out-of-cache
/// local paths, which keeps the attestation out of a remote peer's reach.
fn trusted_file(
    cache: &Path,
    path: &Path,
    accept: impl FnOnce(&Path) -> bool,
    outgoing_source: bool,
) -> Result<PathBuf, PlaybackError> {
    if !local_path(path) || !local_path(cache) {
        return Err(PlaybackError::OutsideCache);
    }
    let base = cache
        .canonicalize()
        .map_err(|_| PlaybackError::Unavailable)?;
    let path = path
        .canonicalize()
        .map_err(|_| PlaybackError::Unavailable)?;
    if !local_path(&base)
        || !local_path(&path)
        || (!path.starts_with(&base) && !outgoing_source)
    {
        return Err(PlaybackError::OutsideCache);
    }
    if !accept(&path) {
        return Err(PlaybackError::UnsupportedFormat);
    }
    let metadata = path.metadata().map_err(|_| PlaybackError::Unavailable)?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(PlaybackError::Unavailable);
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Err(PlaybackError::TooLarge);
    }

    // Media Foundation's resolver expects a normal DOS path. Strip the
    // canonicalization prefix only for a VerbatimDisk path (UNC already failed).
    #[cfg(windows)]
    if let Some(s) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        return Ok(PathBuf::from(s));
    }
    Ok(path)
}

#[cfg(windows)]
fn local_path(path: &Path) -> bool {
    use std::{
        os::windows::ffi::OsStrExt,
        path::{Component, Prefix},
    };
    let mut parts = path.components();
    path.is_absolute()
        && matches!(parts.next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        && parts.all(|part| match part {
            // Alternate streams use a colon after the drive prefix.
            Component::Normal(s) => !s.encode_wide().any(|c| c == b':' as u16 || c == 0),
            Component::RootDir | Component::CurDir | Component::ParentDir => true,
            Component::Prefix(_) => false,
        })
}

#[cfg(not(windows))]
fn local_path(path: &Path) -> bool {
    path.is_absolute()
}

#[cfg(windows)]
fn cache_root() -> Option<PathBuf> {
    use std::{
        ffi::{c_void, OsString},
        os::windows::ffi::OsStringExt,
        ptr,
    };

    // Same Windows known folder used by the backend's unidtk_api::paths;
    // LOCALAPPDATA from the environment need not match a redirected profile.
    #[repr(C)]
    struct Guid(u32, u16, u16, [u8; 8]);
    const LOCAL_APP_DATA: Guid = Guid(
        0xf1b32785,
        0x6fba,
        0x4fcf,
        [0x9d, 0x55, 0x7b, 0x8e, 0x7f, 0x15, 0x70, 0x91],
    );
    #[link(name = "shell32")]
    extern "system" {
        fn SHGetKnownFolderPath(
            folder: *const Guid,
            flags: u32,
            token: *mut c_void,
            path: *mut *mut u16,
        ) -> i32;
    }
    #[link(name = "ole32")]
    extern "system" {
        fn CoTaskMemFree(ptr: *mut c_void);
    }

    let mut raw = ptr::null_mut::<u16>();
    // SAFETY: the GUID/out pointer remain live across the call and a successful
    // result is a NUL-terminated PWSTR allocated by CoTaskMemAlloc. Free it
    // exactly once after copying, even if a failed HRESULT supplied a pointer.
    let folder = unsafe {
        let hr = SHGetKnownFolderPath(&LOCAL_APP_DATA, 0, ptr::null_mut(), &mut raw);
        let value = if hr >= 0 && !raw.is_null() {
            let mut size = 0;
            while *raw.add(size) != 0 {
                size += 1;
            }
            Some(OsString::from_wide(std::slice::from_raw_parts(raw, size)))
        } else {
            None
        };
        CoTaskMemFree(raw.cast());
        value
    }?;
    Some(PathBuf::from(folder).join("UniDTK").join("tdlib"))
}

#[cfg(not(windows))]
fn cache_root() -> Option<PathBuf> {
    None
}

/// Test-only: the media gates above resolve the REAL machine cache root
/// (`%LOCALAPPDATA%\UniDTK\tdlib`). A machine that never ran the app (a fresh CI
/// runner) lacks that directory, so `trusted_file`'s `canonicalize` fails with
/// `Unavailable` and the gate tests fail for purely environmental reasons.
/// Create it so those tests stay hermetic everywhere; production never calls this.
#[cfg(test)]
pub(crate) fn ensure_cache_root_exists() {
    if let Some(root) = cache_root() {
        let _ = std::fs::create_dir_all(&root);
    }
}

pub(super) fn trusted_still(raw: &str, outgoing_source: bool) -> Result<String, PlaybackError> {
    let cache = cache_root().ok_or(PlaybackError::Unavailable)?;
    trusted_file(&cache, Path::new(raw), |p| Kind::Still.accepts(p), outgoing_source)?;
    Ok(raw.to_owned())
}

/// The same cache/outgoing security check the modal player runs, handed to the inline
/// voice-note and video-note player so both doors validate a path identically.
///
/// `kind` accepts every spelling [`Kind::parse`] knows (`voice`, `videoNote`,
/// `video_note`, …); the returned path is canonicalized and stripped of the VerbatimDisk
/// prefix, ready for `rune::Player::audio` / `rune::Player::file`.
pub(super) fn trusted_media_path(
    kind: &str,
    raw: &str,
    outgoing_source: bool,
) -> Result<PathBuf, PlaybackError> {
    let kind = Kind::parse(kind).ok_or(PlaybackError::UnsupportedKind)?;
    let cache = cache_root().ok_or(PlaybackError::Unavailable)?;
    trusted_file(&cache, Path::new(raw), |p| kind.accepts(p), outgoing_source)
}

fn system_suffix(path: &Path) -> bool {
    if Kind::Still.accepts(path) || Kind::Audio.accepts(path) || Kind::Video.accepts(path) {
        return true;
    }
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf") || ext.eq_ignore_ascii_case("txt"))
}

pub(super) fn system_open_path(raw: &str) -> Option<String> {
    // Check both the supplied name and the resolved target. A safe-looking
    // link to an executable inside the cache must only be revealed, not run.
    if !system_suffix(Path::new(raw)) {
        return None;
    }
    let path = trusted_file(&cache_root()?, Path::new(raw), system_suffix, false).ok()?;
    path.into_os_string().into_string().ok()
}

pub(super) struct Playback {
    clip: Player,
    kind: Kind,
    original_path: String,
    allow_external: bool,
    opened: Instant,
    timed_out: bool,
    muted: bool,
}

impl Playback {
    pub(super) fn supports(kind: &str) -> bool {
        Kind::parse(kind).is_some()
    }

    pub(super) fn start(
        kind: &str,
        path: &str,
        allow_external: bool,
        outgoing_source: bool,
    ) -> Result<Self, PlaybackError> {
        let kind = Kind::parse(kind).ok_or(PlaybackError::UnsupportedKind)?;
        let cache = cache_root().ok_or(PlaybackError::Unavailable)?;
        let trusted = trusted_file(&cache, Path::new(path), |p| kind.accepts(p), outgoing_source)?;
        let clip = match kind {
            Kind::Audio => Player::audio(trusted),
            Kind::Video => Player::file(trusted),
            Kind::Still => return Err(PlaybackError::UnsupportedKind),
        };
        clip.set_muted(false);
        clip.play();
        Ok(Self {
            clip,
            kind,
            original_path: path.to_owned(),
            allow_external,
            opened: Instant::now(),
            timed_out: false,
            muted: false,
        })
    }

    /// `Player` has no muted getter, so the card remembers what it last set.
    pub(super) fn is_muted(&self) -> bool {
        self.muted
    }

    pub(super) fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        self.clip.set_muted(self.muted);
    }

    /// Seeks to an absolute position, the seek track's whole job.
    pub(super) fn seek_to(&self, seconds: f64) {
        if let Some(duration) = self.clip.duration().filter(|d| d.is_finite() && *d > 0.0) {
            self.clip.seek(seconds.clamp(0.0, duration));
        }
    }

    /// Whether the clip carries audio at all: a silent video shows no mute control.
    pub(super) fn has_audio(&self) -> bool {
        self.clip.has_sound().unwrap_or(true)
    }

    /// The shell only wakes while a clip is opening or moving. No idle polling,
    /// extra process, worker IPC or audio work just to draw an attachment row.
    pub(super) fn wake(&self) -> Option<f64> {
        if self.timed_out {
            return None;
        }
        match self.clip.state() {
            PlayerState::Loading => Some(0.35),
            PlayerState::Playing => Some(0.25),
            _ => None,
        }
    }

    pub(super) fn tick(&mut self) -> bool {
        if !self.timed_out
            && self.opened.elapsed() >= OPEN_LIMIT
            && matches!(self.clip.state(), PlayerState::Loading)
        {
            self.timed_out = true;
            self.clip.pause();
        }
        // A scheduled wake also paints the final Ready, Ended or Failed state.
        true
    }

    fn failure(&self, state: &PlayerState) -> Option<&'static str> {
        if self.timed_out {
            Some("Плеер не открыл файл вовремя")
        } else if matches!(state, PlayerState::Failed(_)) {
            // Platform messages can contain a local account name or path.
            Some("Не удалось воспроизвести. Возможно, Windows не поддерживает этот формат")
        } else {
            None
        }
    }

    fn fallback_path(&self) -> Result<String, PlaybackError> {
        if !self.allow_external || system_open_path(&self.original_path).is_none() {
            return Err(PlaybackError::Unavailable);
        }
        Ok(self.original_path.clone())
    }

    pub(super) fn pause_for_close(&mut self) {
        self.clip.pause();
    }

    fn seek_by(&self, seconds: f64) {
        if let Some(duration) = self.clip.duration().filter(|d| d.is_finite() && *d > 0.0) {
            self.clip
                .seek((self.clip.time() + seconds).clamp(0.0, duration));
        }
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        // A video element's surface may still have the handle until the next
        // scene commits; pause now rather than waiting for its last clone.
        self.clip.pause();
    }
}

fn stamp(time: f64) -> String {
    let time = time.max(0.0) as u64;
    let hours = time / 3600;
    let mins = (time / 60) % 60;
    let secs = time % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins}:{secs:02}")
    }
}

fn action(
    v: &View<'_>,
    ink: Color,
    key: &'static str,
    label: &'static str,
    on_press: impl Fn(&mut Telegram, &mut Act<'_>) + 'static,
) -> El {
    let body = Theme::family(v.theme.font_body);
    el().key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .px(10.0)
        .py(7.0)
        .radius(8.0)
        .fill(ink.alpha(0.08))
        .hover_fill(ink.alpha(0.16))
        .hover_motion(rune::Anim::INSTANT, rune::Anim::INSTANT)
        .child(
            text(label)
                .font(TextStyle::new(12.0, 550.0).family(body))
                .color(ink)
                .single_line(),
        )
        .on_press(v.on::<Telegram>(on_press))
}

fn caption(body: Family, ink: Color, label: impl Into<String>) -> El {
    text(label.into())
        .font(TextStyle::new(12.0, 450.0).family(body))
        .color(ink)
        .wrap()
}

/// A stable-size player above the timeline: position ticks or a new poster do
/// not change a virtual row's height. All playback state is local to the view.
pub(super) fn overlay(v: &View<'_>, widget: &Telegram) -> El {
    let Some(player) = widget.player.as_ref().or_else(|| widget.player_closing.as_ref().map(|(p, _)| p)) else {
        return el();
    };
    let w = (v.frame.w - 24.0).clamp(1.0, crate::PLAYER_W);
    let target = card_rect(player.kind == Kind::Video);
    let (frame, pose) = v.morph("tg-player").unwrap_or((
        target,
        unidtk_ui::surface::Pose {
            clip: unidtk_ui::surface::Clip { insets: [0.0; 4], radius: 14.0 },
            progress: 1.0,
            opacity: 1.0,
            wash: 0.0,
            done: true,
            open: true,
        },
    ));
    // The picture takes what the card does not need for its chrome, and keeps the clip's own
    // aspect ratio inside that box (`SurfaceFit::Fit` letterboxes, never crops).
    let h = (frame.h - VIDEO_CHROME_H).max(1.0);
    let video_w = player
        .clip
        .natural_size()
        .filter(|(nw, nh)| *nw > 0 && *nh > 0)
        .map_or_else(|| (w - 24.0).max(1.0), |(nw, nh)| ((h * nw as f32 / nh as f32).min(w - 24.0)).max(1.0));
    let ink = v.ink;
    let body = Theme::family(v.theme.font_body);
    let state = player.clip.state();
    let failure = player.failure(&state);
    let heading = if player.kind == Kind::Video {
        "Видео"
    } else {
        "Аудио"
    };
    let mut card = col()
        .key("telegram-player")
        .instant_changes()
        .w(frame.w)
        .h(frame.h)
        .padding(12.0)
        .gap(10.0)
        .radius(14.0)
        .fill(v.theme.surface)
        .border(1.0, ink.alpha(0.14))
        .border_layout()
        .child(
            row()
                .w_full()
                .gap(8.0)
                .items_center()
                .child(
                    text(heading)
                        .font(TextStyle::new(15.0, 650.0).family(body))
                        .color(ink),
                )
                .child(spacer())
                .child(action(
                    v,
                    ink,
                    "telegram-player-close",
                    "Закрыть",
                    |t, act| t.dismiss_player(act),
                )),
        );

    if let Some(message) = failure {
        card = card.child(caption(body, ink.alpha(0.80), message));
        if player.allow_external {
            card = card.child(row().flex_wrap().gap(6.0).child(action(
                v,
                ink,
                "telegram-player-fallback",
                "Открыть в системном плеере",
                |t, act| {
                    let path = t.player.as_ref().and_then(|p| p.fallback_path().ok());
                    if let Some(path) = path {
                        t.dismiss_player(act);
                        t.open_local_file(path, act);
                        act.redraw();
                    } else {
                        act.toast("Медиафайл больше не доступен");
                    }
                },
            )));
        }
    } else {
        if player.kind == Kind::Video {
            card = card.child(
                row().w_full().h(h).justify_center().child(
                    el().key("telegram-player-stage")
                        .w(video_w)
                        .h(h)
                        .radius(9.0)
                        .fill(Color::BLACK)
                        .video(&player.clip, SurfaceFit::Fit),
                ),
            );
        }
        if matches!(state, PlayerState::Loading) {
            card = card.child(caption(body, ink.alpha(0.72), "Загрузка плеера…"));
        } else {
            let time = player.clip.time();
            let duration = player.clip.duration();
            let total = duration.map_or_else(|| "--:--".to_owned(), stamp);
            let progress = duration
                .filter(|d| d.is_finite() && *d > 0.0)
                .map_or(0.0, |d| (time / d).clamp(0.0, 1.0) as f32);
            // The track is the seek control: a press jumps to that point and a drag scrubs,
            // which is what the previous `−10 / +10` buttons alone could not do.
            card = card
                .child(
                    el().key("telegram-player-track")
                        .w_full()
                        .h(12.0)
                        .py(4.0)
                        .radius(6.0)
                        .label("Перемотка")
                        .on_drag(v.on_drag::<Telegram>(|t, drag, act| {
                            if !matches!(drag.phase, rune::el::Phase::Down | rune::el::Phase::Move) {
                                return;
                            }
                            let Some(p) = t.player.as_ref() else { return };
                            let Some(duration) = p.clip.duration().filter(|d| d.is_finite() && *d > 0.0) else { return };
                            let Some(span) = drag.w.is_finite().then_some(drag.w).filter(|w| *w > 1.0) else { return };
                            let at = (drag.x / span).clamp(0.0, 1.0) as f64 * duration;
                            p.seek_to(at);
                            act.redraw();
                        }))
                        .child(
                            el().w_full().h(4.0).radius(2.0).fill(ink.alpha(0.13)).child(
                                el().w(((w - 24.0).max(0.0) * progress).max(0.0))
                                    .h(4.0)
                                    .radius(2.0)
                                    .fill(v.accent_ink()),
                            ),
                        ),
                )
                .child({
                    let mut controls = row().w_full().flex_wrap().gap(6.0).items_center().child(action(
                        v,
                        ink,
                        "telegram-player-toggle",
                        if player.clip.is_playing() { "Пауза" } else { "Воспроизвести" },
                        |t, act| {
                            if let Some(p) = t.player.as_ref() {
                                if p.clip.is_playing() {
                                    p.clip.pause();
                                } else {
                                    p.clip.play();
                                }
                                act.redraw();
                            }
                        },
                    ));
                    for (key, label, step) in [
                        ("telegram-player-back", "−10 с", -10.0),
                        ("telegram-player-forward", "+10 с", 10.0),
                    ] {
                        controls = controls.child(action(v, ink, key, label, move |t, act| {
                            if let Some(p) = &t.player {
                                p.seek_by(step);
                                act.redraw();
                            }
                        }));
                    }
                    if player.has_audio() {
                        controls = controls.child(action(
                            v,
                            ink,
                            "telegram-player-mute",
                            if player.is_muted() { "Без звука" } else { "Звук" },
                            |t, act| {
                                if let Some(p) = t.player.as_mut() {
                                    p.toggle_mute();
                                    act.redraw();
                                }
                            },
                        ));
                    }
                    controls.child(caption(
                        body,
                        ink.alpha(0.72),
                        format!("{} / {total}", stamp(time)),
                    ))
                });
        }
    }
    v.swallow(
        el().key("telegram-player-overlay")
            .absolute(0.0, 0.0)
            .size(crate::PANEL_W, crate::PANEL_H)
            .fill(Color::BLACK.alpha(0.54 * pose.opacity.clamp(0.0, 1.0)))
            .child(unidtk_ui::surface::clip_el(
                "telegram-player-clip",
                frame,
                pose,
                v.swallow(card),
            )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real on-disk fixture mirroring the live layout: a fake TDLib cache with a
    /// downloaded video inside it (multi-account `accounts/<id>/files/videos`) and
    /// the local source of a video the user sent from this PC outside the cache.
    struct Fixture {
        root: PathBuf,
        cache: PathBuf,
        downloaded: PathBuf,
        sent_source: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            // `trusted_media_path` gates against the real machine cache root; create
            // it so these tests stay hermetic on machines that never ran the app.
            ensure_cache_root_exists();
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let root = std::env::temp_dir()
                .join(format!("unidtk-tg-player-{}-{seq}", std::process::id()));
            let cache = root.join("tdlib");
            let downloaded = cache
                .join("accounts")
                .join("acc_fixture")
                .join("files")
                .join("videos")
                .join("downloaded.mp4");
            let sent_source = root.join("Videos").join("sent.mp4");
            std::fs::create_dir_all(downloaded.parent().unwrap()).unwrap();
            std::fs::create_dir_all(sent_source.parent().unwrap()).unwrap();
            std::fs::write(&downloaded, b"fake downloaded video").unwrap();
            std::fs::write(&sent_source, b"fake user-sent video").unwrap();
            Self { root, cache, downloaded, sent_source }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// The live bug: TDLib references the original source of a video the user sent
    /// from this PC in place (outgoing `inputFileLocal` files are never copied into
    /// the cache), so the path lies outside the cache root and must still play once
    /// the caller attests the message is outgoing.
    #[test]
    fn outgoing_message_source_outside_cache_must_be_playable() {
        let f = Fixture::new();
        // Unattested callers (the export gate) keep the cache-only policy.
        assert_eq!(
            trusted_file(&f.cache, &f.sent_source, |p| Kind::Video.accepts(p), false).unwrap_err(),
            PlaybackError::OutsideCache
        );
        // The attested outgoing source plays and the decoder gets a normal DOS path.
        let trusted =
            trusted_file(&f.cache, &f.sent_source, |p| Kind::Video.accepts(p), true).unwrap();
        assert!(!trusted.to_string_lossy().starts_with(r"\\?\"));
        assert!(trusted.ends_with("sent.mp4"));
        // Downloaded cache media plays without attestation, multi-account layout included.
        assert!(trusted_file(&f.cache, &f.downloaded, |p| Kind::Video.accepts(p), false).is_ok());
        assert!(trusted_file(&f.cache, &f.downloaded, |p| Kind::Video.accepts(p), true).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn outgoing_source_attestation_never_admits_urls_unc_devices_or_streams() {
        let f = Fixture::new();
        for p in [
            "https://example.invalid/a.mp4",
            r"\\example.invalid\share\a.mp4",
            r"\\?\UNC\example.invalid\share\a.mp4",
            r"\\.\NUL.mp4",
            r"C:\cache\voice.mp4:payload",
            r"videos\relative.mp4",
        ] {
            assert_eq!(
                trusted_file(&f.cache, Path::new(p), |q| Kind::Video.accepts(q), true)
                    .unwrap_err(),
                PlaybackError::OutsideCache,
                "{p}"
            );
        }
    }

    #[test]
    fn attested_outgoing_source_still_checks_format_existence_and_size() {
        let f = Fixture::new();
        // The extension must match the kind even for an attested source.
        assert_eq!(
            trusted_file(&f.cache, &f.sent_source, |p| Kind::Audio.accepts(p), true).unwrap_err(),
            PlaybackError::UnsupportedFormat
        );
        // A missing file is unavailable, not outside the cache.
        let missing = f.root.join("Videos").join("gone.mp4");
        assert_eq!(
            trusted_file(&f.cache, &missing, |p| Kind::Video.accepts(p), true).unwrap_err(),
            PlaybackError::Unavailable
        );
        // An empty file is unavailable.
        let empty = f.root.join("Videos").join("empty.mp4");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(
            trusted_file(&f.cache, &empty, |p| Kind::Video.accepts(p), true).unwrap_err(),
            PlaybackError::Unavailable
        );
        // The size cap applies to attested sources too (sparse file, no real bytes).
        let big = f.root.join("Videos").join("big.mp4");
        std::fs::File::create(&big)
            .unwrap()
            .set_len(MAX_FILE_BYTES + 1)
            .unwrap();
        assert_eq!(
            trusted_file(&f.cache, &big, |p| Kind::Video.accepts(p), true).unwrap_err(),
            PlaybackError::TooLarge
        );
    }

    /// The inline voice/video-note door runs the exact same cache and outgoing-attestation
    /// rules as the modal player, with both `videoNote` spellings normalized.
    #[cfg(windows)]
    #[test]
    fn trusted_media_path_normalizes_kinds_and_keeps_the_cache_gate() {
        let f = Fixture::new();
        let sent = f.sent_source.to_str().unwrap().to_owned();
        // Unknown kinds never reach a decoder.
        assert_eq!(
            trusted_media_path("document", &sent, true).unwrap_err(),
            PlaybackError::UnsupportedKind
        );
        // Both video-note spellings resolve through the video gate; the attested outgoing
        // source outside the cache plays, exactly like the modal player.
        assert!(trusted_media_path("videoNote", &sent, true).is_ok());
        assert!(trusted_media_path("video_note", &sent, true).is_ok());
        // Unattested, the same out-of-cache path stays rejected.
        assert_eq!(
            trusted_media_path("videoNote", &sent, false).unwrap_err(),
            PlaybackError::OutsideCache
        );
        // A voice note must pass the audio gate: an mp4 is not a voice file.
        assert_eq!(
            trusted_media_path("voice", &sent, true).unwrap_err(),
            PlaybackError::UnsupportedFormat
        );
    }

    #[test]
    fn kinds_never_direct_documents_or_unknown_formats_to_a_decoder() {
        assert!(Playback::supports("voice"));
        assert!(Playback::supports("videoNote"));
        assert!(!Playback::supports("document"));
        assert!(Kind::Audio.accepts(Path::new("x.OGG")));
        assert!(Kind::Video.accepts(Path::new("x.Mp4")));
        assert!(!Kind::Video.accepts(Path::new("x.mp4.exe")));
        assert!(!Kind::Audio.accepts(Path::new("x.mp4")));
        assert!(!Kind::Audio.accepts(Path::new("x.ogg:payload")));
        for ext in [
            "exe", "cmd", "lnk", "url", "ps1", "vbs", "scr", "hta", "msc", "html", "m3u8",
        ] {
            assert!(!system_suffix(&PathBuf::from(format!("payload.{ext}"))));
        }
        assert!(system_suffix(Path::new("book.PDF")));
    }

    #[cfg(windows)]
    #[test]
    fn rejects_urls_unc_devices_and_stream_names_before_any_disk_access() {
        for p in [
            "https://example.invalid/a.mp4",
            r"\\example.invalid\test\a.mp4",
            r"\\?\UNC\example.invalid\test\a.mp4",
            r"\\.\NUL.ogg",
            r"C:A.ogg",
            r"C:\cache\voice.ogg:payload",
            r"file:///C:/test.mp4",
        ] {
            assert!(!local_path(Path::new(p)), "{p}");
        }
        assert!(local_path(Path::new(r"C:\cache\voice.ogg")));
        assert!(local_path(Path::new(r"\\?\C:\cache\voice.ogg")));
    }

    #[test]
    fn timestamp_handles_hours_and_invalid_values() {
        assert_eq!(stamp(62.8), "1:02");
        assert_eq!(stamp(3662.0), "1:01:02");
        assert_eq!(stamp(f64::NAN), "0:00");
    }
}
