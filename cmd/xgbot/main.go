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

	"github.com/wuonhai/XGbot/internal/server"
)

func main() {
	if err := run(); err != nil {
		fmt.Fprintf(os.Stderr, "xgbot: %v\n", err)
		os.Exit(1)
	}
}

func run() error {
	cli, err := server.ParseCLIArgs()
	if err != nil {
		return err
	}
	if cli == nil {
		return nil
	}

	state, err := cli.IntoAppState()
	if err != nil {
		return err
	}
	defer state.Close()

	cfg := state.Config()
	activeModel := state.ActiveModel()
	toolsCount := len(state.BuildBaseTools())
	skillsCount := len(state.SkillsResult().Skills)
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
		"xgbot listening on http://%s (provider=%s, model=%s, api=%s, base_url=%s, thinking=%s, context_window=%d, max_tokens=%d, tools=%d, skills=%d, web=%s, sessions_dir=%s)\n",
		listener.Addr().String(),
		activeModel.Provider,
		activeModel.ID,
		activeModel.API,
		activeModel.BaseURL,
		cfg.DefaultThinkingLevel,
		activeModel.ContextWindow,
		activeModel.MaxTokens,
		toolsCount,
		skillsCount,
		webMode,
		cfg.SessionsDir,
	)

	srv := &http.Server{
		Handler:           server.NewHandler(state),
		ReadHeaderTimeout: 30 * time.Second,
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	errCh := make(chan error, 1)
	go func() {
		if serveErr := srv.Serve(listener); serveErr != nil && !errors.Is(serveErr, http.ErrServerClosed) {
			errCh <- serveErr
		}
		close(errCh)
	}()

	select {
	case <-ctx.Done():
		shutdownCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		_ = srv.Shutdown(shutdownCtx)
		return nil
	case serveErr := <-errCh:
		return serveErr
	}
}
