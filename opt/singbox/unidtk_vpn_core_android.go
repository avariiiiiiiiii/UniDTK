package main

/*
#include <stdlib.h>
#include <string.h>

typedef int (*unidtk_protect_fn)(int fd);

// Helper to invoke the Android VpnService.protect() callback from Go.
// static inline avoids duplicate-symbol linker errors since the cgo
// preamble is copied into multiple generated C translation units.
static inline int unidtk_call_protect(unidtk_protect_fn fn, int fd) {
    if (fn == NULL) return -1;
    return fn(fd);
}
*/
import "C"

import (
	"context"
	"fmt"
	"net/netip"
	"os"
	"runtime"
	"runtime/debug"
	"sync"
	"syscall"
	"unsafe"

	box "github.com/sagernet/sing-box"
	"github.com/sagernet/sing-box/adapter"
	"github.com/sagernet/sing-box/adapter/certificate"
	"github.com/sagernet/sing-box/adapter/endpoint"
	"github.com/sagernet/sing-box/adapter/inbound"
	"github.com/sagernet/sing-box/adapter/outbound"
	"github.com/sagernet/sing-box/adapter/provider"
	"github.com/sagernet/sing-box/adapter/service"
	SBConstant "github.com/sagernet/sing-box/constant"
	"github.com/sagernet/sing-box/dns"
	"github.com/sagernet/sing-box/dns/transport"
	"github.com/sagernet/sing-box/dns/transport/local"
	"github.com/sagernet/sing-box/option"
	"github.com/sagernet/sing-box/protocol/direct"
	"github.com/sagernet/sing-box/protocol/socks"
	"github.com/sagernet/sing-box/protocol/trojan"
	sbTun "github.com/sagernet/sing-box/protocol/tun"
	"github.com/sagernet/sing-box/protocol/vless"
	singTun "github.com/sagernet/sing-tun"
	"github.com/sagernet/sing/common/json"
	"github.com/sagernet/sing/common/logger"
	singService "github.com/sagernet/sing/service"
)

// --- Global state (guarded by globalMu) ---

var (
	globalMu       sync.Mutex
	globalInstance *box.Box
	globalCancel   context.CancelFunc
	globalTunFd    int
	globalProtect  C.unidtk_protect_fn
	globalTunAddrs []netip.Addr
	versionCString *C.char
)

// --- Android platform interface (adapter.PlatformInterface) ---

type androidPlatform struct{}

func (p *androidPlatform) Initialize(networkManager adapter.NetworkManager) error {
	return nil
}

func (p *androidPlatform) UsePlatformAutoDetectInterfaceControl() bool {
	return true
}

func (p *androidPlatform) AutoDetectInterfaceControl(fd int) error {
	globalMu.Lock()
	cb := globalProtect
	globalMu.Unlock()
	if cb == nil {
		return nil
	}
	if C.unidtk_call_protect(cb, C.int(fd)) != 0 {
		return fmt.Errorf("VpnService.protect(%d) failed", fd)
	}
	return nil
}

func (p *androidPlatform) BindInterfaceControl(fd int, interfaceName string) error {
	return fmt.Errorf("BindInterfaceControl not supported on Android")
}

func (p *androidPlatform) UsePlatformInterface() bool {
	return true
}

func (p *androidPlatform) OpenInterface(options *singTun.Options, platformOptions option.TunPlatformOptions) (singTun.Tun, error) {
	globalMu.Lock()
	tunFd := globalTunFd
	globalMu.Unlock()
	if tunFd <= 0 {
		return nil, fmt.Errorf("no TUN fd provided by VpnService.Builder.establish()")
	}

	// Duplicate the fd so that sing-box closing its copy does not double-close
	// Java's ParcelFileDescriptor. The original fd remains owned by the Android
	// app; the duplicated fd is owned by sing-box and closed on tun.Close().
	dupFd, err := syscall.Dup(tunFd)
	if err != nil {
		return nil, fmt.Errorf("dup tun fd %d: %w", tunFd, err)
	}
	options.FileDescriptor = dupFd

	// Record TUN addresses for MyInterfaceAddress().
	addrs := make([]netip.Addr, 0, len(options.Inet4Address)+len(options.Inet6Address))
	for _, prefix := range options.Inet4Address {
		addrs = append(addrs, prefix.Addr())
	}
	for _, prefix := range options.Inet6Address {
		addrs = append(addrs, prefix.Addr())
	}
	globalMu.Lock()
	globalTunAddrs = addrs
	globalMu.Unlock()

	// sing-tun's NativeTun queries the real interface name via TUNGETIFF ioctl
	// on the duplicated fd when Name() is called; no manual ioctl needed here.
	return singTun.New(*options)
}

