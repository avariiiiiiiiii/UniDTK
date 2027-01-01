# Summary

[UniDTK](../README.md)
[Status](status.md)
[Rules for agents](../AGENTS.md)

# The UniDTK Book

- [Introduction](book/ch00-introduction.md)
- [1. Installing and Running](book/ch01-installing-and-running.md)
- [2. The Desktop Window](book/ch02-the-desktop-window.md)
- [3. The Kernel and Its Commands](book/ch03-the-kernel-and-its-commands.md)
- [4. Modules](book/ch04-modules.md)
- [5. Storage](book/ch05-storage.md)
- [6. The Page](book/ch06-the-page.md)
- [7. Project: Building a Module](book/ch07-project-a-module.md)
- [8. Themes and Motion](book/ch08-themes-and-motion.md)
- [9. When Things Fail](book/ch09-when-things-fail.md)
- [A. Glossary](book/appendix-a-glossary.md)
- [B. Ports, Paths, and Tasks](book/appendix-b-ports-paths-tasks.md)

# The Reference

- [About the reference](reference/README.md)
- [The kernel](reference/kernel.md)
- [Modules](reference/modules.md)
- [Storage](reference/storage.md)
- [IPC and the two doors](reference/ipc.md)
- [Install and runtime layout](reference/install.md)
- [The desk, the menu, and themes](reference/desk.md)
- [Motion](reference/motion.md)
- [Surfaces](reference/surfaces.md)
- [The native shell and the widget contract](reference/shell.md)

# The udtk Book

- [About udtk](udtk/README.md)
- [1. What udtk is](udtk/ch01-what-udtk-is.md)
- [2. How a command travels](udtk/ch02-how-a-command-travels.md)
- [3. The two doors](udtk/ch03-the-two-doors-and-why-writes-stay-on-the.md)
- [4. The WebSocket door](udtk/ch04-the-websocket-door.md)
- [5. Controlling the native desktop host](udtk/ch05-controlling-the-webview-over-cdp.md)
- [6. Design decisions](udtk/ch06-design-decisions.md)
- [7. The command map](udtk/ch07-the-command-map.md)
- [8. invoke and logs](udtk/ch08-invoke-and-logs.md)
- [9. gui: driving the native desktop host](udtk/ch09-gui-driving-the-page.md)
- [10. shot and cdp-list](udtk/ch10-shot-and-cdp-list.md)
- [11. doctor](udtk/ch11-doctor-the-diagnostic-loop.md)
- [12. tasks, autostart, and path](udtk/ch12-tasks-autostart-and-path.md)
- [13. run, stop, doc, help, and the splash](udtk/ch13-run-stop-doc-help-and-the-splash.md)
- [14. build, step by step](udtk/ch14-build-step-by-step.md)
- [15. How a module joins the bridge](udtk/ch15-how-a-module-joins-the-bridge.md)
- [16. Install layout and data](udtk/ch16-install-layout-and-data.md)
- [17. How to verify a change](udtk/ch17-how-to-verify-a-change.md)
- [18. Known gaps and open decisions](udtk/ch18-known-gaps-and-open-decisions.md)

# Modules

- [About the modules](modules/README.md)
- [clock](modules/clock.md)
- [explorer](modules/explorer.md)
- [glyph-bar](modules/glyph-bar.md)
- [micrographics](modules/micrographics.md)
- [mp3-player: playback through libmpv](modules/mp3-player.md)
- [mp3-player: the AI DJ](modules/mp3-player-ai-dj.md)
- [telegram](modules/telegram.md)
- [vpn](modules/vpn.md)

# Working on UniDTK

- [About this part](dev/README.md)
- [How the documentation is written](dev/doc-style.md)
- [Storage internals](dev/storage.md)
- [Logging internals](dev/logging.md)
- [The ASCII emblem and the splash](dev/ascii-art.md)
- [Ideas and technical debt](dev/ideas-and-debt.md)
- [Kanban](dev/kanban.md)
- [Architecture kanban](dev/architecture-kanban.md)
- [Customization menu audit](dev/menu-audit.md)
- [Audit register, 2026-11-09](dev/audit-2026-11-09.md)
- [Open issues against the Rune host](dev/rune-migration-audit.md)
- [Plan: a kernel that knows no module](dev/plan-kernel-cleanup.md)
- [Native MP3 player downloads plan](dev/plan-native-mp3-downloads.md)
- [Zero-LLVM `rustc_codegen_asm` plan](dev/plan-asm-codegen.md)
- [Liquid Glass v2 optical polish plan](dev/plan-liquid-glass-v2.md)

# History

- [About the history](history/README.md)
- [Session log](sessions.md)
- [Architecture notes](history/architecture-notes.md)
- [Plan: the native desktop host on Rune](history/plan-rune-host.md)
- [RFC: core audit](history/rfcs/core-audit.md)
- [RFC: agent end-to-end testing and IPC](history/rfcs/agent-e2e-and-ipc.md)
- [RFC: shell interception](history/rfcs/shell-interception.md)
- [RFC: menu redesign](history/rfcs/menu-redesign.md)
- [RFC: motion plan](history/rfcs/motion-plan.md)
- [RFC: the udtk migration](history/rfcs/udtk-migration.md)
- [RFC: no WASM](history/rfcs/wasm.md)
