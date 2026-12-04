# Native MP3 Player Downloads Plan

This plan covers YouTube Live recording, the download queue, and playlist cards in the native Rune MP3 player on `rune-transition`. The player backend owns source detection, downloads, and library writes. The Rune widget owns the form, queue, error messages, and playback actions.

## Reproduced behavior

- The installed widget accepted the Lofi Girl live URL and reported `error 20%`. No audio file was saved. `run_incremental_snapshot` sets 20% before starting the child process, so the number represents an internal phase marker. Repeating the widget's audio-only format selector returned `Requested format is not available`. The formats listed for that run were HLS variants containing both video and audio. A separate test captured 12 seconds through FFmpeg and produced a playable M4A containing one AAC audio stream. [Download code](../../modules/mp3-player/rust/sync/sync.rs)
- `start_url` creates the playlist before starting the task. Source analysis later obtains the title and updates the playlist metadata, but the task keeps the original label. The native queue renders only four single-line summaries and omits the stored error detail. The failed live attempt left a named library card with zero tracks. [Download code](../../modules/mp3-player/rust/sync/sync.rs) · [Queue view](../../modules/mp3-player/native/library.rs) · [Task labels](../../modules/mp3-player/native/logic.rs)
- A click on an empty playlist currently requests its tracks. An empty response produces an informational toast, while a failed request produces a separate error toast. During the request, other cards are drawn at 40% opacity, including their titles. The pressed card scales its title with its cover. The selected title's disappearance still needs a frame-by-frame reproduction. [Playback action](../../modules/mp3-player/native/lib.rs) · [Library cards](../../modules/mp3-player/native/library.rs)

## Source detection and live recording

1. Resolve supported YouTube and YouTube Music links on a worker. Accept HTTP(S) URLs, treat each as a positional argument to `yt-dlp`, and canonicalize the source ID for deduplication. Use extractor metadata to distinguish a playlist, a regular video, an active live broadcast, and a completed replay. Active broadcasts can also have `/watch` URLs.
2. Keep the normal playlist path incremental. Reuse completed local tracks, download missing entries, and keep existing playlist names and links during failed retries. A regular video or completed replay uses the normal finite download path.
3. For an active broadcast, show the resolved title and a duration control, with a proposed default of 30 minutes. The recording starts from the current broadcast position after the user confirms. `--live-from-start` is experimental. Promote it to a user-facing option only after an independent capture test verifies the available history and finite stopping behavior.
4. Prefer an audio-only format when available. Fall back to a muxed HLS variant with sound and extract its audio with FFmpeg. Copy compatible AAC into M4A where possible. Report a missing tool or incompatible format as a specific task error. Give each completed recording its own track ID and output path so a later recording of the same broadcast can coexist.
5. Track recorded media time from machine-readable FFmpeg output. Limit the capture by the selected media duration and apply a separate timeout for stalled input. Give the worker ownership of its child processes, including FFmpeg, so cancellation and timeout affect only that recording. Limit concurrent live work so it leaves capacity for normal playlist sync.
6. Start recordings from a user action. Existing and future live sources are excluded from periodic playlist sync, including legacy `/live` entries and active streams resolved from `/watch` URLs.

## Queue states and progress

Keep the URL field at the top of **Добавить**. On submit, add a queue row immediately with a neutral label such as **Получаем название…**. Replace it with the resolved playlist, video, or stream title. Keep the source address in expandable details.

| State | What the row shows |
| :--- | :--- |
| Queued or resolving | A short state label and an indeterminate indicator while no total is available |
| Awaiting recording duration | The stream title, duration control, and start action |
| Downloading a playlist | Whole-queue percentage, completed and total tracks, and the title of the current track when known |
| Recording a live stream | Recorded and requested media time, a percentage, and a cancel action |
| Finalizing | A clear indication that the file is being prepared and added to the library |
| Completed | 100% and the number of available tracks or the saved recording |
| Failed, partially completed, or cancelled | A plain-language summary, expandable details when available, and a retry action where appropriate |

For playlist tasks, compute progress from resolved work items and the current item's fraction. Include reused tracks in the resolved count. Keep the reported percentage monotonic within each attempt, and reserve 100% for a completed result. Partial completion retains playable tracks and identifies the unfinished work.

