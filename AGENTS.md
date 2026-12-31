# UniDTK — Instructions for AI Agents (AGENTS.md)

> **Purpose of this document:** The working protocol for all AI agents in the `UniDTK` repository (Unified Desktop Täglich Kit): mandatory architectural standards, the end-of-task verification and user-perspective QA gate via the `udtk` CLI, live debugging commands, and pointers to the normative reference.

---

## 1. Core principles of work

1. **Start from the master doc and normative reference:**
   - **Study [`docs/status.md`](docs/status.md) mandatorily** at the start of a task — it is the single entry point with the current state and the reading table. Reading the full historical [`docs/sessions.md`](docs/sessions.md) at the start is forbidden; when historical context is needed, read only a line slice of the latest sessions.
   - Read the owning chapter in [`docs/reference/`](docs/reference/README.md) before modifying any contract or subsystem it governs.

2. **Carry the task to the end, do not stop halfway:**
   - Investigate root causes directly in the codebase, logs, Win32 interfaces, and native Rune host — never patch over symptoms.
   - Do not ask for confirmation on routine intermediate steps (running tests, checking compilation, building, running CLI diagnostics).

3. **Ask the user on debatable or ambiguous points:**
   - Whenever requirements, UX behavior, visual trade-offs, scope boundaries, or edge cases are genuinely debatable or underspecified, **stop and ask the user** instead of silently guessing or making unilateral product decisions.

4. **Hard ban on superficial verification and premature handoff ("Compiling is not done"):**
   - A successful compilation or passing unit tests **NEVER means** the task is done.
   - It is **strictly forbidden** to hand off a solution or claim completion to the user without completing the full architectural compliance audit, canonical live build, CLI diagnostics, and user-perspective QA gate in Section 2.2.
   - Direct calls to raw utilities such as `cargo check`, `cargo test`, or `node --check` are forbidden. All end-to-end diagnostics go through the single canonical CLI bridge (`udtk doctor`, including `udtk doctor -check` and `udtk doctor -test`). Node.js is entirely absent from the runtime and the CLI.

---

## 2. Mandatory UniDTK architectural standards & completion gate

### 2.1 Non-negotiable architectural rules

Every change in `UniDTK` must strictly follow the project architecture (see [`docs/reference/`](docs/reference/README.md) for the full normative contracts):

1. **Strict architectural boundaries — invisible core & isolated vertical-slice modules:**
   - Keep the core and shell module-agnostic (`r[kernel.core-invisible]`, `r[shell.widget-contract]`, `r[shell.widget-identity]`): never hardcode module IDs, behavior, or layout special cases in `core/kernel/` or `core/desktop/`.
   - Every feature lives in its vertical slice under `modules/<id>/` (`r[modules.vertical-slice]`, `r[modules.compiled-crates]`) and talks only through `unidtk-api` and `unidtk_shell::widget` (`r[modules.contract-only]`).
   - **Zero module-to-module dependencies** (`r[modules.no-module-to-module]`): a module must never import, call, or borrow UI/styles/state from another module. Shared capabilities belong in `core/`.
   - Commands, settings, metadata, and lifecycle follow the module contracts (`r[modules.command-table]`, `r[modules.settings-contract]`, `r[modules.metadata]`, `r[modules.lifecycle]`, `r[modules.idempotent]`, `r[modules.states]`).

2. **Every popup, overlay, modal, menu, and pane transition MUST go through the surface manager (`surface::Morph`):**
   - **Zero ad-hoc popups, separate animation timelines, or hardcoded animation milliseconds** (`r[shell.one-morph]`, `r[motion.clip-morph]`, `r[motion.no-hardcoded-ms]`, `r[motion.canonical-tokens]`, `r[motion.reduced-motion]`).
   - Every card expansion, floating overlay (`Act::open_overlay`, `Act::open_canvas_overlay`), inner popup / dropdown / context menu / modal (`Act::open_popup`), and opaque pane transition (`Act::open_transition`) must be driven by the shell's unified `surface::Morph` engine (`View::morph`, `surface::clip_el`, `surface::project_origin`).
   - Surfaces open from their real trigger/hitbox origin (no content scaling — clip-morph only, with `View::fly` for shared parts per `r[motion.shared-flight]`), reverse smoothly mid-flight (`r[motion.reversal]`), obey the single LIFO close stack for `Escape` and outside clicks (`r[motion.lifo-stack]`), never reset widget positions or state (`r[motion.widget-integrity]`), use non-blocking Undo toasts instead of blocking dialogs (`r[desk.no-blocking-dialogs]`), and keep interactive/painted elements inside `HIT_KEYS` (`card:`, `widget:`, `hit:`) so `SetWindowRgn` never clips them (`r[shell.window-region]`).

