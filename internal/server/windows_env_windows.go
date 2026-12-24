//go:build windows

package server

import (
	"strings"

	"golang.org/x/sys/windows/registry"
)

// lookupWindowsRegistryEnv reads an environment variable directly from the Windows
// registry (HKCU\Environment first, then HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment)
// using native Win32 registry APIs with zero subprocess spawning.
func lookupWindowsRegistryEnv(name string) (string, bool) {
	hives := []struct {
		root registry.Key
		path string
	}{
		{registry.CURRENT_USER, `Environment`},
		{registry.LOCAL_MACHINE, `SYSTEM\CurrentControlSet\Control\Session Manager\Environment`},
	}

	for _, hive := range hives {
		k, err := registry.OpenKey(hive.root, hive.path, registry.QUERY_VALUE)
		if err != nil {
			continue
		}
		val, valType, err := k.GetStringValue(name)
		_ = k.Close()
		if err != nil {
			continue
		}
		if valType == registry.EXPAND_SZ {
			if expanded, expErr := registry.ExpandString(val); expErr == nil {
				val = expanded
			}
		}
		if strings.TrimSpace(val) != "" {
			return val, true
		}
	}
	return "", false
}