Show the queue in a vertically scrollable region below the fixed form. Key each row by task ID to preserve focus and scroll position as titles and progress change. Keep active and failed tasks accessible and bound the retained completed history. Use clear app-level error text for an unavailable source, browser session failure, missing tool, timeout, or a local write or finalization failure. Sanitize and bound technical details before sending them to the widget. Local cookie paths and signed media URLs stay out of task details.

## Task ownership and IPC

- Use the existing MP3 module UI door and `sync-tasks` event. Queue submission returns promptly. Resolve and download on background workers. Keep start, retry, and cancellation on the UI door, following [ipc.socket-read-only](../reference/ipc.md#r-ipc.socket-read-only) and [kernel.no-blocking-main-thread](../reference/kernel.md#r-kernel.no-blocking-main-thread).
- Reserve an active source atomically and give each retry a unique attempt ID. Ignore late updates from a cancelled, superseded, or completed attempt. A second submit while an equivalent task is active opens that task. A deliberate new recording after completion creates a new file.
- Publish sequence-aware queue snapshots. Reopening the overlay or reconnecting uses the latest available snapshot. A delayed poll or submit reply cannot replace newer progress or clear a newly entered URL. Coalesce percentage updates and send phase changes and terminal states promptly. Queue changes should cause no additional idle redraws when the queue is hidden or empty. [Shell redraw contract](../reference/shell.md#r-shell.redraw-on-change)

## Library publication and empty cards

Write temporary media to a staging location outside the normal library scan. Validate that the finished file contains playable audio, then move it to the library on the same volume. Commit the first track, playlist record, and link in a single module-store batch. Make recovery after a crash between the file move and the database commit idempotent, and recover only finalized outputs. The queue reports completion after the file and its library entry are ready. [Library storage](../../modules/mp3-player/rust/library/db.rs) · [Module storage rules](../reference/storage.md)

Keep legacy empty entries readable and compatible with the stored playlist format. Clicking an empty card opens its task or an inline empty state with a retry action when a source is available. Retrying the existing failed live item should reuse its library container. If the capture is cancelled or fails before any playable track is available, its new task remains in the queue without publishing an empty card. An interrupted live capture can be retried manually after restart.

Key playlist cards by playlist ID. Keep the title at its normal theme contrast during hover, press, loading, and error. Apply feedback to the cover, border, or loading indicator. Preserve the rename control, context menu, and keyboard focus. [Theme contrast rules](../reference/desk.md#r-theme.contrast) · [Widget identity](../reference/shell.md#r-shell.widget-identity)

## Implementation order

1. Define the task states, progress rules, identity, and first-track library write. Cover duplicate submissions, late events, and old empty playlist records with focused regression checks.
2. Add source detection and bounded live capture. Verify format fallback, FFmpeg progress reporting, clean cancellation, and finalization using a deterministic fixture before running a short test against the original live URL.
3. Update the native queue, error details, and library card interaction. Keep task state independent of the overlay so closing and reopening **Добавить** does not interrupt a running recording.
4. Verify the complete flow with the native host. Update the relevant module documentation and session record during implementation.

## Implementation status

### Implemented in the Rune worktree

- [x] Queue orchestration detects active broadcasts and waits for a duration. It deduplicates equivalent active tasks, tracks progress across the task, and publishes revisioned snapshots. The UI command table now supports recording, cancellation, and retry.
- [x] The capture worker resolves a playable audio or muxed stream, tracks FFmpeg media time, and validates the resulting AAC file. On Windows it puts each child into a private job before execution so cancellation affects only that recording.
- [x] The native form has a scrollable queue with metadata titles, a progress bar, Russian states, expandable errors, and recording controls. Empty cards open the queue or offer a retry. Playlist cards use stable IDs and their titles stay outside the press and dimming effects.
- [x] A new playlist and its first usable track publish in one library batch. A recovery journal handles a finalized recording after interruption. Normal sync applies the source ordering in one batch after success, so a failed retry preserves the previous links.
- [x] Added regression tests for queue revisions, task labels, process handling, library recovery, and playlist ordering. Added a separate opt-in smoke test for a 12-second recording through the backend queue and a temporary library. Updated the native download instructions in the [MP3 player chapter](../modules/mp3-player.md).

### Verification completed

- [x] `udtk doctor -check`, `udtk doc --check`, and `git diff --check` passed.
- [x] The capture worker's `yt-dlp` selection and FFmpeg arguments recorded 8.03 seconds from the original Lofi Girl URL to a temporary file. FFprobe reported one AAC stream.
- [x] The ordinary `yt-dlp` arguments downloaded a two-second loopback fixture and reported intermediate progress and the path to the final M4A. Normal playlist sync still accepts existing `yt-dlp` configuration.
- [x] Playback test configuration is isolated: `ConfigStore::load_or_default` and every test config now build in `%TEMP%` through `AppConfig::for_test`, so a test build neither reads nor writes `%LOCALAPPDATA%\UniDTK\config.toml` or the music folder.
- [x] Release test suites: `unidtk-mod-mp3-player` 84 passed / 1 ignored (the opt-in live test), `unidtk-native-mp3-player` 29 passed. A stale `scroll_by` test call was fixed for the new three-argument signature.
- [x] The opt-in live-source test passed through the compiled backend queue and a temporary library: 1 passed in 33 s, recording 12 s of the live `rFZHOHl-L8A` broadcast to a published M4A.
- [x] Independent diff review findings fixed: O(n²) append positioning (a large first sync no longer rescans every link), recovery journal discarded when its playlist is deleted, an empty queue snapshot can clear the rows, the capture-tool error summary understands "Could not start …", the empty-card notice disappears when its task row arrives, the library refreshes when the popup is closed with the X during a commit, and the stale "archive is up to date" wording is gone. Dead helpers (`link_track_to_playlist`, `prune_playlist_tracks`, `ConfigStore::archive_path`) were removed.

### Verification pending

- [x] After an approved installation window, the changed widget was verified in the native runtime: the queue renders resolved titles, whole-task progress and expandable details; the legacy empty **lofi hip hop radio** card opens its inline empty state with **Повторить**; the retry resolves the live source, shows the 30-minute duration control, starts a capture, reports **Записываем эфир · 0:00 / 30:00**, and **Отменить** stops it (row becomes **Отменено** with **Повторить**, no `ffmpeg`/`yt-dlp` processes left). Screenshots: `unidtk_host_2026-12-04_00-1*.png`/`00-2*.png`.
- [x] Playback verified live: `player_status` reported `running: true` / `status: playing` with `time_pos` advancing, and the card drew the cover, the title pill and the audio arcs. Both built-in themes were screenshotted with the player running (`unidtk_host_2026-12-04_17-5*.png`): the title pill keeps `v.ink` and lives outside the press/hover transform, and playlist tiles use a hover overlay with no `press_scale`, so a press does not scale or dim the title (code-verified in `card.rs` and `library.rs`).

## Acceptance checks

| Scenario | Expected result |
| :--- | :--- |
| Original Lofi Girl link | The row displays the stream title, duration, and live progress. A short capture produces a playable M4A. The library can play it after finalization. |
| Existing YouTube Music playlist | Existing files are reused, missing tracks are fetched, and progress describes the whole task. A long live recording leaves capacity for this sync. |
| New source fails before its first track | The queue shows a readable reason and retry action. The library exposes no new empty card. |
| Legacy empty playlist | Clicking gives a useful empty or pending state. Retry uses its source and preserves the existing card. |
| Cancellation and relaunch | Cancelling a queued or active capture releases its slot and terminates its own children. No temporary file is playable or published. An interrupted capture waits for manual retry. |
| Duplicate submit or reconnect | The queue shows one active task per equivalent request. Late snapshots cannot roll back its title or progress. |
| Long titles and error text | Titles remain readable while pressed and after release. Verify Classic and Sea Glass, keyboard navigation, scrolling, and common Windows DPI settings. |

Run pre-install checks in isolation from the installed app and its data. Check documentation links with `udtk doc --check`. During the authorized live verification window, inspect the native tree and screenshot, verify playback, and compare kernel IPC latency, CPU, and Working Set at idle and during a capture. The release install is a separate approval because `udtk build` stops and restarts the installed app and can interrupt the active VPN. Leave the active VPN and its settings as they are during planning and isolated checks.