3. **Design strictly through shared tokens and theme contracts:**
   - **Zero hardcoded colors, radii, blurs, shadows, optics, or font stacks** inside widgets or controls (`r[theme.tokens-only]`, `r[theme.module-contracts]`, `r[theme.widget-variants]`, `r[theme.per-theme-colors]`).
   - Every visual property must come from the active `Theme` / `Look` tokens, preserve WCAG AA readability (`>= 4.5:1`, `r[theme.contrast]`) across **both** built-in themes (Nothing Classic and Sea Glass) and custom themes, and never reset widget coordinates or live state on geometry/display relayout (`r[desk.positions]`, `r[desk.relayout-not-reset]`).

4. **Storage, IPC, main-thread & install invariants:**
   - Never block the main/UI thread (`r[kernel.no-blocking-main-thread]`); declare slow commands `long` (`r[ipc.long-commands-off-thread]`).
   - All persistent data goes through the `redb` storage contracts (`r[storage.redb-only]`, `r[storage.two-files]`, `r[storage.no-raw-db]`, `r[storage.log-queue]`).
   - One command contract, read-only socket door vs. authenticated WS UI door (`r[ipc.one-contract]`, `r[ipc.socket-read-only]`, `r[ipc.host-inspector]`).
   - `C:\Program Files\UniDTK` is read-only at runtime; all mutable user data lives under `%LOCALAPPDATA%` via `unidtk_api::paths`, with zero hardcoded absolute paths and a single release build command (`r[install.program-files-read-only]`, `r[install.data-in-localappdata]`, `r[install.paths-in-one-place]`, `r[install.no-absolute-paths]`, `r[install.one-build-command]`, `r[install.embed-or-bundle]`).

### 2.2 Mandatory end-of-task audit & user-perspective QA gate (HARD BLOCKER)

**FORBIDDEN TO HAND OFF WITHOUT PASSING EVERY STEP BELOW.** Before reporting completion or presenting a solution to the user, the agent MUST execute and verify every check in order:

1. **Strict architectural compliance audit (self-check of every changed file):**
   - Review all modified and created files against §2.1 line by line:
     - Confirm zero core/shell hardcoding of modules and zero module-to-module coupling.
     - Confirm **every** new or touched popup, menu, overlay, modal, and view switch goes through `surface::Morph` (`Act::open_popup` / `open_transition` / `open_overlay` / `open_canvas_overlay`) with canonical motion tokens, reversible close, LIFO `Escape`/outside-click handling, and valid `HIT_KEYS` coverage.
     - Confirm **all** colors, typography, radii, borders, shadows, and surface optics come from shared `Theme` / `Look` tokens with readable contrast in both Nothing Classic and Sea Glass.
     - Confirm no blocking main-thread work, no raw DB/path violations, and no dead/leftover files.
   - Run `udtk doctor -test` (whenever Rust code changed; its `-cargo` engine runs `cargo test --release --workspace -j 1`) and `udtk doc --check` — both must pass cleanly.

2. **Canonical release build & live deployment (`udtk build`):**
   - **The release build and deployment are done ONLY with the single command `udtk build [-j N]`** (from the checkout, `target\release\udtk.exe`; the default thread count comes from `.cargo/config.toml` and `-j` overrides via `CARGO_BUILD_JOBS`). It is forbidden to build by hand with `cargo build`, to copy binaries into `Program Files`, or to rebuild in separate phases. `udtk build` stops the application itself, builds all native release binaries in one `cargo build --release --bins` pass, packages the standalone NSIS installer (`toolchain/windows/installer.nsi` via `makensis`, zero Tauri/WebView2), silently installs it into `C:\Program Files\UniDTK`, verifies the installation by SHA-256, restarts the application, and gates on live IPC. Self-build from `Program Files` is forbidden (ACL).
   - Canonical binaries in a dev run: `target/release/unidtk.exe`, `target/release/udtk.exe`, `target/release/vpn-helper.exe`, `target/release/unidtk-desktop.exe`, `target/release/unidtk-tg-worker.exe`; in the shipped product — `C:\Program Files\UniDTK` (populated solely by the installer).
   - Ensure the freshly installed build is running live (via Task Scheduler `schtasks /run /tn UniDTK` or `udtk run`).

