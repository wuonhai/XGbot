package tools

import (
	"net/url"
	"os"
	"path/filepath"
	"runtime"
	"strings"
)

const narrowNoBreakSpace = '\u202F'

// PathCandidate pairs a display spelling with its lexically resolved absolute path.
type PathCandidate struct {
	Spelling     string
	AbsolutePath string
}

func isUnicodeSpace(r rune) bool {
	return r == '\u00A0' ||
		(r >= '\u2000' && r <= '\u200A') ||
		r == '\u202F' ||
		r == '\u205F' ||
		r == '\u3000'
}

// NormalizeUnicodeSpaces replaces special Unicode spaces (NBSP, thin spaces, U+202F, U+3000, etc.)
// with plain ASCII space.
func NormalizeUnicodeSpaces(input string) string {
	var b strings.Builder
	b.Grow(len(input))
	for _, r := range input {
		if isUnicodeSpace(r) {
			b.WriteByte(' ')
		} else {
			b.WriteRune(r)
		}
	}
	return b.String()
}

func homeDir() string {
	if runtime.GOOS == "windows" {
		if v := os.Getenv("USERPROFILE"); v != "" {
			return v
		}
		drive := os.Getenv("HOMEDRIVE")
		path := os.Getenv("HOMEPATH")
		if drive != "" && path != "" {
			return filepath.Join(drive, path)
		}
		if v := os.Getenv("HOME"); v != "" {
			return v
		}
		if h, err := os.UserHomeDir(); err == nil {
			return h
		}
		return ""
	}
	if v := os.Getenv("HOME"); v != "" {
		return v
	}
	if h, err := os.UserHomeDir(); err == nil {
		return h
	}
	return ""
}

