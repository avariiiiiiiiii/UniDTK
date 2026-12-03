package main

import (
	"context"
	"fmt"
	"os"
	"os/signal"
	"runtime"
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

func main() {
	if os.Getenv("GOMAXPROCS") == "" {
		runtime.GOMAXPROCS(2)
	}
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
