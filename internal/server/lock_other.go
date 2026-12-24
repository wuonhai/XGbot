//go:build !windows

package server

import (
	"os"
	"syscall"
)

// tryLockFile acquires a non-blocking exclusive advisory lock on f.
func tryLockFile(f *os.File) error {
	return syscall.Flock(int(f.Fd()), syscall.LOCK_EX|syscall.LOCK_NB)
}

// unlockFile releases an advisory lock on f.
func unlockFile(f *os.File) {
	if f == nil {
		return
	}
	_ = syscall.Flock(int(f.Fd()), syscall.LOCK_UN)
}
