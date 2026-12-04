package main

import (
	"context"
	"fmt"
	"os"
	"os/signal"
	"runtime"
	"runtime/debug"
	"syscall"

	box "github.com/sagernet/sing-box"
	"github.com/sagernet/sing-box/adapter/certificate"
	"github.com/sagernet/sing-box/adapter/endpoint"
	"github.com/sagernet/sing-box/adapter/inbound"
	"github.com/sagernet/sing-box/adapter/outbound"
	"github.com/sagernet/sing-box/adapter/provider"
	"github.com/sagernet/sing-box/adapter/service"
	C "github.com/sagernet/sing-box/constant"
	"github.com/sagernet/sing-box/dns"
	"github.com/sagernet/sing-box/dns/transport"
	"github.com/sagernet/sing-box/dns/transport/local"
	"github.com/sagernet/sing-box/option"
	"github.com/sagernet/sing-box/protocol/direct"
	"github.com/sagernet/sing-box/protocol/socks"
	"github.com/sagernet/sing-box/protocol/trojan"
	"github.com/sagernet/sing-box/protocol/tun"
	"github.com/sagernet/sing-box/protocol/vless"
	"github.com/sagernet/sing/common/json"
	singService "github.com/sagernet/sing/service"
)

func unidtkContext() context.Context {
	inbounds := inbound.NewRegistry()
	tun.RegisterInbound(inbounds)
	socks.RegisterInbound(inbounds)

	outbounds := outbound.NewRegistry()
	direct.RegisterOutbound(outbounds)
	vless.RegisterOutbound(outbounds)
	trojan.RegisterOutbound(outbounds)

	dnsTransports := dns.NewTransportRegistry()
	transport.RegisterTCP(dnsTransports)
	transport.RegisterUDP(dnsTransports)
	local.RegisterTransport(dnsTransports)

	return box.Context(
		context.Background(),
		inbounds,
		outbounds,
		endpoint.NewRegistry(),
		provider.NewRegistry(),
		dnsTransports,
		service.NewRegistry(),
		certificate.NewRegistry(),
	)
}

func loadOptions(ctx context.Context, path string) (option.Options, error) {
	content, err := os.ReadFile(path)
	if err != nil {
		return option.Options{}, fmt.Errorf("read config %s: %w", path, err)
	}
	opts, err := json.UnmarshalExtendedContext[option.Options](ctx, content)
	if err != nil {
		return option.Options{}, fmt.Errorf("decode config %s: %w", path, err)
	}
	// Config JSON is parsed once at process start; drop the permanent reflection
	// struct-field cache (~165 KiB) so it does not stay resident for the whole session.
	json.ClearCache()
	return opts, nil
}

func parseConfigPath(args []string) (string, error) {
	for i := 0; i < len(args); i++ {
		if (args[i] == "-c" || args[i] == "--config") && i+1 < len(args) {
			return args[i+1], nil
		}
	}
	return "", fmt.Errorf("missing -c <config-path>")
}

func configureRuntime() {
	// Single-user desktop tunnel: 1 Go P halves per-P mcache/sync.Pool caches
	// and avoids multi-shard LRU overhead while easily saturating desktop WAN.
	if os.Getenv("GOMAXPROCS") == "" {
		runtime.GOMAXPROCS(1)
	}
	// Tight GC ratio + soft memory limit keep Go heap inside a single 4 MiB
	// arena without GC thrashing under bursts (overridable via env for tuning).
	if os.Getenv("GOGC") == "" {
		debug.SetGCPercent(25)
	}
	if os.Getenv("GOMEMLIMIT") == "" {
		debug.SetMemoryLimit(8 << 20)
	}
}

func main() {
	configureRuntime()
	if len(os.Args) < 2 {
		fmt.Fprintln(os.Stderr, "usage: unidtk-vpn-core <run|check|version> [-c config.json]")
		os.Exit(2)
	}
	switch os.Args[1] {
	case "version":
		fmt.Printf("sing-box version %s\nEnvironment: %s %s/%s\n", C.Version, runtime.Version(), runtime.GOOS, runtime.GOARCH)
	case "check":
		path, err := parseConfigPath(os.Args[2:])
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
		ctx := unidtkContext()
		opts, err := loadOptions(ctx, path)
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
		runCtx, cancel := context.WithCancel(singService.ExtendContext(ctx))
		defer cancel()
		instance, err := box.New(box.Options{Context: runCtx, Options: opts})
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
		_ = instance.Close()
	case "run":
		path, err := parseConfigPath(os.Args[2:])
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
		ctx := unidtkContext()
		opts, err := loadOptions(ctx, path)
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
		runCtx, cancel := context.WithCancel(singService.ExtendContext(ctx))
		defer cancel()
		instance, err := box.New(box.Options{Context: runCtx, Options: opts})
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
		if err := instance.Start(); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
		// One-shot post-startup reclaim: frees the ~2.1 MiB transient startup burst
		// from net.adapterAddresses and JSON config decoding via VirtualFree(MEM_DECOMMIT)
		// instead of waiting for Go's 2-minute idle GC + background scavenger.
		runtime.GC()
		debug.FreeOSMemory()

		sig := make(chan os.Signal, 1)
		signal.Notify(sig, os.Interrupt, syscall.SIGTERM)
		<-sig
		cancel()
		_ = instance.Close()
	default:
		fmt.Fprintf(os.Stderr, "unknown command: %s\n", os.Args[1])
		os.Exit(2)
	}
}
