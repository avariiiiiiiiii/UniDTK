<#
.SYNOPSIS
    Reproducible builder for UniDTK's memory-optimized Go VPN core (`opt/singbox/sing-box.exe` + `wintun.dll`).

.DESCRIPTION
    Builds `shtorm-7/sing-box-extended` (v1.14.6-extended-2.7.4) with:
      1. Go stdlib `-overlay` (zero GOROOT mutation):
         - Lazy FIPS 140-3 DRBG scratch buffer (eliminates 32 MiB static `.bss` Windows commit).
         - Compact 2-level heap arena & pageAlloc indexes (`arenaL1Bits=12`, `pallocChunksL1Bits=16`: -8.7 MiB commit).
      2. `GOEXPERIMENT=heapminimum512kib` + `-tags "with_utls,with_low_memory"`.
      3. Patched `sing` (`with_low_memory` disables 64 KiB `IncreaseBuffer` and Windows 8x64 KiB vectorised read batch,
         caps `DefaultAllocator` pool at 32 KiB, single-shard `freelru` at `GOMAXPROCS<=1`, `json.ClearCache()`).
      4. Patched `sing-tun` (`0x40000` = 256 KiB Wintun rings per direction, external `wintun.dll` loaded via
         `LoadLibraryExW` instead of `memmod`, no COM `go-ole` firewall call in core — handled by `vpn-helper.exe`).
      5. Dead transitive package decoupling inside the temporary build tree (`windivert`, `bbolt`, `quic-go`/`http3`,
         `sing-mux`/`rmux`/`smux`/`yamux`, `sing-snell`, `v2raykcp`, `dnscrypt`, `pprof`/`powerreport`, `go-chi`).
#>
param(
    [string]$Tag = "v1.14.6-extended-2.7.4",
    [string]$WintunRingHex = "0x40000",
    [string]$WorkDir = "",
    [switch]$KeepWorkDir
)

$ErrorActionPreference = "Stop"

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$entrySrc = Join-Path $scriptDir "unidtk_vpn_core_main.go"
$outExe = Join-Path $scriptDir "sing-box.exe"
$outDll = Join-Path $scriptDir "wintun.dll"

if (!(Test-Path $entrySrc)) {
    throw "Missing entrypoint: $entrySrc"
}

$goroot = (go env GOROOT).Trim()
$gomodcache = (go env GOMODCACHE).Trim()
if (!$goroot -or !$gomodcache) {
    throw "Go toolchain not found in PATH"
}

if ([string]::IsNullOrWhiteSpace($WorkDir)) {
    $WorkDir = Join-Path $env:TEMP ("unidtk-vpn-core-build-" + [Guid]::NewGuid().ToString("N").Substring(0, 8))
}
New-Item -ItemType Directory -Force $WorkDir | Out-Null

function Replace-Exact([string]$Path, [string]$Old, [string]$New) {
    $raw = [System.IO.File]::ReadAllText($Path)
    $text = $raw.Replace("`r`n", "`n")
    $oldNorm = $Old.Replace("`r`n", "`n")
    $newNorm = $New.Replace("`r`n", "`n")
    if (!$text.Contains($oldNorm)) {
        throw "Expected pattern not found in $Path`:`n$oldNorm"
    }
    $updated = $text.Replace($oldNorm, $newNorm)
    [System.IO.File]::WriteAllText($Path, $updated, (New-Object System.Text.UTF8Encoding($false)))
}

function Copy-WritableTree([string]$Src, [string]$Dst) {
    if (Test-Path $Dst) {
        Remove-Item -Recurse -Force $Dst
    }
    Copy-Item -Recurse -Force $Src $Dst
    Get-ChildItem -Recurse -File $Dst | ForEach-Object {
        if ($_.IsReadOnly) { $_.IsReadOnly = $false }
    }
}

