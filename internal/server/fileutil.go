package server

import (
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"time"
)

// nowMillis returns current Unix timestamp in milliseconds.
func nowMillis() int64 {
	return time.Now().UnixMilli()
}

// atomicWriteFile writes data to a temporary file in the target's parent directory,
// sets permissions on Unix, syncs to disk, closes the file handle, and renames over path.
func atomicWriteFile(path string, data []byte, unixPerm os.FileMode) error {
	parent := filepath.Dir(path)
	if err := os.MkdirAll(parent, 0o755); err != nil {
		return fmt.Errorf("mkdir %s: %w", parent, err)
	}
	tmp, err := os.CreateTemp(parent, ".xgbot-tmp-*")
	if err != nil {
		return fmt.Errorf("create temp file: %w", err)
	}
	tmpName := tmp.Name()
	cleanup := true
	defer func() {
		if cleanup {
			_ = os.Remove(tmpName)
		}
	}()

	if _, err := tmp.Write(data); err != nil {
		_ = tmp.Close()
		return fmt.Errorf("write temp file: %w", err)
	}
	if runtime.GOOS != "windows" && unixPerm != 0 {
		_ = tmp.Chmod(unixPerm)
	}
	if err := tmp.Sync(); err != nil {
		_ = tmp.Close()
		return fmt.Errorf("sync temp file: %w", err)
	}
	if err := tmp.Close(); err != nil {
		return fmt.Errorf("close temp file: %w", err)
	}
	if err := os.Rename(tmpName, path); err != nil {
		return fmt.Errorf("rename temp file to %s: %w", path, err)
	}
	cleanup = false
	if runtime.GOOS != "windows" {
		if dir, err := os.Open(parent); err == nil {
			_ = dir.Sync()
			_ = dir.Close()
		}
	}
	return nil
}
