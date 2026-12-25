package main

import (
	"context"
	"errors"
	"fmt"
	"net"
	"net/http"
	"os"
	"os/signal"
	"syscall"
	"time"
	_ "time/tzdata"

	"github.com/wuonhai/XGbot/internal/gctune"
	"github.com/wuonhai/XGbot/internal/server"
)

func main() {
	if err := run(); err != nil {
		fmt.Fprintf(os.Stderr, "xgbot: %v\n", err)
		os.Exit(1)
	}
}

func run() error {
	args := os.Args[1:]
	if len(args) > 0 && args[0] == "serve" {
		os.Args = append([]string{os.Args[0]}, args[1:]...)
	}

	cli, err := server.ParseCLIArgs()
	if err != nil {
		return err
	}
	if cli == nil {
		return nil
	}

	tuner := gctune.Start(0, 0)
	defer tuner.Stop()

	state, err := cli.IntoAppState()
	if err != nil {
		return err
	}
	defer state.Close()

	cfg := state.Config()
	activeModel := state.ActiveModel()
	addr := net.JoinHostPort(cli.Host, fmt.Sprintf("%d", cli.Port))

	listener, err := net.Listen("tcp", addr)
	if err != nil {
		return fmt.Errorf("listen %s: %w", addr, err)
	}

	webMode := "embedded"
	if cfg.WebDir != "" {
		webMode = fmt.Sprintf("disk (%s)", cfg.WebDir)
	}

	fmt.Printf(
		"xgbot listening on http://%s (provider=%s, model=%s, api=%s, web=%s, db=%s)\n",
		listener.Addr().String(),
		activeModel.Provider,
		activeModel.ID,
		activeModel.API,
		webMode,
		state.Store().Path(),
	)

	srv := &http.Server{
		Handler:           server.NewHandler(state),
		ReadHeaderTimeout: 30 * time.Second,
	}

	errCh := make(chan error, 1)
	go func() {
		errCh <- srv.Serve(listener)
	}()

	sigCh := make(chan os.Signal, 1)
	signal.Notify(sigCh, os.Interrupt, syscall.SIGTERM)

	select {
	case err := <-errCh:
		if err != nil && !errors.Is(err, http.ErrServerClosed) {
			return err
		}
		return nil
	case <-sigCh:
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		return srv.Shutdown(ctx)
	}
}
