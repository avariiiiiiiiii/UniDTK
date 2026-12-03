# sing-box (extended fork, minimal build) — bundled VPN core

Upstream sing-box cannot dial **XHTTP** (Xray's `xhttp`/`splithttp` transport).
UniDTK bundles a minimal custom build of `shtorm-7/sing-box-extended` that
registers only the protocols and transports UniDTK actually uses, compiled
without unused stacks (gVisor, QUIC, WireGuard, Tailscale, ACME, Tor, Clash API,
Admin Panel, ShadowSocks, VMess, SSH, etc.).

- Source: https://github.com/shtorm-7/sing-box-extended
- Tag: `v1.14.6-extended-2.7.4` (commit `ec8956ae07d2c0103b19d56b02f0c798e802a68b`)
- Custom entrypoint: `opt/singbox/unidtk_vpn_core_main.go`
- Registered protocols:
  - Inbounds: `tun` (system stack), `socks`
  - Outbounds: `direct`, `vless`, `trojan` (with `ws`, `grpc`, `xhttp` transports and `uTLS` + `Reality`)
  - DNS: `tcp`, `udp`, `local`
  - CLI commands: `run`, `check`, `version`
- Build tags: `-tags "with_utls"` (`CGO_ENABLED=0`, Go 1.26.5 `windows/amd64`)
- Runtime tuning:
  - `sing-tun/tun_windows.go`: Wintun ring capacity lowered from `0x800000` (8 MiB × 2 = 16 MiB pinned) to `0x100000` (1 MiB × 2 = 2 MiB; ~800 packets per direction, multi-Gbps headroom).
  - `GOMAXPROCS` defaults to `2` (overridable via `GOMAXPROCS` env) to avoid 16-P runtime overhead on a single-user desktop tunnel.
- Shipped as: `unidtk-vpn-core.exe` (`21,970,432 bytes` / ~20.95 MiB, down from 89.1 MB prebuilt)
- Binary sha256 (`opt/singbox/sing-box.exe`, gitignored): `ba30467d1474e6305e7f7884b2391c00c777c32917ebb9b71d3a1eb48d4b3b04`

## Rebuilding from source

```powershell
git clone --depth 1 --branch v1.14.6-extended-2.7.4 https://github.com/shtorm-7/sing-box-extended.git sing-box-extended
# Copy sing-tun from GOMODCACHE and lower Wintun ring capacity from 0x800000 (8 MiB) to 0x100000 (1 MiB)
# in tun_windows.go (`adapter.StartSession(0x100000)`), then point go.mod via:
#   replace github.com/sagernet/sing-tun => ../sing-tun-patched
New-Item -ItemType Directory -Force sing-box-extended\cmd\unidtk-vpn-core
Copy-Item opt\singbox\unidtk_vpn_core_main.go sing-box-extended\cmd\unidtk-vpn-core\main.go
Push-Location sing-box-extended
$env:CGO_ENABLED = "0"
$env:GOOS = "windows"
$env:GOARCH = "amd64"
go build -trimpath -tags "with_utls" `
  -ldflags "-X github.com/sagernet/sing-box/constant.Version=1.14.6-extended-2.7.4-unidtk-min -s -w -buildid=" `
  -o ..\opt\singbox\sing-box.exe ./cmd/unidtk-vpn-core
Pop-Location
```

(If `"stack": "mixed"` is ever needed on a host where the Windows `system` TUN stack
misbehaves, add `with_gvisor` to `-tags` — producing a ~23.5 MiB binary.)

## Usage notes

- `x_padding_bytes` is mandatory in the fork's xhttp transport (padding cannot be
  disabled): use `"100-1000"`.
- The plain binary runs unelevated; elevated TUN creation is handled separately by
  `vpn-helper.exe` via the `UniDTKSingbox` scheduled task.
- The binary is gitignored; this README and `unidtk_vpn_core_main.go` pin the exact
  source commit, entrypoint, build flags, and SHA-256.
