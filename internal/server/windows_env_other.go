//go:build !windows

package server

// lookupWindowsRegistryEnv is a no-op on non-Windows platforms.
func lookupWindowsRegistryEnv(_ string) (string, bool) {
	return "", false
}