func (p *androidPlatform) ProcessPlatformOptions(options option.TunPlatformOptions) error {
	return nil
}

func (p *androidPlatform) UsePlatformDefaultInterfaceMonitor() bool {
	return false
}

func (p *androidPlatform) CreateDefaultInterfaceMonitor(log logger.Logger) singTun.DefaultInterfaceMonitor {
	return nil
}

func (p *androidPlatform) UsePlatformNetworkInterfaces() bool {
	return false
}

func (p *androidPlatform) NetworkInterfaces() ([]adapter.NetworkInterface, error) {
	return nil, nil
}

func (p *androidPlatform) UnderNetworkExtension() bool {
	return false
}

func (p *androidPlatform) NetworkExtensionIncludeAllNetworks() bool {
	return false
}

func (p *androidPlatform) ClearDNSCache() {}

func (p *androidPlatform) RequestPermissionForWIFIState() error {
	return nil
}

func (p *androidPlatform) ReadWIFIState(ctx context.Context) adapter.WIFIState {
	return adapter.WIFIState{}
}

func (p *androidPlatform) UsePlatformConnectionOwnerFinder() bool {
	return false
}

func (p *androidPlatform) FindConnectionOwner(request *adapter.FindConnectionOwnerRequest) (*adapter.ConnectionOwner, error) {
	return nil, fmt.Errorf("FindConnectionOwner not supported")
}

func (p *androidPlatform) UsePlatformWIFIMonitor() bool {
	return false
}

func (p *androidPlatform) UsePlatformNotification() bool {
	return false
}

func (p *androidPlatform) SendNotification(notification *adapter.Notification) error {
	return nil
}

func (p *androidPlatform) CancelNotification(identifier string, typeID int32) error {
	return nil
}

func (p *androidPlatform) MyInterfaceAddress() []netip.Addr {
	globalMu.Lock()
	defer globalMu.Unlock()
	return globalTunAddrs
}

func (p *androidPlatform) UsePlatformNeighborResolver() bool {
	return false
}

func (p *androidPlatform) StartNeighborMonitor(listener adapter.NeighborUpdateListener) error {
	return fmt.Errorf("StartNeighborMonitor not supported")
}

func (p *androidPlatform) CloseNeighborMonitor(listener adapter.NeighborUpdateListener) error {
	return nil
}

func (p *androidPlatform) UsePlatformShell() bool {
	return false
}

func (p *androidPlatform) CheckPlatformShell() error {
	return nil
}

func (p *androidPlatform) OpenShellSession(user *adapter.PlatformUser, command string, env []string, term string, rows int32, cols int32) (adapter.ShellSession, error) {
	return nil, fmt.Errorf("OpenShellSession not supported")
}

func (p *androidPlatform) LookupUser(username string) (*adapter.PlatformUser, error) {
	return nil, fmt.Errorf("LookupUser not supported")
}

func (p *androidPlatform) LookupSFTPServer() (string, error) {
	return "", fmt.Errorf("LookupSFTPServer not supported")
}

func (p *androidPlatform) ReadSystemSSHHostKey() ([]byte, error) {
	return nil, fmt.Errorf("ReadSystemSSHHostKey not supported")
}

func (p *androidPlatform) TailscaleHostname() string {
	return ""
}

func (p *androidPlatform) UsePlatformBridge() bool {
	return false
}

func (p *androidPlatform) CreateBridge(options adapter.BridgeOptions) (adapter.BridgeSession, error) {
	return nil, fmt.Errorf("CreateBridge not supported")
}

// --- Context creation with minimal registries (same as Windows build) ---

func unidtkContext() context.Context {
	inbounds := inbound.NewRegistry()
	sbTun.RegisterInbound(inbounds)
	socks.RegisterInbound(inbounds)

	outbounds := outbound.NewRegistry()
	direct.RegisterOutbound(outbounds)
	vless.RegisterOutbound(outbounds)
	trojan.RegisterOutbound(outbounds)

	dnsTransports := dns.NewTransportRegistry()
	transport.RegisterTCP(dnsTransports)
	transport.RegisterUDP(dnsTransports)
	local.RegisterTransport(dnsTransports)

	ctx := box.Context(
		context.Background(),
		inbounds,
		outbounds,
		endpoint.NewRegistry(),
		provider.NewRegistry(),
		dnsTransports,
		service.NewRegistry(),
		certificate.NewRegistry(),
	)

	// Register the Android platform interface so the TUN inbound uses our
	// OpenInterface (fd from VpnService) and the dialer calls protect().
	ctx = singService.ContextWith[adapter.PlatformInterface](ctx, &androidPlatform{})

	return ctx
}