3. **Live CLI health, metrics, and log verification:**
   - `udtk doctor [--simulate]` — full diagnostics with simulated user actions, without damaging data.
   - `udtk doctor -ping` and `udtk doctor --host` — core IPC and native host responsiveness (record RTT in ms).
   - `udtk logs --level ERROR` and `udtk logs --source frontend --limit 30` — verify zero runtime errors and zero rendering exceptions.

4. **Mandatory user-perspective QA via `udtk` CLI (test like a ruthless real QA tester):**
   - Do **not** stop at passive pings or a single idle screenshot. Put yourself in the shoes of a demanding real user / QA tester and actively exercise the live application through `udtk gui` (`tree`, `click:<target>`, `drag:<target>:<dx>:<dy>`), `udtk host` (`tree`, `hit`, `click`, `drag`, `frames`, `desk`), `udtk invoke`, and `udtk shot`:
     - **Click through every affected surface and flow:** open every touched widget, panel, popup, context menu, dropdown, tab, list/grid, scroll area, and action button; verify `Escape` and outside-click LIFO closing, mid-flight morph reversal, keyboard navigation, and loading/empty/error states.
     - **Inspect screenshots visually (`udtk shot` + `read_file`):** take screenshots of every meaningful state (and **both** Nothing Classic and Sea Glass themes for any UI change), open them, and **actively nitpick everything** — hunt for clipped borders or shadows (`SetWindowRgn`), broken hitboxes (`udtk host hit`), overlapping or misaligned text, low contrast, dead whitespace, missing focus/hover cues, stale counters, or visual glitches.
     - **Fix flaws before reporting; ask on debatable points:** if you find any bug, visual roughness, or architectural slip, fix it, rebuild via `udtk build`, and re-test before showing the result to the user. If you hit a genuinely debatable UX, visual, or behavioral trade-off, **ask the user explicitly** instead of hiding it or guessing.
   - For backend/CLI-only tasks, still run `udtk shot` and verify the live window and affected flows via CLI so regressions are ruled out.

5. **Documentation record:**
   - **Session log ([`docs/sessions.md`](docs/sessions.md)):** Record every implementation session under the current date following the 5-paragraph standard:
     - *Paragraph 1 (Context and symptoms):* The essence of the task or the symptoms of the problem;
     - *Paragraph 2 (Root cause):* The proven primary cause at the level of Win32, redb, message queues, or Rune;
     - *Paragraph 3 (Architecture decision):* What was done conceptually and which rules (cited as `r[id]`) were kept;
     - *Paragraph 4 (Changed files):* A list of direct relative links to all created and changed files;
     - *Paragraph 5 (Verification and metrics):* Results of `udtk doctor`, IPC ping RTT (ms), Working Set / Private Commit RAM (MB), log status, user-perspective QA flows exercised, and the `udtk shot` screenshots.
     - Add a line to the express index at the top of `docs/sessions.md` with the date and the Git commit SHA.
   - **Status ([`docs/status.md`](docs/status.md)):** Update the current state, metrics, and reading table when a gate, metric, or document changes.
   - **Reference ([`docs/reference/`](docs/reference/README.md)):** Change the chapter that owns a contract **only** if the task changed that contract, in the same commit. Day-by-day debugging does not go there.
   - Update teaching text, module pages, and the `udtk` book when the mechanism they describe changes. `udtk doc --check` must pass before the commit.

---

## 3. Live debugging commands via the CLI bridge (`opt/cli`)

The project implements its own native command-line tool (binary `udtk`, source `opt/cli/main.rs`, built by the single Cargo project `toolchain` into `target/release/udtk.exe`). It uses TCP IPC (`127.0.0.1:26540`) and the native Rune host inspector (`r[ipc.host-inspector]`), without external scripts, WebView2/CDP, or third-party environments.

### 3.1 Diagnostics, compilation, and status:
* `udtk doctor [-kernel|-modules|-ping|-env|-check|-test|-quick|-simulate|-all]` (or the built `target/release/udtk.exe doctor ...`)  
  Comprehensive diagnostics: compilation, presence of bundled runtimes (`tdjson.dll`, `onnxruntime.dll`, `unidtk-vpn-core.exe`, `unidtk-xray-core.exe`, `wintun.dll`), `.env` variables, Task Scheduler task status, core IPC availability, native host readiness, and safe user simulation (`--simulate`).
