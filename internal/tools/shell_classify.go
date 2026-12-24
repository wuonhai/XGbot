package tools

import (
	"path/filepath"
	"strings"
	"unicode"
)

// IsReadOnlyShellCommand performs a conservative static check on a shell command string.
// It returns true ONLY when every chained/piped segment is provably read-only and contains
// no output redirection, command substitution, subshells, or mutating flags.
func IsReadOnlyShellCommand(cmd string) bool {
	trimmed := strings.TrimSpace(cmd)
	if trimmed == "" {
		return false
	}
	if hasUnsafeShellSyntax(trimmed) {
		return false
	}
	segments := splitShellSegments(trimmed)
	if len(segments) == 0 {
		return false
	}
	for _, seg := range segments {
		tokens := tokenizeShellSegment(seg)
		if len(tokens) == 0 {
			return false
		}
		if !isReadOnlySegment(tokens) {
			return false
		}
	}
	return true
}

// IsSafeDefaultShellCommand returns true for read-only commands AND common low-risk
// local dev/check/test/workspace commands (go test, npm test, pytest, cargo check,
// relative mkdir/touch, etc.) without redirections, subshells, or high-risk flags.
func IsSafeDefaultShellCommand(cmd string) bool {
	trimmed := strings.TrimSpace(cmd)
	if trimmed == "" {
		return false
	}
	if hasUnsafeShellSyntax(trimmed) || IsHighRiskShellCommand(trimmed) {
		return false
	}
	segments := splitShellSegments(trimmed)
	if len(segments) == 0 {
		return false
	}
	for _, seg := range segments {
		tokens := tokenizeShellSegment(seg)
		if len(tokens) == 0 {
			return false
		}
		if !isReadOnlySegment(tokens) && !isSafeDevSegment(tokens) {
			return false
		}
	}
	return true
}

func isSafeRelativeWorkspacePath(p string) bool {
	p = strings.TrimSpace(p)
	if p == "" || strings.HasPrefix(p, "-") {
		return false
	}
	if strings.HasPrefix(p, "/") || strings.HasPrefix(p, "\\") || strings.HasPrefix(p, "~") {
		return false
	}
	if len(p) >= 2 && p[1] == ':' {
		return false
	}
	clean := filepath.Clean(p)
	return clean != ".." && !strings.HasPrefix(clean, ".."+string(filepath.Separator))
}

func isEnvAssignment(tok string) bool {
	eq := strings.IndexByte(tok, '=')
	if eq <= 0 {
		return false
	}
	for i, r := range tok[:eq] {
		if i == 0 && !(unicode.IsLetter(r) || r == '_') {
			return false
		}
		if !(unicode.IsLetter(r) || unicode.IsDigit(r) || r == '_') {
			return false
		}
	}
	return true
}

func isSafeDevSegment(tokens []string) bool {
	i := 0
	for i < len(tokens) && isEnvAssignment(tokens[i]) {
		i++
	}
	if i >= len(tokens) {
		return false
	}
	cmd := normalizeCmdName(tokens[i])
	args := tokens[i+1:]
	switch cmd {
	case "go":
		if len(args) == 0 {
			return false
		}
		switch args[0] {
		case "test", "vet", "build", "fmt", "doc", "list", "env", "version":
			return true
		case "mod":
			return len(args) >= 2 && (args[1] == "tidy" || args[1] == "verify" || args[1] == "graph" || args[1] == "why")
		}
		return false
	case "cargo":
		if len(args) == 0 {
			return false
		}
		switch args[0] {
		case "test", "check", "clippy", "build", "fmt", "doc", "metadata", "--version", "-V":
			return true
		}
		return false
	case "node":
		if len(args) == 0 {
			return false
		}
		return args[0] == "--test" || args[0] == "-v" || args[0] == "--version"
	case "npm", "pnpm", "yarn", "bun":
		if len(args) == 0 {
			return false
		}
		switch args[0] {
		case "test", "ls", "list", "-v", "--version":
			return true
		case "run":
			if len(args) >= 2 {
				switch strings.ToLower(args[1]) {
				case "test", "build", "lint", "check", "typecheck", "format", "fmt":
					return true
				}
			}
		}
		return false
	case "npx":
		if len(args) == 0 {
			return false
		}
		switch strings.ToLower(args[0]) {
		case "tsc", "eslint", "prettier", "vitest", "jest":
			return true
		}
		return false
	case "pytest", "mypy", "flake8", "tsc", "eslint", "vitest", "jest":
		return true
	case "ruff":
		return len(args) >= 1 && (args[0] == "check" || args[0] == "format" || args[0] == "--version")
	case "python", "python3", "py":
		if len(args) >= 2 && args[0] == "-m" {
			switch args[1] {
			case "pytest", "unittest", "mypy", "ruff", "flake8", "json.tool":
				return true
			}
		}
		return len(args) == 1 && (args[0] == "-V" || args[0] == "--version")
	case "uv":
		if len(args) >= 2 && args[0] == "run" {
			switch args[1] {
			case "pytest", "ruff", "mypy", "flake8":
				return true
			}
		}
		return len(args) == 1 && (args[0] == "-V" || args[0] == "--version")
	case "mkdir", "touch":
		hasPath := false
		for _, a := range args {
			if a == "-p" || a == "--parents" {
				continue
			}
			if !isSafeRelativeWorkspacePath(a) {
				return false
			}
			hasPath = true
		}
		return hasPath
	default:
		return false
	}
}