// --- Runtime configuration (matches Windows build, 16 MiB for Android) ---

func configureRuntime() {
	if os.Getenv("GOMAXPROCS") == "" {
		runtime.GOMAXPROCS(1)
	}
	if os.Getenv("GOGC") == "" {
		debug.SetGCPercent(25)
	}
	if os.Getenv("GOMEMLIMIT") == "" {
		debug.SetMemoryLimit(16 << 20) // 16 MiB — safe for Android gVisor/system TUN
	}
}

// --- C ABI exports ---

func writeErr(errBuf *C.char, errCap C.int, msg string) {
	if errBuf == nil || errCap <= 0 {
		return
	}
	buf := []byte(msg)
	n := len(buf)
	if n > int(errCap)-1 {
		n = int(errCap) - 1
	}
	for i := 0; i < n; i++ {
		*(*C.char)(unsafe.Pointer(uintptr(unsafe.Pointer(errBuf)) + uintptr(i))) = C.char(buf[i])
	}
	*(*C.char)(unsafe.Pointer(uintptr(unsafe.Pointer(errBuf)) + uintptr(n))) = 0
}

//export unidtk_vpn_start
func unidtk_vpn_start(configJson *C.char, tunFd C.int, protectCb C.unidtk_protect_fn, errBuf *C.char, errCap C.int) C.int {
	globalMu.Lock()
	defer globalMu.Unlock()

	// Stop previous instance if still running (clean restart).
	if globalInstance != nil {
		if globalCancel != nil {
			globalCancel()
			globalCancel = nil
		}
		globalInstance.Close()
		globalInstance = nil
	}

	configureRuntime()

	if configJson == nil {
		writeErr(errBuf, errCap, "config_json is null")
		return -1
	}
	if tunFd <= 0 {
		writeErr(errBuf, errCap, "tun_fd is invalid")
		return -1
	}

	globalTunFd = int(tunFd)
	globalProtect = protectCb

	configStr := C.GoString(configJson)
	ctx := unidtkContext()
	opts, err := json.UnmarshalExtendedContext[option.Options](ctx, []byte(configStr))
	if err != nil {
		writeErr(errBuf, errCap, fmt.Sprintf("decode config: %v", err))
		return -1
	}
	// Drop the permanent reflection struct-field cache after one-time parse.
	json.ClearCache()

	runCtx, cancel := context.WithCancel(singService.ExtendContext(ctx))

	instance, err := box.New(box.Options{Context: runCtx, Options: opts})
	if err != nil {
		cancel()
		writeErr(errBuf, errCap, fmt.Sprintf("create box: %v", err))
		return -1
	}

	if err := instance.Start(); err != nil {
		cancel()
		instance.Close()
		writeErr(errBuf, errCap, fmt.Sprintf("start box: %v", err))
		return -1
	}

	// One-shot post-startup reclaim: frees transient startup allocations
	// instead of waiting for Go's idle GC + background scavenger.
	runtime.GC()
	debug.FreeOSMemory()

	globalInstance = instance
	globalCancel = cancel
	return 0
}

//export unidtk_vpn_stop
func unidtk_vpn_stop() C.int {
	globalMu.Lock()
	defer globalMu.Unlock()

	if globalInstance == nil {
		return 0 // idempotent
	}

	if globalCancel != nil {
		globalCancel()
		globalCancel = nil
	}
	globalInstance.Close()
	globalInstance = nil
	globalTunFd = 0
	globalProtect = nil
	globalTunAddrs = nil

	runtime.GC()
	debug.FreeOSMemory()
	return 0
}

//export unidtk_vpn_is_running
func unidtk_vpn_is_running() C.int {
	globalMu.Lock()
	defer globalMu.Unlock()
	if globalInstance != nil {
		return 1
	}
	return 0
}

//export unidtk_vpn_version
func unidtk_vpn_version() *C.char {
	globalMu.Lock()
	defer globalMu.Unlock()
	if versionCString == nil {
		versionCString = C.CString(SBConstant.Version + "-unidtk-android")
	}
	return versionCString
}

func main() {}
