use std::collections::{HashMap, HashSet};

use rune::el::{col, el, row, text, El};
use rune::{Color, Key, TextStyle};
use serde_json::{json, Value};
use unidtk_shell::widget::{Act, Theme, View};

use crate::Player;

const ROW_H: f32 = 58.0;
const ACTION_H: f32 = 28.0;
const DETAIL_H: f32 = 64.0;
const GAP: f32 = 5.0;
const NOTICE_H: f32 = 57.0;
const DEFAULT_DURATION: u64 = 30 * 60;
const STEP_DURATION: u64 = 5 * 60;
const STEP_OFFSET: u64 = 30 * 60;
const MAX_DURATION: u64 = 24 * 60 * 60;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Status {
    Queued,
    Resolving,
    Checking,
    AwaitingDuration,
    Downloading,
    Recording,
    Finalizing,
    Done,
    Partial,
    Error,
    Cancelled,
}

impl Status {
    fn read(value: &Value) -> Self {
        match value.as_str() {
            Some("resolving") => Self::Resolving,
            Some("checking") => Self::Checking,
            Some("awaiting_duration") => Self::AwaitingDuration,
            Some("downloading") => Self::Downloading,
            Some("recording") => Self::Recording,
            Some("finalizing") => Self::Finalizing,
            Some("done") => Self::Done,
            Some("partial") => Self::Partial,
            Some("error") => Self::Error,
            Some("cancelled") => Self::Cancelled,
            _ => Self::Queued,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Queued => "В очереди",
            Self::Resolving => "Получаем название…",
            Self::Checking => "Проверяем библиотеку…",
            Self::AwaitingDuration => "Выберите длительность записи",
            Self::Downloading => "Скачиваем треки",
            Self::Recording => "Записываем эфир",
            Self::Finalizing => "Сохраняем запись…",
            Self::Done => "Готово",
            Self::Partial => "Скачано частично",
            Self::Error => "Загрузка не удалась",
            Self::Cancelled => "Отменено",
        }
    }