* `udtk doctor -check` — checks backend compilation via the CLI bridge (runs a build check, takes tens of seconds, not instant).
* `udtk doctor -test [-forge|-cargo] [-j N] [-p <pkg>]` — **the only test command**: builds and runs the release test suite from a checkout, over the whole workspace or only over the `-p` / `--package` packages (repeatable). `-forge` forces the Zero-LLVM `forge.exe` engine (default `-j 2`), `-cargo` forces LLVM `cargo test` (default `-j 1`, the `cargo test --release --workspace -j 1` run); with neither flag it takes `forge.exe` when it is present and `cargo` otherwise, and `-cargo` together with `-forge` is refused. `forge.exe` is discovered via `%FORGE_HOME%`, `opt/forge`, `~/.forge`, then `PATH`.
* `udtk doctor -ping` — checks the responsiveness of the core IPC server and native host proxy.
* `udtk invoke <cmd> [json-args]` — direct call of a core or module command by its name from the manifest (`player_status`, `vpn_status`, `telegram_status`, `log_stats`, …).
  **`invoke` is a socket door, and it is read-only by design.** Commands declared in the contract as `write` (writing to the log, volume, VPN/Telegram/explorer operations) are **not** served through it. A refusal with the reason "changes state, and write commands stay on the UI door" is the norm, not a fault. Writes go only through the authenticated WebSocket interface door; from the CLI they are exercised via the native inspector (`udtk gui` / `udtk host`) or verified by their effects (`udtk logs`). Full list — `udtk help --json`.
* `udtk logs [--limit N] [--since ID] [--level LEVEL] [--source SOURCE]` — selects records of the core and frontend system log from the `redb` database.
* `udtk path [status|ensure|remove]` — checks, registers or removes `udtk.exe` in the user's Windows `PATH`.
* `udtk doc` — renders the book (the pages in `docs/SUMMARY.md`) to HTML in the cache and opens it, as `rustup doc` opens the Rust documentation.
* `udtk doc --check` — from a checkout: broken links and anchors, pages missing from `SUMMARY.md`, unknown commands and rule identifiers, and code comments that name a missing document.

### 3.2 Managing Windows Task Scheduler tasks and autostart:
* `udtk tasks status` — checks the state of all registered Windows tasks.
* `udtk tasks register [all|name]` — generates the XML and registers tasks with automatic privilege elevation:
  - `UniDTK` — automatic start of the shell at user logon (`InteractiveToken`, unelevated).
  - `UniDTKPrewarm` — boot-time OS page-cache warmer (`udtk prewarm`, `SYSTEM`).
  - `UniDTKSingbox` — elevated helper for the bundled VPN engine TUN adapter (`HighestAvailable`).
  - `UniDTKVpnStop` — elevated helper that stops VPN processes (`HighestAvailable`).
* `udtk tasks cleanup-old` — automatically finds and deletes obsolete tasks (`NothingWallpaper*`).
* `udtk autostart [status|enable|disable]` — quick management of the logon task.

### 3.3 Lifecycle management and build:
* `udtk build [-j N]` — **the only release build command**: stops the application gracefully (`WM_CLOSE` + fallback), builds all native release binaries in one `cargo build --release --bins` pass, packages the standalone NSIS installer (`makensis`, zero Tauri), silently installs it into `C:\Program Files\UniDTK`, verifies the installation by SHA-256, restarts the application, and gates on live IPC. `-j` overrides the thread count (`CARGO_BUILD_JOBS`); self-build from `Program Files` is forbidden (ACL).
* `udtk stop` — graceful stop of the application (`WM_CLOSE` to the kernel window, then forced termination of whatever holds the DLLs, and `schtasks /end` for the elevated helpers) — so that the files can be replaced.
* `udtk run [args...]` — launches the installed application (it lives in the same directory as the CLI: in the shipped product `C:\Program Files\UniDTK`, in a dev run `target\release`).

**Release build order (verified in practice).** Only `udtk build` builds and deploys. The application must be stopped before the files are replaced (otherwise `os error 32` without a file name); `udtk build` performs the stop itself. The build is heavy: thin LTO is memory-hungry, so the thread count is set in `.cargo/config.toml` (`[build] jobs`), and the compiler stack is `RUST_MIN_STACK=134217728`; `-j N` overrides via `CARGO_BUILD_JOBS`. Tests: `udtk doctor -test`, whose `-cargo` engine runs `cargo test --release --workspace -j 1` (`-j 2` brings down two LTO builds at once, `0xc000012d`) and whose `forge` engine defaults to `-j 2`.

