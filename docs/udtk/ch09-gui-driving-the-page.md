# Chapter 9. `gui`: driving the native desktop host

```bash
udtk gui [--json] [--force] [--host] <step>...
```

`gui` runs a batch of steps against the native Rune desktop host through its inspector (Chapter 5). The batch has at most **50** steps. The `--host` flag is accepted for compatibility; the native host is the only target.

## 9.1 The steps

| Step | What it does |
|---|---|
| `tree` | Returns the host's committed semantic element tree with keys, roles, rectangles, and labels |
| `click:<key-or-path>` | Resolves the key or path, posts a click to its centre through Win32, waits for Rune's press acknowledgement and commit barrier |
| `drag:<key-or-path>:<dx>:<dy>` | Presses the target's centre, moves it by `dx`, `dy` points while held, and releases, which drives arrange moves and resizes |

A covered target is refused unless `--force` is passed, and the receipt records that force was used. Unsupported steps fail without falling back to any other transport.

Examples:

```bash
udtk gui tree
udtk gui click:widget:clock
udtk gui drag:widget:clock:80:-40 --force
udtk gui click:hit:exp-err-retry
```

## 9.2 The receipt

The reply is one JSON document:

```json
{ "host": "native", "receipts": [ { "step": "click:widget:clock", "ok": true, "result": { } } ] }
```

Each receipt carries the step and the inspector result: for `tree`, the element list; for `click`, the handled flag, the before/after input counts, and the updated tree sequence; for `drag`, the same commit acknowledgement after the synthetic drag frames. A step that the inspector refuses stops the batch with an error and exit code 1.

## 9.3 Occlusion and geometry

- For a key, the inspector uses the element's rectangle from its committed tree. For a path, it resolves the same way `udtk host tree` shows keys.
- A click whose centre is covered by another window or falls outside the host's window region is refused. `--force` posts the input anyway and records it in the receipt.
- Coordinates are window points, scaled by the host window's DPI; `drag` deltas are in the same points.

## 9.4 Failure modes

| Message | Meaning |
|---|---|
| `usage: udtk gui --host [--json] [--force] tree\|click:<key-or-path>\|drag:<key-or-path>:<dx>:<dy> ... (max 50 steps)` | No steps, too many steps, or an unknown step form |
| `native host metadata ...` / `stale standalone host metadata` | The host is not running, or its metadata does not match the kernel `ping` |
| `kernel is running in 'web' mode and no standalone host is listening` | The native host is not active; run `udtk host run` or switch the kernel to the native mode |
| `requires its per-run token` | A write request reached the inspector without the token from the metadata file |
| `target not found` / `covered` | Use `udtk gui tree` to see the current keys and what covers a target |

The inspector never drives a foreign window or process: the connection is established only from the host's own supervised or standalone metadata.