try {
    Write-Host "[1/6] Preparing sing-box-extended ($Tag) in $WorkDir ..."
    $sbDir = Join-Path $WorkDir "sing-box-extended"
    if (!(Test-Path $sbDir)) {
        git clone --depth 1 --branch $Tag https://github.com/shtorm-7/sing-box-extended.git $sbDir
        if ($LASTEXITCODE -ne 0) { throw "git clone failed" }
    }

    # Resolve exact sing & sing-tun versions from go.mod so modcache copies always match.
    Push-Location $sbDir
    $singMod = (go list -m -f '{{.Replace.Path}}@{{.Replace.Version}}' github.com/sagernet/sing).Trim()
    $tunMod  = (go list -m -f '{{.Path}}@{{.Version}}' github.com/sagernet/sing-tun).Trim()
    if (!(Test-Path (Join-Path $gomodcache $singMod)) -or !(Test-Path (Join-Path $gomodcache $tunMod))) {
        go mod download github.com/sagernet/sing github.com/sagernet/sing-tun
    }
    Pop-Location

    $singSrc = Join-Path $gomodcache ($singMod -replace '/', '\')
    $tunSrc  = Join-Path $gomodcache ($tunMod -replace '/', '\')
    $singPatched = Join-Path $WorkDir "sing-patched"
    $tunPatched  = Join-Path $WorkDir "sing-tun-patched"

    Write-Host "[2/6] Patching sing ($singMod) ..."
    Copy-WritableTree $singSrc $singPatched

    # 2a. UDPBufferSize 8 KiB -> 4 KiB in with_low_memory (TUN MTU is 1280).
    Replace-Exact (Join-Path $singPatched "common\buf\buffer_low_memory.go") `
        "UDPBufferSize = 8 * 1024" `
        "UDPBufferSize = 4 * 1024"

    # 2b. Cap sync.Pool at 32 KiB in with_low_memory so 64 KiB / 72 KiB slabs are never retained.
    Replace-Exact (Join-Path $singPatched "common\buf\alloc.go") `
        "if size <= 0 || size > MaxPooledBufferSize {" `
        "if size <= 0 || size > MaxPooledBufferSize || (BufferSize <= 16*1024 && size > 32*1024) {"

    # 2c. Disable 64 KiB IncreaseBuffer and 8x64 KiB Windows vectorised read batch under with_low_memory.
    Replace-Exact (Join-Path $singPatched "common\bufio\copy_direct.go") `
        "if !options.IncreaseBuffer && session.options.IncreaseBufferAfter > 0 && n >= session.options.IncreaseBufferAfter {" `
        "if !common.LowMemory && !options.IncreaseBuffer && session.options.IncreaseBufferAfter > 0 && n >= session.options.IncreaseBufferAfter {"
    Replace-Exact (Join-Path $singPatched "common\bufio\copy_direct.go") `
        "`t`"github.com/sagernet/sing/common/buf`"" `
        "`t`"github.com/sagernet/sing/common`"`n`t`"github.com/sagernet/sing/common/buf`""

    # 2d. Single-shard freelru when GOMAXPROCS <= 1 (eliminates 16x per-cache shard overhead).
    Replace-Exact (Join-Path $singPatched "contrab\freelru\shardedlru.go") `
        "return newShardedWithSize[K, V](uint32(runtime.GOMAXPROCS(0)*16), capacity, size, hash)" `
        "shards := uint32(runtime.GOMAXPROCS(0) * 16)`n`tif runtime.GOMAXPROCS(0) <= 1 {`n`t`tshards = 1`n`t}`n`treturn newShardedWithSize[K, V](shards, capacity, size, hash)"

    # 2e. Expose contextjson.ClearCache() -> json.ClearCache() to free startup reflection cache.
    $ctxJsonClear = @'
package json

// ClearCache releases the reflection struct-field and encoder caches populated
// during startup config parsing.
func ClearCache() {
	fieldCache.Clear()
	encoderCache.Clear()
}
'@
    [System.IO.File]::WriteAllText((Join-Path $singPatched "common\json\internal\contextjson\clear_cache.go"), $ctxJsonClear, (New-Object System.Text.UTF8Encoding($false)))

    $jsonClear = @'
package json

import contextjson "github.com/sagernet/sing/common/json/internal/contextjson"

func ClearCache() {
	contextjson.ClearCache()
}
'@
    [System.IO.File]::WriteAllText((Join-Path $singPatched "common\json\clear_cache.go"), $jsonClear, (New-Object System.Text.UTF8Encoding($false)))

    Write-Host "[3/6] Patching sing-tun ($tunMod): Wintun ring=$WintunRingHex, disk wintun.dll, no COM winfw ..."
    Copy-WritableTree $tunSrc $tunPatched

    # Extract official signed amd64 wintun.dll next to sing-box.exe
    $embeddedWintun = Join-Path $tunPatched "internal\wintun\amd64\wintun.dll"
    if (!(Test-Path $embeddedWintun)) {
        throw "Embedded wintun.dll not found at $embeddedWintun"
    }
    Copy-Item -Force $embeddedWintun $outDll

    # 3a. Lower Wintun ring capacity from 0x800000 (8 MiB/dir) to $WintunRingHex (default 0x40000 = 256 KiB/dir).
    Replace-Exact (Join-Path $tunPatched "tun_windows.go") `
        "adapter.StartSession(0x800000)" `
        "adapter.StartSession($WintunRingHex)"

    # 3b. Load wintun.dll from disk beside the executable via standard LoadLibraryExW
    #     instead of embedding 418 KiB in .data and copying into private memory via memmod.
    $diskWintunDll = @'
package wintun

import (
	"fmt"
	"os"
	"path/filepath"
	"sync"
	"sync/atomic"
	"unsafe"

	"golang.org/x/sys/windows"
)

func (d *lazyDLL) NewProc(name string) *lazyProc {
	return &lazyProc{dll: d, Name: name}
}

type lazyProc struct {
	Name string
	mu   sync.Mutex
	dll  *lazyDLL
	addr uintptr
}

func (p *lazyProc) Find() error {
	if atomic.LoadPointer((*unsafe.Pointer)(unsafe.Pointer(&p.addr))) != nil {
		return nil
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	if p.addr != 0 {
		return nil
	}
	if err := p.dll.Load(); err != nil {
		return fmt.Errorf("error loading DLL: %s, MODULE: %s, error: %w", p.dll.Name, p.Name, err)
	}
	proc := p.dll.sysDLL.NewProc(p.Name)
	if err := proc.Find(); err != nil {
		return fmt.Errorf("error getting %s address: %w", p.Name, err)
	}
	atomic.StorePointer((*unsafe.Pointer)(unsafe.Pointer(&p.addr)), unsafe.Pointer(proc.Addr()))
	return nil
}

func (p *lazyProc) Addr() uintptr {
	if err := p.Find(); err != nil {
		panic(err)
	}
	return p.addr
}

func (p *lazyProc) Load() error {
	return p.dll.Load()
}

type lazyDLL struct {
	Name   string
	Base   windows.Handle
	mu     sync.Mutex
	sysDLL *windows.LazyDLL
}

func newLazyDLL(name string) *lazyDLL {
	return &lazyDLL{Name: name}
}

func (d *lazyDLL) Load() error {
	if atomic.LoadPointer((*unsafe.Pointer)(unsafe.Pointer(&d.sysDLL))) != nil {
		return nil
	}
	d.mu.Lock()
	defer d.mu.Unlock()
	if d.sysDLL != nil {
		return nil
	}
	dllPath := d.Name
	if exe, err := os.Executable(); err == nil {
		candidate := filepath.Join(filepath.Dir(exe), d.Name)
		if _, statErr := os.Stat(candidate); statErr == nil {
			dllPath = candidate
		}
	}
	sysDLL := windows.NewLazyDLL(dllPath)
	if err := sysDLL.Load(); err != nil {
		return fmt.Errorf("unable to load library %s: %w", dllPath, err)
	}
	d.Base = windows.Handle(sysDLL.Handle())
	atomic.StorePointer((*unsafe.Pointer)(unsafe.Pointer(&d.sysDLL)), unsafe.Pointer(sysDLL))
	return nil
}
'@
    [System.IO.File]::WriteAllText((Join-Path $tunPatched "internal\wintun\dll_windows.go"), $diskWintunDll, (New-Object System.Text.UTF8Encoding($false)))
    Remove-Item -Force (Join-Path $tunPatched "internal\wintun\dll_windows_amd64.go") -ErrorAction SilentlyContinue
    Remove-Item -Force (Join-Path $tunPatched "internal\wintun\dll_windows_386.go") -ErrorAction SilentlyContinue
    Remove-Item -Force (Join-Path $tunPatched "internal\wintun\dll_windows_arm.go") -ErrorAction SilentlyContinue
    Remove-Item -Force (Join-Path $tunPatched "internal\wintun\dll_windows_arm64.go") -ErrorAction SilentlyContinue

    # 3c. Remove COM go-ole firewall registration from core (vpn-helper.exe handles firewall rule once at start).
    $stackSysWin = @'
package tun

import (
	"errors"

	"golang.org/x/sys/windows"
)

func fixWindowsFirewall() error {
	// Managed out-of-process by vpn-helper.exe so unidtk-vpn-core.exe does not
	// load COM (ole32.dll / oleaut32.dll) into its working set.
	return nil
}

func retryableListenError(err error) bool {
	return errors.Is(err, windows.WSAEADDRNOTAVAIL)
}
'@
    [System.IO.File]::WriteAllText((Join-Path $tunPatched "stack_system_windows.go"), $stackSysWin, (New-Object System.Text.UTF8Encoding($false)))

    Write-Host "[4/6] Decoupling dead transitive packages in sing-box-extended ..."

    # 4a. common/tlsspoof: drop raw_windows.go (212 KiB embedded WinDivert binary), always use raw_stub.go.
    Remove-Item -Force (Join-Path $sbDir "common\tlsspoof\raw_windows.go")
    Replace-Exact (Join-Path $sbDir "common\tlsspoof\raw_stub.go") `
        "//go:build !linux && !darwin && !(windows && (amd64 || 386))" `
        "//go:build !linux && !darwin"

    # 4b. debug_http.go: stub out net/http/pprof + go-chi/chi/v5.
    $debugStub = @'
package box

import (
	"net/http"

	"github.com/sagernet/sing-box/option"
)

func startDebugHTTPServer(_ option.DebugOptions) (*http.Server, error) {
	return nil, nil
}
'@
    [System.IO.File]::WriteAllText((Join-Path $sbDir "debug_http.go"), $debugStub, (New-Object System.Text.UTF8Encoding($false)))

    # 4c. service/powerreport: stub out runtime/pprof + internal/profile.
    Get-ChildItem -File (Join-Path $sbDir "service\powerreport") | Remove-Item -Force
    $powerStub = @'
package powerreport

type TrafficKind int
type Direction int

const (
	TrafficOutbound TrafficKind = iota
	TrafficDNSTransport
)

const (
	DirectionInbound Direction = iota
	DirectionOutbound
)

type ProcessAttribution struct {
	ProcessID    uint32
	UserID       int32
	UserName     string
	ProcessPath  string
	PackageNames []string
}

type Attribution struct {
	Inbound      string
	InboundType  string
	Network      string
	Source       string
	Destination  string
	Server       string
	Domain       string
	Protocol     string
	User         string
	Process      *ProcessAttribution
	Rule         string
	Outbound     string
	OutboundType string
	Chain        []string
	DNS          string
	DNSType      string
}

type TrafficCounter struct{}

func (*TrafficCounter) CountDial()    {}
func (*TrafficCounter) CountIn(int64) {}
func (*TrafficCounter) CountOut(int64) {}

type Recorder struct{}

func (*Recorder) CountDNSQuery(_ string)                                   {}
func (*Recorder) CountConnectionOpened()                                   {}
func (*Recorder) TrafficCounter(_ TrafficKind, _ string) *TrafficCounter   { return nil }
func (*Recorder) Touch(_ Direction, _ int, _ *Attribution)                 {}

type Manager struct{}

func (*Manager) Recorder() *Recorder { return nil }
'@
    [System.IO.File]::WriteAllText((Join-Path $sbDir "service\powerreport\stub.go"), $powerStub, (New-Object System.Text.UTF8Encoding($false)))

    # 4d. box.go: drop experimental/cachefile -> bbolt (UniDTK never enables cache_file).
    Replace-Exact (Join-Path $sbDir "box.go") `
        "`t`"github.com/sagernet/sing-box/experimental/cachefile`"`n" ""
    Replace-Exact (Join-Path $sbDir "box.go") `
        "`tif needCacheFile {`n`t`tcacheFile := cachefile.New(ctx, logFactory.NewLogger(`"cache-file`"), common.PtrValueOrDefault(experimentalOptions.CacheFile))`n`t`tservice.MustRegister[adapter.CacheFile](ctx, cacheFile)`n`t`tinternalServices = append(internalServices, cacheFile)`n`t}`n" `
        "`t_ = needCacheFile`n"

    # 4e. Drop sing-mux / sing-snell / smux / rmux / yamux (UniDTK never uses mux or snell).
    Replace-Exact (Join-Path $sbDir "route\route.go") `
        "`tmux `"github.com/sagernet/sing-mux`"`n" ""
    Replace-Exact (Join-Path $sbDir "route\route.go") `
        "case mux.Destination.Fqdn:" `
        "case `"sp.mux.sing-box.arpa`":"
    Replace-Exact (Join-Path $sbDir "common\urltest\urltest.go") `
        "`t`"github.com/sagernet/sing-mux`"`n`t`"github.com/sagernet/sing-snell`"`n" ""
    Replace-Exact (Join-Path $sbDir "common\urltest\urltest.go") `
        "`t`twarmContext = mux.ContextWithKeepSession(warmContext)`n`t`twarmContext = contextWithQUICKeepSession(warmContext)`n`t`twarmContext = snell.ContextWithKeepSession(warmContext)`n" `
        "`t`twarmContext = contextWithQUICKeepSession(warmContext)`n"
    Get-ChildItem -File (Join-Path $sbDir "common\mux") | Remove-Item -Force
    $muxStub = @'
package mux

import (
	"context"
	"net"

	"github.com/sagernet/sing-box/adapter"
	"github.com/sagernet/sing-box/option"
	E "github.com/sagernet/sing/common/exceptions"
	"github.com/sagernet/sing/common/logger"
	M "github.com/sagernet/sing/common/metadata"
	N "github.com/sagernet/sing/common/network"
)

type Client struct{}

func NewClientWithOptions(_ N.Dialer, _ logger.Logger, options option.OutboundMultiplexOptions) (*Client, error) {
	if options.Enabled {
		return nil, E.New("multiplex disabled in minimal build")
	}
	return nil, nil
}

func (*Client) DialContext(_ context.Context, _ string, _ M.Socksaddr) (net.Conn, error) {
	return nil, E.New("multiplex disabled")
}
func (*Client) ListenPacket(_ context.Context, _ M.Socksaddr) (net.PacketConn, error) {
	return nil, E.New("multiplex disabled")
}
func (*Client) Reset()                    {}
func (*Client) SetKeepIdleConnections(bool) {}
func (*Client) CloseIdleConnections()     {}
func (*Client) Close() error              { return nil }

func NewRouterWithOptions(router adapter.ConnectionRouterEx, _ logger.ContextLogger, options option.InboundMultiplexOptions) (adapter.ConnectionRouterEx, error) {
	if options.Enabled {
		return nil, E.New("multiplex disabled in minimal build")
	}
	return router, nil
}
'@
    [System.IO.File]::WriteAllText((Join-Path $sbDir "common\mux\stub.go"), $muxStub, (New-Object System.Text.UTF8Encoding($false)))
    $trojanMuxStub = @'
package trojan

import (
	"context"
	"net"

	E "github.com/sagernet/sing/common/exceptions"
	"github.com/sagernet/sing/common/logger"
	M "github.com/sagernet/sing/common/metadata"
	N "github.com/sagernet/sing/common/network"
)

func HandleMuxConnection(_ context.Context, _ net.Conn, _ M.Socksaddr, _ Handler, _ logger.ContextLogger, _ N.CloseHandlerFunc) error {
	return E.New("trojan mux disabled in minimal build")
}
'@
    [System.IO.File]::WriteAllText((Join-Path $sbDir "transport\trojan\mux.go"), $trojanMuxStub, (New-Object System.Text.UTF8Encoding($false)))

    # 4f. Drop quic-go / http3 / qpack / sing-quic / v2raykcp / v2rayhttp / v2rayhttpupgrade / server transports.
    Replace-Exact (Join-Path $sbDir "common\force_close\force_close.go") `
        "`t`"github.com/sagernet/quic-go/http3`"`n" ""
    Replace-Exact (Join-Path $sbDir "common\force_close\force_close.go") `
        "`tcase *http3.Transport:`n`t`ttransport.Close()`n`t`treturn transport`n" ""
    Replace-Exact (Join-Path $sbDir "common\tls\masque_client.go") `
        "`t`"github.com/sagernet/quic-go/http3`"`r`n" ""
    Replace-Exact (Join-Path $sbDir "common\tls\masque_client.go") `
        "tlsConfig.NextProtos = []string{http3.NextProtoH3}" `
        "tlsConfig.NextProtos = []string{`"h3`"}"

    Remove-Item -Force (Join-Path $sbDir "transport\v2rayxhttp\server.go")
    Replace-Exact (Join-Path $sbDir "transport\v2rayxhttp\client.go") `
        "`t`"github.com/sagernet/quic-go`"`r`n`t`"github.com/sagernet/quic-go/http3`"`r`n" ""
    Replace-Exact (Join-Path $sbDir "transport\v2rayxhttp\client.go") `
        "`t`"github.com/sagernet/sing-box/common/congestion`"`r`n" ""
    Replace-Exact (Join-Path $sbDir "transport\v2rayxhttp\client.go") `
        "`tqtls `"github.com/sagernet/sing-quic`"`r`n" ""
    Replace-Exact (Join-Path $sbDir "transport\v2rayxhttp\client.go") `
        "`t`"github.com/sagernet/sing/common/ntp`"`r`n" ""
    Replace-Exact (Join-Path $sbDir "transport\v2rayxhttp\client.go") `
        "`tif _, err := congestion.NewCongestionControl(options.CongestionController, options.CWND, nil); err != nil {`r`n`t`treturn nil, err`r`n`t}`r`n`tif options.Download != nil {`r`n`t`tif _, err := congestion.NewCongestionControl(options.Download.CongestionController, options.Download.CWND, nil); err != nil {`r`n`t`t`treturn nil, err`r`n`t`t}`r`n`t}`r`n" ""
    $oldH3Case = @"
	case "3":
		if keepAlivePeriod == 0 {
			keepAlivePeriod = net.QuicgoH3KeepAlivePeriod
		}
		if keepAlivePeriod < 0 {
			keepAlivePeriod = 0
		}
		congestionControlFactory, _ := congestion.NewCongestionControl(options.CongestionController, options.CWND, ntp.TimeFuncFromContext(ctx))
		quicConfig := &quic.Config{
			MaxIdleTimeout: net.ConnIdleTimeout,
			// these two are defaults of quic-go/http3. the default of quic-go (no
			// http3) is different, so it is hardcoded here for clarity.
			// https://github.com/quic-go/quic-go/blob/b8ea5c798155950fb5bbfdd06cad1939c9355878/http3/client.go#L36-L39
			MaxIncomingStreams: -1,
			KeepAlivePeriod:    keepAlivePeriod,
		}
		transport = &http3.Transport{
			QUICConfig: quicConfig,
			Dial: func(ctx context.Context, addr string, tlsCfg *gotls.Config, cfg *quic.Config) (*quic.Conn, error) {
				udpConn, dErr := dialer.DialContext(ctx, N.NetworkUDP, dest)
				if dErr != nil {
					return nil, dErr
				}
				conn, dErr := qtls.DialEarly(ctx, udpConn, tlsConfig, cfg)
				if dErr != nil {
					_ = udpConn.Close()
					return nil, dErr
				}
				if congestionControlFactory != nil {
					conn.SetCongestionControl(congestionControlFactory(conn))
				}
				return conn, nil
			},
		}