**The CLI in depth** (one contract, two doors, own protocol) — [the `udtk` book](docs/udtk/README.md); the history of the migration is [docs/history/rfcs/udtk-migration.md](docs/history/rfcs/udtk-migration.md).

### 3.4 Visual and UI control via the native host inspector:
* `udtk host [ping|tree|frames|hit|click|drag|bench|desk|shot|run|quit]` — direct inspection and control of the native Rune desktop host.
* `udtk gui tree` — a compact semantic tree of the interactive elements of the native Rune host.
* `udtk gui click:<target> | drag:<target>:<dx>:<dy>` — physical input emulation against the live native host with a receipt and a refusal when the target is covered.
* `udtk shot [path] [--json]` — takes a screenshot of the native Rune host via GPU readback (`wgpu-readback`; by default saves to `Pictures/Screenshots` with a local timestamp and prints the absolute path).
* `udtk help --json` — the machine-readable manifest of the CLI bridge commands.

---

## 4. Architecture rules

The rules live in [the reference](docs/reference/README.md), each under a stable identifier; this list only points at them. Read the chapter before touching what it governs, and cite the identifier in code comments and the session log.

| Area | Rules | Chapter |
| :--- | :--- | :--- |
| Kernel and startup | `kernel.core-invisible`, `kernel.menu-in-core`, `kernel.stable-api`, `kernel.no-blocking-main-thread`, `kernel.main-thread-once`, `repo.flat-root` | [kernel.md](docs/reference/kernel.md) |
| Modules | `modules.vertical-slice`, `modules.compiled-crates`, `modules.contract-only`, `modules.no-module-to-module`, `modules.command-table`, `modules.idempotent`, `modules.lifecycle`, `modules.states`, `modules.metadata`, `modules.settings-contract` | [modules.md](docs/reference/modules.md) |
| Storage | `storage.redb-only`, `storage.two-files`, `storage.no-raw-db`, `storage.log-queue` | [storage.md](docs/reference/storage.md) |
| IPC | `ipc.one-contract`, `ipc.socket-read-only`, `ipc.long-commands-off-thread`, `ipc.cdp-always-on`, `ipc.host-inspector` | [ipc.md](docs/reference/ipc.md) |
| Install | `install.program-files-read-only`, `install.data-in-localappdata`, `install.paths-in-one-place`, `install.no-absolute-paths`, `install.one-build-command`, `install.native-tasks`, `install.embed-or-bundle` | [install.md](docs/reference/install.md) |
| Desk and themes | `desk.positions`, `desk.position-merge`, `desk.relayout-not-reset`, `desk.folders`, `desk.no-blocking-dialogs`, `desk.nesting`, `theme.tokens-only`, `theme.module-contracts`, `theme.widget-variants`, `theme.contrast`, `theme.per-theme-colors` | [desk.md](docs/reference/desk.md) |
| Motion and surfaces | `motion.canonical-tokens`, `motion.reduced-motion`, `motion.no-hardcoded-ms`, `motion.clip-morph`, `motion.reversal`, `motion.lifo-stack`, `motion.widget-integrity`, `motion.shared-flight` | [motion.md](docs/reference/motion.md), [surfaces.md](docs/reference/surfaces.md) |
| Native shell | `shell.widget-contract`, `shell.widget-identity`, `shell.one-morph`, `shell.wake-schedule`, `shell.redraw-on-change`, `shell.window-region`, `shell.backdrop` | [shell.md](docs/reference/shell.md) |
| Documentation | `docs.english-low-level`, `docs.one-place` | [README.md](docs/reference/README.md) |

## 5. Documentation

The book is [README.md](README.md) and the pages in [docs/SUMMARY.md](docs/SUMMARY.md). Each kind of text has one home (`docs.one-place`): teaching in `docs/book/`, rules in `docs/reference/`, the CLI in `docs/udtk/`, modules in `docs/modules/`, internals and boards in `docs/dev/`, and the frozen record in `docs/sessions.md` and `docs/history/`. The writing standard is [docs/dev/doc-style.md](docs/dev/doc-style.md). A reference chapter stays under 350 lines, so it can be read in one tool call.

Session log entries, all documentation, and code comments are written in English.
