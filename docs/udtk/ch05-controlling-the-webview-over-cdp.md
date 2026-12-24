# Chapter 5. Controlling the native desktop host

`udtk gui`, `udtk shot`, `udtk host`, and `udtk stop` talk to the native Rune desktop host (`unidtk-desktop.exe`) through its inspector listener. The legacy WebView2 engine and its Chrome DevTools Protocol (CDP) endpoint were retired in session 162; the last CDP code in [opt/cli/main.rs](../../opt/cli/main.rs) was removed in session 175.

The inspector contract itself — listener shape, worker slots, metadata files, token-protected writes, and GPU PNG readback — is stated once in the IPC reference ([ipc.host-inspector](../reference/ipc.md#r-ipc.host-inspector)). This chapter covers how the CLI reaches it.

## 5.1 Finding the host

The CLI asks the kernel's `ping` over the socket door for its host status (`host.mode`, `pid`, `inspectorPort`, `attached`, `ready`).

- **Supervised mode (`host.mode == "native"`).** The host runs as a child of the kernel. The CLI reads the per-PID file `%LOCALAPPDATA%\UniDTK\host-inspector.<pid>.json` and checks that its `pid`, `port`, and `supervised` flag match the `ping` reply. A mismatch or a missing port fails the command; it never falls back to a stale file.
- **Standalone mode (no kernel or `host.mode == "web"`).** `udtk host run` launches `unidtk-desktop.exe` directly and it writes `host-standalone.json` in the same data directory. The CLI verifies that the PID is alive and still `unidtk-desktop.exe` before connecting.
- **Web mode without a standalone host.** The error names the mode and points to `udtk host run`. A failed native request never falls through to another transport.

The token that authorizes input (`click`, `drag`, `quit`, `desk`, `bench`) is read from the same metadata file and added to the request body by the CLI. Open reads (`ping`, `tree`, `frames`, `hit`, `png`) carry no token; unauthenticated writes are refused by the host. The inspector is bound to loopback only.

## 5.2 What the CLI commands map to

| CLI command | Inspector request | Token |
| :--- | :--- | :---: |
| `udtk host ping` | `ping` | no |
| `udtk host tree` | `tree` | no |
| `udtk host frames` | `frames` | no |
| `udtk host hit <x> <y>` | `hit` | no |
| `udtk host shot [path]` / `udtk shot [path]` | `png` | no |
| `udtk host click <x> <y>` / `udtk gui click:<key-or-path>` | `click` | yes |
| `udtk gui drag:<key-or-path>:<dx>:<dy>` | `drag` | yes |
| `udtk host desk <id> <field>=<value>...` | `desk` | yes |
| `udtk host bench [seconds]` | `bench` | yes |
| `udtk host quit` | `quit` | yes |

`udtk shot` writes the PNG bytes locally; the host never writes an arbitrary path on its side. `udtk host run` is the only command that starts a standalone host, and it refuses when one already answers.

## 5.3 Safety boundaries

- A key or path in `gui` is resolved by the host from its committed Rune element tree. A click on a covered or outside-region target is refused unless `--force` is passed, and the receipt records that force was used.
- The unauthenticated kernel proxies (`host_ping`, `host_tree`, `host_frames`, `host_hit`) stay on the socket door ([ipc.socket-read-only](../reference/ipc.md#r-ipc.socket-read-only)).
- Long commands go off the UI door's main path as declared by the command table ([ipc.long-commands-off-thread](../reference/ipc.md#r-ipc.long-commands-off-thread)); `udtk gui` makes at most 50 sequential inspector requests per call.
- `udtk cdp-list` is kept only as an explicit refusal pointing to `udtk host`; there is no CDP client left in the CLI.

## 5.4 History

The WebView2/CDP implementation is recorded in the migration history ([udtk migration](../history/rfcs/udtk-migration.md)). The old `pick_cdp_port()`, `merge_browser_args()`, and page harness were removed with WebView2; the rules they served are now stated in [ipc.md](../reference/ipc.md#r-ipc.host-inspector) and the shell contract ([shell.md](../reference/shell.md#r-shell.widget-contract)).