"@ -replace "`r`n", "`r`n"
    Replace-Exact (Join-Path $sbDir "transport\v2rayxhttp\client.go") $oldH3Case "`tcase `"3`":`r`n`t`tfallthrough"

    $v2rayTransportMinimal = @'
package v2ray

import (
	"context"

	"github.com/sagernet/sing-box/adapter"
	"github.com/sagernet/sing-box/common/tls"
	C "github.com/sagernet/sing-box/constant"
	"github.com/sagernet/sing-box/log"
	"github.com/sagernet/sing-box/option"
	"github.com/sagernet/sing-box/transport/v2raywebsocket"
	xhttp "github.com/sagernet/sing-box/transport/v2rayxhttp"
	E "github.com/sagernet/sing/common/exceptions"
	"github.com/sagernet/sing/common/logger"
	M "github.com/sagernet/sing/common/metadata"
	N "github.com/sagernet/sing/common/network"
)

type (
	ServerConstructor[O any] func(ctx context.Context, logger logger.ContextLogger, options O, tlsConfig tls.ServerConfig, handler adapter.V2RayServerTransportHandler) (adapter.V2RayServerTransport, error)
	ClientConstructor[O any] func(ctx context.Context, dialer N.Dialer, serverAddr M.Socksaddr, options O, tlsConfig tls.Config) (adapter.V2RayClientTransport, error)
)

func NewServerTransport(_ context.Context, _ logger.ContextLogger, _ option.V2RayTransportOptions, _ tls.ServerConfig, _ adapter.V2RayServerTransportHandler) (adapter.V2RayServerTransport, error) {
	return nil, E.New("server transports disabled in minimal client build")
}

func NewClientTransport(ctx context.Context, logger log.ContextLogger, dialer N.Dialer, serverAddr M.Socksaddr, options option.V2RayTransportOptions, tlsConfig tls.Config) (adapter.V2RayClientTransport, error) {
	if options.Type == "" {
		return nil, nil
	}
	switch options.Type {
	case C.V2RayTransportTypeGRPC:
		return NewGRPCClient(ctx, dialer, serverAddr, options.GRPCOptions, tlsConfig)
	case C.V2RayTransportTypeWebsocket:
		return v2raywebsocket.NewClient(ctx, dialer, serverAddr, options.WebsocketOptions, tlsConfig)
	case C.V2RayTransportTypeXHTTP:
		return xhttp.NewClient(ctx, logger, dialer, serverAddr, options.XHTTPOptions, tlsConfig)
	default:
		return nil, E.New("unknown transport type: " + options.Type)
	}
}
'@
    [System.IO.File]::WriteAllText((Join-Path $sbDir "transport\v2ray\transport.go"), $v2rayTransportMinimal, (New-Object System.Text.UTF8Encoding($false)))

    # 4g. Drop unused DNS transports (sdns/dnscrypt/AdguardTeam, DoH, DoT) — UniDTK uses tcp/udp/local only.
    foreach ($f in @("sdns.go", "https.go", "https_transport.go", "tls.go")) {
        Remove-Item -Force (Join-Path $sbDir "dns\transport\$f") -ErrorAction SilentlyContinue
    }

    # 4h. Lower minimum DNS memory cache capacity from 1024 to 256 (still huge for a single desktop).
    Replace-Exact (Join-Path $sbDir "dns\client.go") `
        "cacheCapacity := max(options.CacheCapacity, 1024)" `
        "cacheCapacity := options.CacheCapacity`r`n`tif cacheCapacity == 0 {`r`n`t`tcacheCapacity = 256`r`n`t}"

    # Wire local replace directives for sing + sing-tun in go.mod
    Push-Location $sbDir
    go mod edit -replace "github.com/sagernet/sing=$singPatched"
    go mod edit -replace "github.com/sagernet/sing-tun=$tunPatched"
    Pop-Location

    # Copy custom entrypoint
    $cmdDir = Join-Path $sbDir "cmd\unidtk-vpn-core"
    New-Item -ItemType Directory -Force $cmdDir | Out-Null
    Copy-Item -Force $entrySrc (Join-Path $cmdDir "main.go")

    Write-Host "[5/6] Generating Go stdlib -overlay (lazy FIPS DRBG + compact heap indexes) ..."
    $overlayDir = Join-Path $WorkDir "go-overlay"
    New-Item -ItemType Directory -Force $overlayDir | Out-Null

    $entropyOrig = Join-Path $goroot "src\crypto\internal\fips140\drbg\entropy_fips140.go"
    $mallocOrig  = Join-Path $goroot "src\runtime\malloc.go"
    $pallocOrig  = Join-Path $goroot "src\runtime\mpagealloc_64bit.go"

    $entropyLazy = Join-Path $overlayDir "entropy_fips140.go"
    $entropyCode = @'
//go:build !wasm

package drbg

import (
	"crypto/internal/entropy/v1.0.0"
	"sync"
)

var (
	memoryOnce sync.Once
	memoryBuf  *entropy.ScratchBuffer
)

func getEntropy() *[SeedSize]byte {
	memoryOnce.Do(func() {
		memoryBuf = new(entropy.ScratchBuffer)
	})
	var retries int
	seed, err := entropy.Seed(memoryBuf)
	for err != nil {
		if retries++; retries > 100 {
			panic("fips140/drbg: failed to obtain initial entropy")
		}
		seed, err = entropy.Seed(memoryBuf)
	}
	return &seed
}
'@
    [System.IO.File]::WriteAllText($entropyLazy, $entropyCode, (New-Object System.Text.UTF8Encoding($false)))

    $mallocOverlay = Join-Path $overlayDir "malloc.go"
    Copy-Item -Force $mallocOrig $mallocOverlay
    Replace-Exact $mallocOverlay `
        "arenaL1Bits = 6 * (_64bit * goos.IsWindows)" `
        "arenaL1Bits = 12 * (_64bit * goos.IsWindows)"

    $pallocOverlay = Join-Path $overlayDir "mpagealloc_64bit.go"
    Copy-Item -Force $pallocOrig $pallocOverlay
    Replace-Exact $pallocOverlay `
        "pallocChunksL1Bits = 13" `
        "pallocChunksL1Bits = 16"

    $overlayJson = Join-Path $overlayDir "overlay.json"
    $overlayObj = @{
        Replace = @{
            $entropyOrig = $entropyLazy
            $mallocOrig  = $mallocOverlay
            $pallocOrig  = $pallocOverlay
        }
    }
    [System.IO.File]::WriteAllText($overlayJson, ($overlayObj | ConvertTo-Json -Depth 4), (New-Object System.Text.UTF8Encoding($false)))

    Write-Host "[6/6] Building opt/singbox/sing-box.exe ..."
    Push-Location $sbDir
    $env:CGO_ENABLED  = "0"
    $env:GOOS         = "windows"
    $env:GOARCH       = "amd64"
    $env:GOFIPS140    = "off"
    $env:GOEXPERIMENT = "heapminimum512kib"

    $versionStr = ($Tag.TrimStart('v')) + "-unidtk-opt"
    go build -trimpath -overlay $overlayJson -tags "with_utls,with_low_memory" `
        -ldflags "-X github.com/sagernet/sing-box/constant.Version=$versionStr -s -w -buildid=" `
        -o $outExe ./cmd/unidtk-vpn-core
    $buildExit = $LASTEXITCODE
    $env:GOEXPERIMENT = ""
    $env:GOFIPS140    = ""
    if ($buildExit -ne 0) {
        throw "go build failed with exit code $buildExit"
    }

    $depCount = (go list -mod=readonly -overlay $overlayJson -tags "with_utls,with_low_memory" -deps ./cmd/unidtk-vpn-core).Count
    Pop-Location

    # Print summary, PE sections, and SHA-256
    $exeInfo = Get-Item $outExe
    $dllInfo = Get-Item $outDll
    $exeSha  = (Get-FileHash -Algorithm SHA256 $outExe).Hash.ToLowerInvariant()
    $dllSha  = (Get-FileHash -Algorithm SHA256 $outDll).Hash.ToLowerInvariant()

    Write-Host "`n=== Build succeeded ==="
    Write-Host ("Packages linked : {0}" -f $depCount)
    Write-Host ("sing-box.exe    : {0:N0} bytes ({1:F2} MiB)  sha256={2}" -f $exeInfo.Length, ($exeInfo.Length/1MB), $exeSha)
    Write-Host ("wintun.dll      : {0:N0} bytes ({1:F2} KiB)  sha256={2}" -f $dllInfo.Length, ($dllInfo.Length/1KB), $dllSha)
    & $outExe version

    Write-Host "`n=== PE Sections of sing-box.exe ==="
    $bytes = [System.IO.File]::ReadAllBytes($outExe)
    $peOff = [BitConverter]::ToInt32($bytes, 0x3C)
    $numSec = [BitConverter]::ToUInt16($bytes, $peOff + 6)
    $optSize = [BitConverter]::ToUInt16($bytes, $peOff + 20)
    $secOff = $peOff + 24 + $optSize
    for ($i = 0; $i -lt $numSec; $i++) {
        $o = $secOff + $i * 40
        $name = [System.Text.Encoding]::ASCII.GetString($bytes, $o, 8).Trim([char]0)
        $vsize = [BitConverter]::ToUInt32($bytes, $o + 8)
        $rsize = [BitConverter]::ToUInt32($bytes, $o + 16)
        "{0,-10} VirtualSize={1,10:N0} ({2,6:F2} MiB)  RawSize={3,10:N0} ({4,6:F2} MiB)" -f $name, $vsize, ($vsize/1MB), $rsize, ($rsize/1MB)
    }
} finally {
    if (!$KeepWorkDir -and (Test-Path $WorkDir)) {
        Remove-Item -Recurse -Force $WorkDir -ErrorAction SilentlyContinue
    }
}