    fn retryable(self) -> bool {
        matches!(self, Self::Partial | Self::Error | Self::Cancelled)
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Task {
    id: String,
    playlist_id: String,
    source: String,
    title: Option<String>,
    status: Status,
    progress: Option<f64>,
    total: Option<u64>,
    completed: u64,
    downloaded: u64,
    live: bool,
    duration: Option<u64>,
    ends_ago: u64,
    recorded: Option<f64>,
    current: Option<String>,
    message: Option<String>,
}

impl Task {
    fn read(value: &Value) -> Option<Self> {
        let status = Status::read(&value["status"]);
        Some(Self {
            id: string(value, "id")?.to_string(),
            playlist_id: string(value, "playlist_id").unwrap_or_default().to_string(),
            source: string(value, "source_url").unwrap_or_default().to_string(),
            title: string(value, "label")
                .filter(|title| !looks_like_url(title))
                .map(str::to_string),
            status,
            progress: value["progress_pct"]
                .as_f64()
                .filter(|value| value.is_finite())
                .map(|value| value.clamp(0.0, if status == Status::Done { 100.0 } else { 99.0 })),
            total: value["total"].as_u64(),
            completed: value["completed"].as_u64().unwrap_or(0),
            downloaded: value["downloaded"].as_u64().unwrap_or(0),
            live: value["kind"].as_str() == Some("live"),
            duration: value["record_seconds"].as_u64(),
            ends_ago: value["record_ends_ago"].as_u64().unwrap_or(0),
            recorded: value["recorded_seconds"]
                .as_f64()
                .filter(|value| value.is_finite()),
            current: string(value, "current")
                .filter(|title| !looks_like_url(title))
                .map(str::to_string),
            // The sync log line: what yt-dlp is doing right now or what the
            // finished run concluded ("Downloaded 5 track(s)", "Already in
            // archive", a failure reason). Shown for every status.
            message: string(value, "message")
                .map(|message| sanitize_detail(message).to_string()),
        })
    }

    fn title(&self) -> &str {
        self.title.as_deref().unwrap_or(match self.status {
            Status::Queued | Status::Resolving => "Получаем название…",
            _ if self.live => "Трансляция YouTube",
            _ => "Источник YouTube",
        })
    }

    fn cancellable(&self) -> bool {
        self.live
            && matches!(
                self.status,
                Status::Queued | Status::AwaitingDuration | Status::Recording
            )
    }

    fn summary(&self) -> String {
        match self.status {
            Status::Error | Status::Partial => {
                let generic = self.status.label();
                let reason = self.message.as_deref().and_then(error_summary);
                if self.status == Status::Partial {
                    format!("{generic} · {} треков", self.downloaded)
                } else {
                    reason.unwrap_or(generic).to_string()
                }
            }
            Status::Recording | Status::Finalizing | Status::Done if self.live => {
                let elapsed = self.recorded.unwrap_or(0.0).max(0.0) as u64;
                if self.status == Status::Done {
                    format!("{} · {}", self.status.label(), media_time(elapsed))
                } else if let Some(total) = self.duration {
                    format!(
                        "{} · {} / {}",
                        self.status.label(),
                        media_time(elapsed),
                        media_time(total)
                    )
                } else {
                    self.status.label().to_string()
                }
            }
            _ => match self.total {
                Some(total) if total > 0 => {
                    format!(
                        "{} · {}/{}",
                        self.status.label(),
                        self.completed.min(total),
                        total
                    )
                }
                _ => self.status.label().to_string(),
            },
        }
    }

    /// The download log line for the details view: the backend's own account of
    /// what happened (progress messages while running, the outcome when done).
    fn log_line(&self) -> Option<&str> {
        self.message.as_deref()
    }

    fn has_actions(&self) -> bool {
        self.status.retryable() || self.cancellable() || self.status == Status::AwaitingDuration
    }
}

fn string<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn looks_like_url(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn media_time(seconds: u64) -> String {
    let minutes = seconds / 60;
    if minutes >= 60 {
        format!("{}:{:02}:{:02}", minutes / 60, minutes % 60, seconds % 60)
    } else {
        format!("{minutes}:{:02}", seconds % 60)
    }
}

fn sanitize_detail(message: &str) -> String {
    message
        .split_whitespace()
        .map(|word| {
            let token = word.trim_matches(['"', '\'', '<', '>', '(', ')']);
            if token.contains("://") || token.contains('\\') || token.contains(".sqlite") {
                "…"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(360)
        .collect()
}

fn error_summary(message: &str) -> Option<&'static str> {
    let message = message.to_ascii_lowercase();
    if message.contains("valid http or https") {
        Some("Введите ссылку на видео или плейлист")
    } else if message.contains("timed out")
        || message.contains("timeout")
        || message.contains("stalled")
    {
        Some("Источник перестал отвечать")
    } else if message.contains("cookies")
        || message.contains("sign in")
        || message.contains("login")
    {
        Some("Проверьте вход в YouTube в браузере")
    } else if message.contains("failed to start")
        || message.contains("could not start")
        || message.contains("could not isolate")
        || message.contains("not found")
            && (message.contains("ffmpeg") || message.contains("yt-dlp"))
    {
        Some("Не удалось запустить инструмент загрузки")
    } else if message.contains("disk is full") || message.contains("no space") {
        Some("На диске закончилось место")
    } else if message.contains("permission denied")
        || message.contains("failed to create")
        || message.contains("could not write")
    {
        Some("Не удалось записать файл")
    } else if message.contains("connection was interrupted") {
        Some("Соединение с источником прервано")
    } else if message.contains("no playable audio") {
        Some("Не удалось сохранить звук эфира")
    } else if message.contains("unavailable")
        || message.contains("not available")
        || message.contains("no available")
        || message.contains("private")
    {
        Some("Источник или формат недоступен")
    } else {
        None
    }
}

pub struct EmptyPlaylist {
    pub playlist_id: String,
    pub title: String,
    pub source: Option<String>,
}

#[derive(Default)]
pub struct Queue {
    tasks: Vec<Task>,
    revision: Option<u64>,
    pub epoch: u64,
    pub view_generation: u64,
    pub scroll: f32,
    pub empty_playlist: Option<EmptyPlaylist>,
    pub form_error: Option<String>,
    pub pending_source: Option<String>,
    duration: HashMap<String, u64>,
    ends_ago: HashMap<String, u64>,
    details: Option<String>,
    actions: HashSet<String>,
    action_errors: HashMap<String, String>,
    scroll_target: Option<String>,
}

impl Queue {
    pub fn invalidate_view(&mut self) {
        self.view_generation = self.view_generation.wrapping_add(1);
        self.pending_source = None;
        self.scroll_target = None;
    }

    pub fn new_connection(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.revision = None;
        self.actions.clear();
        self.pending_source = None;
    }

    pub fn set_form_error(&mut self, error: &str) {
        self.form_error = Some(sanitize_detail(error));
        self.scroll = 0.0;
    }

    /// Returns whether a row changed and whether committed tracks warrant a library refresh.
    pub fn apply(&mut self, snapshot: &[Value]) -> (bool, bool) {
        let revision = snapshot.first().and_then(|row| row["revision"].as_u64());
        // An empty snapshot carries no revision but is authoritative: it clears the rows.
        if let (Some(current), Some(revision)) = (self.revision, revision) {
            if revision <= current {
                return (false, false);
            }
        }
        self.revision = revision;
        let mut next: Vec<_> = snapshot.iter().filter_map(Task::read).collect();
        // Stable ordering within each group keeps active work ahead of completed history.
        next.sort_by_key(|task| task.status == Status::Done);
        let refresh = next.iter().any(|task| {
            let previous = self.tasks.iter().find(|old| old.id == task.id);
            (task.status == Status::Done && previous.is_none_or(|old| old.status != Status::Done))
                || (task.downloaded > 0 && previous.is_none_or(|old| old.downloaded == 0))
                || (task.status == Status::Partial
                    && task.downloaded > 0
                    && previous.is_some_and(|old| old.status != Status::Partial))
        });
        let changed = self.tasks != next;
        self.tasks = next;
        self.duration
            .retain(|id, _| self.tasks.iter().any(|task| &task.id == id));
        self.action_errors
            .retain(|id, _| self.tasks.iter().any(|task| &task.id == id));
        self.resolve_scroll_target();
        (changed, refresh)
    }

    /// Drop the empty-card placeholder once a task row for that playlist is present.
    pub fn resolve_empty_playlist(&mut self) {
        let Some(empty) = &self.empty_playlist else {
            return;
        };
        let playlist_id = empty.playlist_id.clone();
        if self.tasks.iter().any(|task| task.playlist_id == playlist_id) {
            self.empty_playlist = None;
        }
    }

    pub fn latest_for_playlist(&self, playlist_id: &str) -> Option<String> {
        self.tasks
            .iter()
            .find(|task| task.playlist_id == playlist_id && task.status != Status::Done)
            .map(|task| task.id.clone())
    }

    pub fn scroll_to(&mut self, task_id: String) {
        self.scroll_target = Some(task_id);
        self.resolve_scroll_target();
    }

    fn resolve_scroll_target(&mut self) {
        let Some(target) = &self.scroll_target else {
            return;
        };
        let Some(index) = self.tasks.iter().position(|task| &task.id == target) else {
            return;
        };
        self.scroll = self.notice_height()
            + self.tasks[..index]
                .iter()
                .map(|task| self.row_height(task) + GAP)
                .sum::<f32>();
        self.scroll_target = None;
    }

    fn notice_height(&self) -> f32 {
        if self.form_error.is_some() || self.empty_playlist.is_some() {
            NOTICE_H + GAP
        } else {
            0.0
        }
    }

    fn row_height(&self, task: &Task) -> f32 {
        ROW_H
            + if task.has_actions() { ACTION_H } else { 0.0 }
            + if self.details.as_deref() == Some(task.id.as_str()) {
                DETAIL_H
            } else {
                0.0
            }
    }

    fn content_height(&self) -> f32 {
        self.notice_height()
            + if self.show_pending() {
                ROW_H + GAP
            } else {
                0.0
            }
            + self
                .tasks
                .iter()
                .map(|task| self.row_height(task) + GAP)
                .sum::<f32>()
    }

    fn show_pending(&self) -> bool {
        self.pending_source
            .as_deref()
            .is_some_and(|source| !self.tasks.iter().any(|task| task.source == source))
    }

    fn max_scroll(&self, viewport_h: f32) -> f32 {
        (self.content_height() - viewport_h).max(0.0)
    }

    pub fn scroll_by(&mut self, delta: f32, viewport_h: f32) -> bool {
        let max_scroll = self.max_scroll(viewport_h);
        let next = (self.scroll.clamp(0.0, max_scroll) + delta).clamp(0.0, max_scroll);
        if (next - self.scroll).abs() < 0.1 {
            return false;
        }
        self.scroll = next;
        true
    }

    fn duration_for(&self, task: &Task) -> u64 {
        self.duration
            .get(&task.id)
            .copied()
            .or(task.duration)
            .unwrap_or(DEFAULT_DURATION)
    }

    fn adjust_duration(&mut self, task_id: &str, next: u64) {
        self.duration
            .insert(task_id.to_string(), next.clamp(STEP_DURATION, MAX_DURATION));
    }

    /// How far before the live edge the chosen window ends.
    fn ends_ago_for(&self, task: &Task) -> u64 {
        self.ends_ago.get(&task.id).copied().unwrap_or(task.ends_ago)
    }

    fn adjust_ends_ago(&mut self, task_id: &str, next: u64) {
        self.ends_ago
            .insert(task_id.to_string(), next.min(MAX_DURATION));
    }

    fn command(&mut self, command: &'static str, id: String, args: Value, act: &mut Act<'_>) {
        if !self.actions.insert(id.clone()) {
            return;
        }
        self.action_errors.remove(&id);
        let epoch = self.epoch;
        let view_generation = self.view_generation;
        act.call(command, args, move |player: &mut Player, result, act| {
            let queue = &mut player.library.queue;
            if queue.epoch != epoch {
                return;
            }
            queue.actions.remove(&id);
            match result {
                Ok(value) => {
                    if command == "sync_retry" && queue.view_generation == view_generation {
                        if let Some(new_id) = value.as_str() {
                            queue.scroll_to(new_id.to_string());
                        }
                    }
                    player.library.fetch_sync_tasks(act);
                }
                Err(error) => {
                    queue.action_errors.insert(id, sanitize_detail(&error));
                }
            }
            if player.library.add_view {
                act.redraw();
            }
        });
        act.redraw();
    }
}

fn queue_button(
    v: &View<'_>,
    key: String,
    caption: &str,
    handler: impl Fn(&mut Player, &mut Act<'_>) + 'static,
) -> El {
    row()
        .key(key)
        .h(23.0)
        .px(7.0)
        .radius(6.0)
        .items_center()
        .justify_center()
        .fill(v.ink.alpha(0.06))
        .border(1.0, v.ink.alpha(0.13))
        .hover(v.ink.alpha(0.13))
        .focusable(true)
        .focus_ring(1.0, 1.0, v.theme.accent)
        .child(
            text(caption.to_string())
                .font(font(v, 10.0, 500.0))
                .color(v.ink)
                .single_line(),
        )
        .on_press_tx(v.on::<Player>(handler))
}

fn font(v: &View<'_>, size: f32, weight: f32) -> TextStyle {
    TextStyle::new(size, weight)
        .family(Theme::family(v.theme.font_body))
        .lh_normal()
}

fn progress_bar(v: &View<'_>, progress: Option<f64>, color: Color) -> El {
    let track = row()
        .w_full()
        .h(4.0)
        .clip_rounded(2.0)
        .fill(v.ink.alpha(0.17));
    let Some(fraction) = progress.map(|pct| (pct / 100.0) as f32) else {
        return track;
    };
    if fraction <= 0.0 {
        return track;
    }
    let fill = el().h(4.0).radius(2.0).fill(color);
    if fraction >= 1.0 {
        track.child(fill.w_full())
    } else {
        track
            .child(fill.grow(fraction))
            .child(el().grow(1.0 - fraction))
    }
}

fn task_row(queue: &Queue, task: &Task, v: &View<'_>) -> El {
    let id = &task.id;
    let key = |name: &str| format!("hit:mp3-queue-{name}:{}:{id}", v.id);
    let status_color = match task.status {
        Status::Error => v.theme.status_error,
        Status::Partial => v.theme.status_warn,
        // Done is a success: green, not the accent (which reads as a problem).
        Status::Done => v.theme.status_ok,
        _ => v.theme.accent,
    };
    let pending = queue.actions.contains(id);
    let failed = matches!(task.status, Status::Error | Status::Partial);
    let failure_reason = failed.then(|| {
        task.message
            .as_deref()
            .and_then(error_summary)
            .unwrap_or_else(|| task.message.as_deref().unwrap_or("Причина неизвестна"))
    });
    let summary = queue
        .action_errors
        .get(id)
        .map(|error| {
            error_summary(error)
                .unwrap_or("Действие не удалось")
                .to_string()
        })
        .unwrap_or_else(|| task.summary());
    let progress = task
        .progress
        .map(|pct| format!("{}%", pct.round() as i64))
        .unwrap_or_default();
    let show_details = queue.details.as_deref() == Some(id.as_str());
    let task_id = id.clone();
    // One info line carries everything: the status summary (or the failure
    // reason, so a failed row explains itself without unfolding details), the
    // percent, and the track currently being downloaded.
    let running = task
        .current
        .as_deref()
        .filter(|title| Some(*title) != task.title.as_deref());
    let mut info_text = String::new();
    match failure_reason {
        Some(reason) => {
            info_text.push_str(reason);
            if task.status == Status::Partial && task.downloaded > 0 {
                info_text.push_str(&format!(" · {} треков скачано", task.downloaded));
            }
        }
        None => info_text.push_str(&summary),
    }
    if let Some(track) = running {
        info_text.push_str(&format!(" · {track}"));
    }
    let mut info_row = row().w_full().items_center().gap(6.0).child(
        text(info_text)
            .grow(1.0)
            .min_w(0.0)
            .font(font(v, 10.0, 400.0))
            .color(v.ink)
            .single_line()
            .truncate(),
    );
    if !progress.is_empty() {
        info_row = info_row.child(
            text(progress)
                .font(font(v, 11.0, 600.0))
                .color(v.ink)
                .single_line(),
        );
    }
    let detail_button = queue_button(
        v,
        key("details"),
        if show_details {
            "Свернуть"
        } else {
            "Детали"
        },
        move |p, act| {
            let queue = &mut p.library.queue;
            queue.details =
                (queue.details.as_deref() != Some(task_id.as_str())).then(|| task_id.clone());
            act.redraw();
        },
    );
    let mut body = col()
        .key(format!("mp3-queue-task:{}:{id}", v.id))
        .w_full()
        .h(queue.row_height(task))
        .px(9.0)
        .py(5.0)
        .gap(3.0)
        .radius(8.0)
        .fill(v.ink.alpha(0.04))
        .border(1.0, status_color.alpha(0.24))
        .child(
            text(task.title().to_string())
                .font(font(v, 12.0, 600.0))
                .color(v.ink)
                .w_full()
                .single_line()
                .truncate(),
        )
        .child(info_row)
        .child(progress_bar(v, task.progress, status_color));

    if task.has_actions() {
        let mut actions = row().w_full().gap(4.0).items_center().h(ACTION_H - GAP);
        if pending {
            actions = actions.child(
                text("Выполняется…")
                    .font(font(v, 10.0, 400.0))
                    .color(v.ink)
                    .single_line(),
            );
        } else {
            if task.status == Status::AwaitingDuration {
                let seconds = queue.duration_for(task);
                let back = queue.ends_ago_for(task);
                let task_id = id.clone();
                actions = actions.child(queue_button(
                    v,
                    key("ends-ago-less"),
                    "◀",
                    move |p, act| {
                        p.library
                            .queue
                            .adjust_ends_ago(&task_id, back.saturating_sub(STEP_OFFSET));
                        act.redraw();
                    },
                ));
                actions = actions.child(
                    text(format!("назад {}", media_time(back)))
                        .font(font(v, 10.0, 500.0))
                        .color(v.ink)
                        .single_line(),
                );
                let task_id = id.clone();
                actions = actions.child(queue_button(
                    v,
                    key("ends-ago-more"),
                    "▶",
                    move |p, act| {
                        p.library
                            .queue
                            .adjust_ends_ago(&task_id, back.saturating_add(STEP_OFFSET));
                        act.redraw();
                    },
                ));
                let task_id = id.clone();
                actions = actions.child(queue_button(
                    v,
                    key("duration-less"),
                    "−",
                    move |p, act| {
                        p.library
                            .queue
                            .adjust_duration(&task_id, seconds.saturating_sub(STEP_DURATION));
                        act.redraw();
                    },
                ));
                actions = actions.child(
                    text(format!("{} мин", seconds / 60))
                        .font(font(v, 10.0, 500.0))
                        .color(v.ink)
                        .single_line(),
                );
                let task_id = id.clone();
                actions =
                    actions.child(queue_button(v, key("duration-more"), "+", move |p, act| {
                        p.library
                            .queue
                            .adjust_duration(&task_id, seconds.saturating_add(STEP_DURATION));
                        act.redraw();
                    }));
                let task_id = id.clone();
                actions = actions.child(queue_button(
                    v,
                    key("record"),
                    "Записать",
                    move |p, act| {
                        p.library.queue.command(
                            "sync_record",
                            task_id.clone(),
                            json!({
                                "taskId": task_id,
                                "durationSeconds": seconds,
                                "endsAgoSeconds": back,
                            }),
                            act,
                        );
                    },
                ));
            }
            if task.cancellable() {
                let task_id = id.clone();
                actions = actions.child(queue_button(
                    v,
                    key("cancel"),
                    "Отменить",
                    move |p, act| {
                        p.library.queue.command(
                            "sync_cancel",
                            task_id.clone(),
                            json!({ "taskId": task_id }),
                            act,
                        );
                    },
                ));
            } else if task.status.retryable() {
                let task_id = id.clone();
                actions = actions.child(queue_button(
                    v,
                    key("retry"),
                    "Повторить",
                    move |p, act| {
                        p.library.queue.command(
                            "sync_retry",
                            task_id.clone(),
                            json!({ "taskId": task_id }),
                            act,
                        );
                    },
                ));
            }
        }
        body = body.child(actions);
    }

    body = body.child(
        row()
            .w_full()
            .items_center()
            .justify_between()
            .child(detail_button),
    );

    if show_details {
        // The details line is the download log: the backend's own report
        // (progress messages, the outcome of the run, or the failure reason).
        // Without a log entry the source URL stands in.
        let log = queue
            .action_errors
            .get(id)
            .map(String::as_str)
            .or(task.log_line());
        body = body.child(
            col()
                .w_full()
                .h(DETAIL_H - GAP)
                .clip_rounded(2.0)
                .gap(3.0)
                .child(
                    text(log.unwrap_or(&task.source).to_string())
                        .font(font(v, 10.0, 400.0))
                        .color(v.ink)
                        .wrap_anywhere(),
                )
                .child(
                    text(if log.is_some() {
                        task.source.clone()
                    } else {
                        String::new()
                    })
                    .font(font(v, 9.0, 400.0))
                    .color(v.ink)
                    .single_line()
                    .truncate(),
                ),
        );
    }
    body
}

pub fn view(queue: &Queue, viewport_h: f32, v: &View<'_>) -> El {
    let mut list = col().w_full().gap(GAP).pr(5.0);
    if let Some(error) = &queue.form_error {
        list = list.child(
            col()
                .w_full()
                .h(NOTICE_H)
                .px(9.0)
                .py(7.0)
                .gap(4.0)
                .radius(8.0)
                .border(1.0, v.theme.status_error.alpha(0.52))
                .clip_rounded(8.0)
                .child(
                    text(error_summary(error).unwrap_or("Не удалось поставить задачу в очередь"))
                        .font(font(v, 11.0, 600.0))
                        .color(v.ink)
                        .single_line()
                        .truncate(),
                )
                .child(
                    text(error.clone())
                        .font(font(v, 10.0, 400.0))
                        .color(v.ink)
                        .wrap_anywhere(),
                ),
        );
    } else if let Some(playlist) = &queue.empty_playlist {
        let mut footer = row().w_full().gap(5.0).items_center().child(
            text("Нет скачанных треков")
                .grow(1.0)
                .font(font(v, 10.0, 400.0))
                .color(v.ink)
                .single_line(),
        );
        if let Some(source) = &playlist.source {
            let source = source.clone();
            footer = footer.child(queue_button(
                v,
                format!("hit:mp3-empty-retry:{}", v.id),
                "Повторить",
                move |p, act| {
                    p.library.submit_source(source.clone(), act);
                },
            ));
        }
        list = list.child(
            col()
                .w_full()
                .h(NOTICE_H)
                .px(9.0)
                .py(6.0)
                .gap(3.0)
                .radius(8.0)
                .border(1.0, v.ink.alpha(0.16))
                .child(
                    text(playlist.title.clone())
                        .font(font(v, 12.0, 600.0))
                        .color(v.ink)
                        .single_line()
                        .truncate(),
                )
                .child(footer),
        );
    }
    if queue.show_pending() {
        list = list.child(
            col()
                .w_full()
                .h(ROW_H)
                .px(9.0)
                .py(7.0)
                .gap(5.0)
                .radius(8.0)
                .fill(v.ink.alpha(0.04))
                .border(1.0, v.ink.alpha(0.16))
                .child(
                    text("Получаем название…")
                        .font(font(v, 12.0, 600.0))
                        .color(v.ink)
                        .single_line(),
                ),
        );
    }
    for task in &queue.tasks {
        list = list.child(task_row(queue, task, v));
    }
    let max = queue.max_scroll(viewport_h);
    let scroll = queue.scroll.clamp(0.0, max);
    let mut viewport = el()
        .w_full()
        .h(viewport_h)
        .clip_rounded(0.0)
        .child(el().w_full().offset(0.0, -scroll).child(list));
    if max > 0.0 {
        let thumb_h = (viewport_h * viewport_h / (max + viewport_h)).max(12.0);
        viewport = viewport.child(
            el().absolute(v.frame.w - 25.0, (viewport_h - thumb_h) * scroll / max)
                .w(3.0)
                .h(thumb_h)
                .radius(2.0)
                .fill(v.ink.alpha(0.38)),
        );
        viewport = viewport
            .key(format!("hit:mp3-queue-scroll:{}", v.id))
            .label("Очередь загрузок")
            .focusable(true)
            .focus_ring(1.0, 1.0, v.theme.accent)
            .on_key(v.on_input_key::<Player>(move |p, event, act| {
                let delta = match event.key {
                    Key::Up => -32.0,
                    Key::Down => 32.0,
                    Key::PageUp => -viewport_h,
                    Key::PageDown => viewport_h,
                    Key::Home => -max,
                    Key::End => max,
                    _ => return false,
                };
                if p.library.queue.scroll_by(delta, viewport_h) {
                    act.redraw();
                }
                true
            }));
    }
    viewport
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_offset_starts_from_the_task_and_is_clamped() {
        let mut queue = Queue::default();
        queue.apply(&[json!({
            "id": "task",
            "revision": 1,
            "status": "awaiting_duration",
            "kind": "live",
            "record_ends_ago": 3600,
        })]);
        let task = queue.tasks[0].clone();
        assert_eq!(queue.ends_ago_for(&task), 3600);
        queue.adjust_ends_ago("task", STEP_OFFSET);
        assert_eq!(queue.ends_ago_for(&task), STEP_OFFSET);
        // Never further back than the 24 h ceiling.
        queue.adjust_ends_ago("task", u64::MAX);
        assert_eq!(queue.ends_ago_for(&task), MAX_DURATION);
        // And a user can return to the live edge.
        queue.adjust_ends_ago("task", 0);
        assert_eq!(queue.ends_ago_for(&task), 0);
    }

    #[test]
    fn old_snapshot_cannot_restore_a_url_or_a_lower_percent() {
        let mut queue = Queue::default();
        assert!(queue.apply(&[json!({
            "id": "task", "revision": 2, "label": "Lofi Radio", "status": "recording", "progress_pct": 43
        })]).0);
        assert_eq!(
            queue.apply(&[json!({
                "id": "task", "revision": 1, "label": "https://example.com", "status": "resolving"
            })]),
            (false, false)
        );
        assert_eq!(queue.tasks[0].title(), "Lofi Radio");
        assert_eq!(queue.tasks[0].progress, Some(43.0));
    }

    #[test]
    fn publication_refreshes_the_library_on_the_first_track_and_completion() {
        let mut queue = Queue::default();
        let task = |revision: u64, status: &str, downloaded: u64| json!({ "id": "task", "revision": revision, "status": status, "downloaded": downloaded });
        assert_eq!(queue.apply(&[task(1, "downloading", 0)]), (true, false));
        assert_eq!(queue.apply(&[task(2, "downloading", 1)]), (true, true));
        assert_eq!(queue.apply(&[task(2, "downloading", 1)]), (false, false));
        assert_eq!(queue.apply(&[task(3, "done", 1)]), (true, true));
    }

    #[test]
    fn an_empty_snapshot_clears_the_queue() {
        let mut queue = Queue::default();
        assert!(queue.apply(&[json!({ "id": "task", "revision": 2, "status": "done" })]).0);
        assert_eq!(queue.tasks.len(), 1);
        assert!(queue.apply(&[]).0);
        assert!(queue.tasks.is_empty());
    }

    #[test]
    fn a_missing_capture_tool_gets_a_specific_summary() {
        assert_eq!(
            error_summary("Could not start FFmpeg"),
            Some("Не удалось запустить инструмент загрузки")
        );
        assert_eq!(
            error_summary("yt-dlp was not found"),
            Some("Не удалось запустить инструмент загрузки")
        );
    }

    #[test]
    fn masks_undiscovered_titles_and_signed_detail_urls() {
        let task = Task::read(&json!({
            "id": "x",
            "label": "https://youtube.com/watch?v=123",
            "message": "Requested format is not available (https://host.invalid/chunk?token=secret)",
            "status": "error",
            "progress_pct": 100,
        })).unwrap();
        assert_eq!(task.title(), "Источник YouTube");
        assert_eq!(task.progress, Some(99.0));
        assert_eq!(task.summary(), "Источник или формат недоступен");
        assert!(!task.message.unwrap().contains("secret"));
    }

    #[test]
    fn the_download_log_is_kept_for_every_status() {
        let task = Task::read(&json!({
            "id": "x",
            "status": "done",
            "message": "Downloaded 5 track(s)",
        }))
        .unwrap();
        assert_eq!(task.log_line(), Some("Downloaded 5 track(s)"));
        // Live progress messages ride along too.
        let task = Task::read(&json!({
            "id": "y",
            "status": "downloading",
            "message": "Already in archive",
        }))
        .unwrap();
        assert_eq!(task.log_line(), Some("Already in archive"));
    }

    #[test]
    fn a_failed_task_exposes_a_short_reason() {
        // A mapped reason: short, human, no raw tool output.
        let task = Task::read(&json!({
            "id": "x",
            "status": "partial",
            "message": "Partial sync: 2 track(s) downloaded; the rest failed and will be retried: Could not start FFmpeg",
            "downloaded": 2,
        }))
        .unwrap();
        let mapped = task
            .message
            .as_deref()
            .and_then(error_summary)
            .unwrap();
        assert!(mapped.chars().count() < 60, "{mapped}");
        // An unmapped reason falls back to the sanitized raw message.
        let task = Task::read(&json!({
            "id": "y",
            "status": "error",
            "message": "yt-dlp exited with status 1: some failure detail",
        }))
        .unwrap();
        let fallback = task
            .message
            .as_deref()
            .and_then(error_summary)
            .unwrap_or_else(|| task.message.as_deref().unwrap_or("Причина неизвестна"));
        assert!(!fallback.is_empty());
    }
}
