# Chapter 10. `shot` and `cdp-list`

```bash
udtk shot [path] [--output <path>] [--json|-j] [-q|--quiet] [--host]
udtk cdp-list
```

`shot` asks the native host inspector for a PNG (`png`), which captures an offscreen GPU readback with true per-pixel alpha, and saves the bytes locally. The default file is `unidtk_host_YYYY-MM-DD_HH-MM-SS_<pid>.png` in the **Screenshots** folder of the user, found through `SHGetKnownFolderPath`. If that folder cannot be created, it tries `Pictures\Screenshots`, then `Pictures`, then the system temporary directory. A path without an extension gets `.png`. A relative path is taken from the current directory.

The reply is bounded by the inspector's 8 MiB / 16 MP limit and must start with the PNG signature; a malformed payload is rejected. An explicit output path is created exclusively, so an existing file is refused instead of overwritten. If writing fails, a partially written file is removed.

`-q` / `--quiet` prints only the absolute path. Otherwise the JSON reply from the host is printed with the base64 payload removed and the saved `path` added. `--host` is accepted and targets the same native host; `--output` / `-o` names the file.

When the host is not reachable, the errors come from the native inspector resolution described in [Chapter 5](ch05-controlling-the-webview-over-cdp.md): missing or mismatched `host-inspector.<pid>.json`, a dead standalone PID, or kernel `host.mode == "web"` without a standalone host. There is no WebView2/CDP fallback.

`cdp-list` is retired. It returns an error explaining that WebView2 CDP is gone and points to `udtk host ping` or `udtk host tree`. The canonical surface commands are `udtk host` and `udtk gui` (Chapter 9). See [the inspector contract](../reference/ipc.md#r-ipc.host-inspector).