// IsHighRiskShellCommand identifies destructive, privilege-escalating, or remote-mutating shell commands.
func IsHighRiskShellCommand(cmd string) bool {
	trimmed := strings.TrimSpace(cmd)
	if trimmed == "" {
		return false
	}
	if decision := InspectShellCommand(trimmed); !decision.Allowed {
		return true
	}
	lower := strings.ToLower(trimmed)
	for _, seg := range splitShellSegments(lower) {
		tokens := tokenizeShellSegment(seg)
		if len(tokens) == 0 {
			continue
		}
		base := normalizeCmdName(tokens[0])
		switch base {
		case "rm", "rmdir", "del", "erase", "remove-item", "ri", "rd",
			"sudo", "su", "doas", "runas", "chmod", "chown", "chgrp",
			"mkfs", "dd", "format", "diskpart", "shutdown", "reboot",
			"kill", "pkill", "killall", "taskkill", "stop-process",
			"reg", "sc", "netsh", "iptables", "ufw", "systemctl":
			return true
		case "git":
			if len(tokens) >= 2 {
				switch tokens[1] {
				case "push", "reset", "clean", "rebase", "filter-branch":
					return true
				case "checkout", "restore":
					for _, t := range tokens[2:] {
						if t == "--" || t == "." || t == "-f" || t == "--force" {
							return true
						}
					}
				}
			}
		}
	}
	if (strings.Contains(lower, "curl ") || strings.Contains(lower, "wget ") || strings.Contains(lower, "irm ")) &&
		(strings.Contains(lower, "| sh") || strings.Contains(lower, "| bash") || strings.Contains(lower, "| iex")) {
		return true
	}
	return false
}

// ShellAllowScopeKey derives a coarse session-allowlist scope key (e.g. "bash:git", "bash:python", "write").
func ShellAllowScopeKey(toolName, cmd string) string {
	switch strings.ToLower(strings.TrimSpace(toolName)) {
	case "bash", "zsh", "sh", "powershell", "shell":
		for _, seg := range splitShellSegments(cmd) {
			tokens := tokenizeShellSegment(seg)
			if len(tokens) == 0 {
				continue
			}
			base := normalizeCmdName(tokens[0])
			if base == "" || base == "cd" || base == "set-location" || base == "sl" {
				continue
			}
			return strings.ToLower(toolName) + ":" + base
		}
		return strings.ToLower(toolName)
	default:
		return strings.ToLower(strings.TrimSpace(toolName))
	}
}

func hasUnsafeShellSyntax(s string) bool {
	inSingle := false
	inDouble := false
	for i := 0; i < len(s); i++ {
		ch := s[i]
		if ch == '\\' && !inSingle && i+1 < len(s) {
			i++
			continue
		}
		if ch == '\'' && !inDouble {
			inSingle = !inSingle
			continue
		}
		if ch == '"' && !inSingle {
			inDouble = !inDouble
			continue
		}
		if inSingle {
			continue
		}
		// Reject command substitution even inside double quotes.
		if ch == '`' {
			return true
		}
		if ch == '$' && i+1 < len(s) && s[i+1] == '(' {
			return true
		}
		if inDouble {
			continue
		}
		// Reject newlines, redirections, subshells, background execution.
		switch ch {
		case '\n', '\r', '>', '(', ')':
			return true
		case '<':
			if i+1 < len(s) && s[i+1] == '(' {
				return true
			}
		case '&':
			// Allow && only; reject single & (background).
			if i+1 < len(s) && s[i+1] == '&' {
				i++
			} else {
				return true
			}
		}
	}
	return inSingle || inDouble
}

func splitShellSegments(s string) []string {
	var parts []string
	var cur strings.Builder
	inSingle := false
	inDouble := false
	flush := func() {
		seg := strings.TrimSpace(cur.String())
		if seg != "" {
			parts = append(parts, seg)
		}
		cur.Reset()
	}
	for i := 0; i < len(s); i++ {
		ch := s[i]
		if ch == '\\' && !inSingle && i+1 < len(s) {
			cur.WriteByte(ch)
			cur.WriteByte(s[i+1])
			i++
			continue
		}
		if ch == '\'' && !inDouble {
			inSingle = !inSingle
			cur.WriteByte(ch)
			continue
		}
		if ch == '"' && !inSingle {
			inDouble = !inDouble
			cur.WriteByte(ch)
			continue
		}
		if !inSingle && !inDouble {
			if ch == ';' {
				flush()
				continue
			}
			if ch == '&' && i+1 < len(s) && s[i+1] == '&' {
				flush()
				i++
				continue
			}
			if ch == '|' {
				flush()
				if i+1 < len(s) && s[i+1] == '|' {
					i++
				}
				continue
			}
		}
		cur.WriteByte(ch)
	}
	flush()
	return parts
}