// NormalizeMSYSPath converts Git Bash / MSYS / Cygwin / WSL drive paths
// (/c/..., /C/..., /mnt/c/..., /cygdrive/c/...) and /tmp / /tmp/... paths
// into native Windows paths using tempDir.
// Leaves normal Windows paths, UNC paths, relative paths, and unrelated Unix paths untouched.
func NormalizeMSYSPath(p string, tempDir string) string {
	if !strings.HasPrefix(p, "/") || strings.HasPrefix(p, "//") || strings.Contains(p, `\`) {
		return p
	}

	if p == "/tmp" || p == "/tmp/" {
		base := strings.ReplaceAll(tempDir, "/", `\`)
		trimmed := strings.TrimRight(base, `\`)
		if trimmed == "" {
			return base
		}
		return trimmed
	}
	if sub, ok := strings.CutPrefix(p, "/tmp/"); ok {
		base := strings.ReplaceAll(tempDir, "/", `\`)
		trimmed := strings.TrimRight(base, `\`)
		subWin := strings.ReplaceAll(sub, "/", `\`)
		if subWin == "" {
			return trimmed
		}
		return trimmed + `\` + subWin
	}

	rest := strings.TrimPrefix(p, "/")
	afterPrefix := rest
	if s, ok := strings.CutPrefix(rest, "mnt/"); ok {
		afterPrefix = s
	} else if s, ok := strings.CutPrefix(rest, "cygdrive/"); ok {
		afterPrefix = s
	}

	if len(afterPrefix) == 0 {
		return p
	}
	drive := afterPrefix[0]
	if !((drive >= 'a' && drive <= 'z') || (drive >= 'A' && drive <= 'Z')) {
		return p
	}
	upperDrive := strings.ToUpper(string(drive))
	tail := afterPrefix[1:]
	if tail == "" {
		return upperDrive + `:\`
	}
	if suffix, ok := strings.CutPrefix(tail, "/"); ok {
		return upperDrive + `:\` + strings.ReplaceAll(suffix, "/", `\`)
	}
	return p
}

func normalizeWindowsShellPath(filePath string) string {
	if runtime.GOOS != "windows" {
		return filePath
	}
	return NormalizeMSYSPath(filePath, os.TempDir())
}

func fileURLToPath(raw string) (string, bool) {
	rest, ok := strings.CutPrefix(raw, "file://")
	if !ok {
		return "", false
	}
	var pathPart string
	if afterLocalhost, ok := strings.CutPrefix(rest, "localhost/"); ok {
		pathPart = "/" + afterLocalhost
	} else if strings.HasPrefix(rest, "/") {
		pathPart = rest
	} else {
		if runtime.GOOS == "windows" {
			decoded, err := url.PathUnescape(rest)
			if err != nil {
				decoded = rest
			}
			return `\\` + strings.ReplaceAll(decoded, "/", `\`), true
		}
		return "", false
	}
	decoded, err := url.PathUnescape(pathPart)
	if err != nil {
		decoded = pathPart
	}
	if runtime.GOOS == "windows" {
		stripped := strings.TrimPrefix(decoded, "/")
		if len(stripped) >= 2 &&
			((stripped[0] >= 'a' && stripped[0] <= 'z') || (stripped[0] >= 'A' && stripped[0] <= 'Z')) &&
			stripped[1] == ':' {
			return strings.ReplaceAll(stripped, "/", `\`), true
		}
	}
	return decoded, true
}

// ExpandPath expands leading ~ / ~/ (and ~\ on Windows), file:// URLs, and
// Windows shell drive paths (/c/..., /tmp/...).
func ExpandPath(raw string) string {
	normalized := normalizeWindowsShellPath(raw)

	if normalized == "~" {
		if h := homeDir(); h != "" {
			return h
		}
	}
	if rest, ok := strings.CutPrefix(normalized, "~/"); ok {
		if h := homeDir(); h != "" {
			return filepath.Join(h, rest)
		}
	}
	if runtime.GOOS == "windows" {
		if rest, ok := strings.CutPrefix(normalized, `~\`); ok {
			if h := homeDir(); h != "" {
				return filepath.Join(h, rest)
			}
		}
	}
	if strings.HasPrefix(normalized, "file://") {
		if decoded, ok := fileURLToPath(normalized); ok {
			return decoded
		}
	}
	return normalized
}

// ResolveToCWD resolves raw relative to cwd, expanding ~ and MSYS paths and cleaning lexically.
func ResolveToCWD(cwd, raw string) string {
	expanded := ExpandPath(raw)
	if filepath.IsAbs(expanded) {
		return filepath.Clean(expanded)
	}
	base := ExpandPath(cwd)
	if !filepath.IsAbs(base) {
		if procCWD, err := os.Getwd(); err == nil {
			base = filepath.Join(procCWD, base)
		}
	}
	return filepath.Clean(filepath.Join(base, expanded))
}

// ComparisonKey returns a platform-aware canonical comparison key for path
// (lexically resolved absolute path; strips \\?\ and lowercases on Windows).
func ComparisonKey(p string) string {
	resolved := ExpandPath(p)
	if !filepath.IsAbs(resolved) {
		if procCWD, err := os.Getwd(); err == nil {
			resolved = filepath.Join(procCWD, resolved)
		}
	}
	resolved = filepath.Clean(resolved)
	if runtime.GOOS == "windows" {
		resolved = strings.TrimPrefix(resolved, `\\?\`)
		return strings.ToLower(resolved)
	}
	return resolved
}

func replaceAMPMNarrowSpace(input string) string {
	var b strings.Builder
	b.Grow(len(input) + 8)
	for i := 0; i < len(input); {
		if input[i] == ' ' && i+3 < len(input) && input[i+3] == '.' {
			a := input[i+1]
			c := input[i+2]
			if (a == 'A' || a == 'a' || a == 'P' || a == 'p') && (c == 'M' || c == 'm') {
				b.WriteRune(narrowNoBreakSpace)
				b.WriteByte(a)
				b.WriteByte(c)
				b.WriteByte('.')
				i += 4
				continue
			}
		}
		b.WriteByte(input[i])
		i++
	}
	return b.String()
}

func pathVariants(p string) []string {
	return []string{
		p,
		replaceAMPMNarrowSpace(p),
		strings.ReplaceAll(p, "'", "\u2019"),
	}
}

// ReadCandidates returns deduplicated path candidates in Pi's lookup order:
// path as written, macOS/Unicode variants, and Unicode-space-normalized forms.
func ReadCandidates(cwd, raw string) []PathCandidate {
	plain := NormalizeUnicodeSpaces(raw)
	all := make([]string, 0, 6)
	all = append(all, pathVariants(raw)...)
	if plain != raw {
		all = append(all, pathVariants(plain)...)
	}

	seen := make(map[string]struct{}, len(all))
	out := make([]PathCandidate, 0, len(all))
	for _, spelling := range all {
		abs := ResolveToCWD(cwd, spelling)
		key := abs
		if runtime.GOOS == "windows" {
			key = strings.ToLower(abs)
		}
		if _, dup := seen[key]; dup {
			continue
		}
		seen[key] = struct{}{}
		out = append(out, PathCandidate{
			Spelling:     spelling,
			AbsolutePath: abs,
		})
	}
	return out
}

// ResolveReadPath returns the first candidate path in cwd that exists on disk
// (via os.Lstat), falling back to the primary resolved path when none exist.
func ResolveReadPath(cwd, raw string) string {
	candidates := ReadCandidates(cwd, raw)
	for _, c := range candidates {
		_, err := os.Lstat(c.AbsolutePath)
		if err == nil {
			return c.AbsolutePath
		}
		if !os.IsNotExist(err) {
			return c.AbsolutePath
		}
	}
	if len(candidates) > 0 {
		return candidates[0].AbsolutePath
	}
	return ResolveToCWD(cwd, raw)
}
