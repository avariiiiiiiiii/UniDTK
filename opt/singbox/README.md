# sing-box (extended fork, memory-optimized build) — bundled VPN core

Upstream sing-box cannot dial **XHTTP** (Xray's `xhttp`/`splithttp` transport).
UniDTK bundles a custom memory-optimized build of `shtorm-7/sing-box-extended`
that registers only the protocols and transports UniDTK uses, removes dead
transitive packages, tunes the Go runtime and `sing`/`sing-tun` allocators, and
loads signed `wintun.dll` from disk instead of copying it into private memory.

- Source: https://github.com/shtorm-7/sing-box-extended
- Tag: `v1.14.6-extended-2.7.4` (commit `ec8956ae07d2c0103b19d56b02f0c798e802a68b`)
- Custom entrypoint: `opt/singbox/unidtk_vpn_core_main.go`
- Reproducible build script: `opt/singbox/build-core.ps1`
- Registered protocols:
  - Inbounds: `tun` (system stack, `udp_nat_max: 256`), `socks`
  - Outbounds: `direct`, `vless`, `trojan` (with `ws`, `grpc`, `xhttp` transports and `uTLS` + `Reality`)
  - DNS: `tcp`, `udp`, `local` (default memory cache lowered from `1024` to `256`)
  - CLI commands: `run`, `check`, `version`
- Build flags & Go runtime tuning (`CGO_ENABLED=0`, Go 1.26.5 `windows/amd64`):
  - `GOFIPS140=off` + stdlib `-overlay`: lazy allocation of `crypto/internal/fips140/drbg.memory` (eliminates Go 1.26's 32 MiB static `.bss` Windows commit).
  - Stdlib `-overlay` compact 2-level heap indexes (`arenaL1Bits=12`, `pallocChunksL1Bits=16`: removes ~8.7 MiB unused Windows Private Commit).
  - `GOEXPERIMENT=heapminimum512kib` + `-tags "with_utls,with_low_memory"`.
  - Runtime defaults in `unidtk_vpn_core_main.go`: `GOMAXPROCS=1`, `GOGC=25`, `GOMEMLIMIT=8 MiB` (all overridable via env), post-parse `json.ClearCache()`, and one-shot post-`Start()` `runtime.GC() + debug.FreeOSMemory()` to release the ~2.1 MiB startup interface-enumeration burst.
- `sing` & `sing-tun` tuning (applied cleanly inside `build-core.ps1`):
  - `sing-tun/tun_windows.go`: Wintun ring capacity lowered to `0x40000` (256 KiB × 2 = ~0.64 MiB pinned; down from 8 MiB × 2 upstream / 1 MiB × 2 in Session 159).
  - `sing-tun/internal/wintun/dll_windows.go`: loads signed `wintun.dll` from next to `unidtk-vpn-core.exe` via `LoadLibraryExW` instead of `//go:embed` + `memmod` (`VirtualAlloc` private copy).
  - `sing-tun/stack_system_windows.go`: removes COM `go-ole` firewall registration from the long-lived core (`vpn-helper.exe` ensures the rule once via a sub-millisecond registry check).
  - `sing/common/buf` + `sing/common/bufio`: `UDPBufferSize = 4 KiB`, `sync.Pool` capped at 32 KiB, and `with_low_memory` disables 64 KiB `IncreaseBuffer` and the Windows 8×64 KiB vectorised read batch.
  - `sing/contrab/freelru`: single-shard LRU when `GOMAXPROCS <= 1`.
  - Decoupled dead transitive packages (`windivert`, `bbolt`, `quic-go`/`http3`/`qpack`/`sing-quic`, `sing-mux`/`rmux`/`smux`/`yamux`, `sing-snell`, `v2raykcp`, `dnscrypt`/`AdguardTeam/golibs`, `pprof`/`powerreport`, `go-chi`, `go-ole`): `451` packages linked (down from `523`).
- Shipped files (both gitignored, reproduced by `build-core.ps1`):
  - `opt/singbox/sing-box.exe` → installed as `unidtk-vpn-core.exe`: `17,405,440 bytes` (~16.60 MiB, down from 89.1 MiB prebuilt / 20.95 MiB Session 159), sha256 `1d2095acf672e02609849c5f6940d33e95dd78313d31c5585c9e4f63a4541dd0`
  - `opt/singbox/wintun.dll` → installed as `wintun.dll`: `427,552 bytes` (~417.5 KiB), sha256 `e5da8447dc2c320edc0fc52fa01885c103de8c118481f683643cacc3220dafce`

## Rebuilding from source

```powershell
.\opt\singbox\build-core.ps1
```

Optional overrides: `-WintunRingHex 0x20000` (128 KiB/dir minimum) or `-KeepWorkDir` to inspect the patched temporary build tree.

## Usage notes

- `x_padding_bytes` is mandatory in the fork's xhttp transport (padding cannot be
  disabled): use `"100-1000"`.
- The plain binary runs unelevated; elevated TUN creation and one-time Windows
  Firewall rule setup are handled by `vpn-helper.exe` via the `UniDTKSingbox`
  scheduled task.
- `wintun.dll` must live in the same directory as `unidtk-vpn-core.exe` (both
  `C:\Program Files\UniDTK\` and `target\release\`).