func tokenizeShellSegment(seg string) []string {
	var tokens []string
	var cur strings.Builder
	inSingle := false
	inDouble := false
	hasToken := false
	flush := func() {
		if hasToken {
			tokens = append(tokens, cur.String())
			cur.Reset()
			hasToken = false
		}
	}
	for i := 0; i < len(seg); i++ {
		ch := seg[i]
		if ch == '\\' && !inSingle && i+1 < len(seg) {
			cur.WriteByte(seg[i+1])
			hasToken = true
			i++
			continue
		}
		if ch == '\'' && !inDouble {
			inSingle = !inSingle
			hasToken = true
			continue
		}
		if ch == '"' && !inSingle {
			inDouble = !inDouble
			hasToken = true
			continue
		}
		if !inSingle && !inDouble && unicode.IsSpace(rune(ch)) {
			flush()
			continue
		}
		cur.WriteByte(ch)
		hasToken = true
	}
	flush()
	return tokens
}

func normalizeCmdName(raw string) string {
	base := filepath.Base(strings.ReplaceAll(strings.TrimSpace(raw), `\`, "/"))
	base = strings.ToLower(base)
	base = strings.TrimSuffix(base, ".exe")
	return base
}

func isReadOnlySegment(tokens []string) bool {
	if len(tokens) == 0 {
		return false
	}
	// Reject inline env assignments like FOO=bar cmd to stay strictly conservative.
	if strings.Contains(tokens[0], "=") {
		return false
	}
	base := normalizeCmdName(tokens[0])
	args := tokens[1:]

	switch base {
	case "cd", "pwd", "ls", "dir", "ll", "tree", "stat", "file", "wc", "du", "df",
		"which", "where", "type", "realpath", "readlink", "dirname", "basename",
		"whoami", "hostname", "uname", "date", "echo", "printf", "true", "false",
		"cat", "head", "tail", "nl", "less", "more", "cut", "uniq", "tr",
		"grep", "egrep", "fgrep", "rg", "ag", "ack",
		// PowerShell read-only cmdlets
		"get-childitem", "gci", "get-content", "gc", "get-item", "gi",
		"get-location", "gl", "set-location", "sl", "select-string", "sls",
		"select-object", "measure-object", "where-object", "sort-object",
		"format-table", "format-list", "test-path", "resolve-path":
		return true
	case "sort":
		for _, a := range args {
			if a == "-o" || strings.HasPrefix(a, "-o") || a == "--output" || strings.HasPrefix(a, "--output=") {
				return false
			}
		}
		return true
	case "find":
		for _, a := range args {
			al := strings.ToLower(a)
			switch al {
			case "-delete", "-exec", "-execdir", "-ok", "-okdir", "-fprint", "-fprint0", "-fprintf", "-fls":
				return false
			}
		}
		return true
	case "git":
		return isReadOnlyGitArgs(args)
	case "go":
		if len(args) >= 1 && (args[0] == "version" || args[0] == "env" || args[0] == "list") {
			return true
		}
		return false
	case "node", "python", "python3", "rustc", "cargo":
		if len(args) == 1 && (args[0] == "-v" || args[0] == "-V" || args[0] == "--version") {
			return true
		}
		return false
	default:
		return false
	}
}

func isReadOnlyGitArgs(args []string) bool {
	// Skip safe global read flags like -C <dir> or --no-pager.
	i := 0
	for i < len(args) {
		switch args[i] {
		case "-C", "--git-dir", "--work-tree":
			i += 2
		case "--no-pager", "-P":
			i++
		default:
			goto subcmd
		}
	}
subcmd:
	if i >= len(args) {
		return false
	}
	sub := strings.ToLower(args[i])
	rest := args[i+1:]
	switch sub {
	case "status", "log", "diff", "show", "rev-parse", "describe", "ls-files", "ls-tree", "blame", "shortlog":
		return true
	case "branch":
		for _, a := range rest {
			switch a {
			case "-d", "-D", "-m", "-M", "-c", "-C", "-f", "--delete", "--move", "--copy", "--force", "--set-upstream-to", "--unset-upstream":
				return false
			}
			if !strings.HasPrefix(a, "-") {
				return false
			}
		}
		return true
	case "tag":
		if len(rest) == 0 {
			return true
		}
		for _, a := range rest {
			if a == "-l" || a == "--list" || a == "-n" {
				return true
			}
		}
		return false
	case "remote":
		return len(rest) == 0 || (len(rest) == 1 && (rest[0] == "-v" || rest[0] == "--verbose"))
	default:
		return false
	}
}
