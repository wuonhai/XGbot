package tools

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"math"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"time"
	"unicode"
	"unicode/utf8"

	"github.com/wuonhai/XGbot/internal/agent"
	"github.com/wuonhai/XGbot/internal/ai"
)

const (
	DefaultShellTimeoutSecs  = 120.0
	maxShellTimeoutSecs      = 2_147_483.647
	structuredOutputMaxBytes = 1024 * 1024
	shellUpdateThrottle      = 100 * time.Millisecond

	utf8OutputPrefix            = "try { [Console]::OutputEncoding=[System.Text.Encoding]::UTF8 } catch {}\n"
	windowsPowerShellExitSuffix = "\n;\nif ($?) { exit 0 }\nif (($LASTEXITCODE -eq 0) -and (\"$($Error[0].FullyQualifiedErrorId)\" -like \"NativeCommandError*\")) { exit 0 }\nexit 1"
)

// ShellKind identifies the concrete shell backend.
type ShellKind string

const (
	ShellKindBash       ShellKind = "bash"
	ShellKindZsh        ShellKind = "zsh"
	ShellKindSh         ShellKind = "sh"
	ShellKindGitBash    ShellKind = "gitbash"
	ShellKindPowerShell ShellKind = "powershell"
)

// ToolName returns the wire tool name exposed to the model and UI.
func (k ShellKind) ToolName() string {
	switch k {
	case ShellKindBash, ShellKindGitBash:
		return "bash"
	case ShellKindZsh:
		return "zsh"
	case ShellKindSh:
		return "sh"
	case ShellKindPowerShell:
		return "powershell"
	default:
		return "bash"
	}
}

// DisplayName returns the human-readable shell name.
func (k ShellKind) DisplayName() string {
	switch k {
	case ShellKindBash, ShellKindGitBash:
		return "bash"
	case ShellKindZsh:
		return "zsh"
	case ShellKindSh:
		return "sh"
	case ShellKindPowerShell:
		return "PowerShell"
	default:
		return "bash"
	}
}

// TempFilePrefix returns the prefix used for spilled output temp files.
func (k ShellKind) TempFilePrefix() string {
	switch k {
	case ShellKindBash, ShellKindGitBash:
		return "pi-bash"
	case ShellKindZsh:
		return "pi-zsh"
	case ShellKindSh:
		return "pi-sh"
	case ShellKindPowerShell:
		return "pi-powershell"
	default:
		return "pi-shell"
	}
}

// ResolvedShell pairs a detected ShellKind with its executable path.
type ResolvedShell struct {
	Kind    ShellKind
	Program string
}

func pathBaseName(p string) string {
	idx := strings.LastIndexAny(p, `/\`)
	if idx >= 0 {
		return p[idx+1:]
	}
	return p
}

func isWSLBashTrap(p string) bool {
	norm := strings.ToLower(strings.ReplaceAll(p, `\`, "/"))
	return strings.HasSuffix(norm, "/system32/bash.exe") ||
		strings.HasSuffix(norm, "/syswow64/bash.exe") ||
		strings.HasSuffix(norm, "/windowsapps/bash.exe")
}

// ResolveShellFromCandidates selects the preferred shell deterministically from candidates.
// - Windows: prefers Git Bash (bash.exe excluding WSL traps), falls back to powershell.exe/pwsh.exe.
// - Unix: prefers bash, falls back to zsh, then sh.
func ResolveShellFromCandidates(isWindows bool, candidates []string) ResolvedShell {
	if isWindows {
		for _, c := range candidates {
			if strings.EqualFold(pathBaseName(c), "bash.exe") && !isWSLBashTrap(c) {
				return ResolvedShell{Kind: ShellKindGitBash, Program: c}
			}
		}
		for _, c := range candidates {
			base := pathBaseName(c)
			if strings.EqualFold(base, "powershell.exe") || strings.EqualFold(base, "pwsh.exe") {
				return ResolvedShell{Kind: ShellKindPowerShell, Program: c}
			}
		}
		return ResolvedShell{Kind: ShellKindPowerShell, Program: "powershell.exe"}
	}

	for _, c := range candidates {
		if pathBaseName(c) == "bash" {
			return ResolvedShell{Kind: ShellKindBash, Program: c}
		}
	}
	for _, c := range candidates {
		if pathBaseName(c) == "zsh" {
			return ResolvedShell{Kind: ShellKindZsh, Program: c}
		}
	}
	for _, c := range candidates {
		if pathBaseName(c) == "sh" {
			return ResolvedShell{Kind: ShellKindSh, Program: c}
		}
	}
	return ResolvedShell{Kind: ShellKindSh, Program: "sh"}
}

func isExistingFile(p string) bool {
	st, err := os.Stat(p)
	return err == nil && !st.IsDir()
}

func appendUniqueFile(out *[]string, seen map[string]struct{}, p string) {
	if p == "" || !isExistingFile(p) {
		return
	}
	key := p
	if runtime.GOOS == "windows" {
		key = strings.ToLower(p)
	}
	if _, ok := seen[key]; ok {
		return
	}
	seen[key] = struct{}{}
	*out = append(*out, p)
}

func findAllInPath(binaryName string) []string {
	var found []string
	seen := make(map[string]struct{})
	for _, dir := range filepath.SplitList(os.Getenv("PATH")) {
		if dir == "" {
			continue
		}
		appendUniqueFile(&found, seen, filepath.Join(dir, binaryName))
	}
	return found
}

// ResolvePlatformShell probes standard locations and PATH to choose the host shell.
func ResolvePlatformShell() ResolvedShell {
	var candidates []string
	seen := make(map[string]struct{})

	if runtime.GOOS == "windows" {
		for _, std := range []string{
			`C:\Program Files\Git\bin\bash.exe`,
			`C:\Program Files\Git\usr\bin\bash.exe`,
			`C:\Program Files (x86)\Git\bin\bash.exe`,
			`C:\Program Files (x86)\Git\usr\bin\bash.exe`,
		} {
			appendUniqueFile(&candidates, seen, std)
		}
		if lad := os.Getenv("LOCALAPPDATA"); lad != "" {
			base := filepath.Join(lad, "Programs", "Git")
			appendUniqueFile(&candidates, seen, filepath.Join(base, "bin", "bash.exe"))
			appendUniqueFile(&candidates, seen, filepath.Join(base, "usr", "bin", "bash.exe"))
		}
		for _, gitExe := range findAllInPath("git.exe") {
			gitDir := filepath.Dir(gitExe)
			appendUniqueFile(&candidates, seen, filepath.Join(gitDir, "bash.exe"))
			gitRoot := filepath.Dir(gitDir)
			appendUniqueFile(&candidates, seen, filepath.Join(gitRoot, "bin", "bash.exe"))
			appendUniqueFile(&candidates, seen, filepath.Join(gitRoot, "usr", "bin", "bash.exe"))
		}
		for _, bashExe := range findAllInPath("bash.exe") {
			appendUniqueFile(&candidates, seen, bashExe)
		}
		for _, ps := range findAllInPath("powershell.exe") {
			appendUniqueFile(&candidates, seen, ps)
		}
		for _, pwsh := range findAllInPath("pwsh.exe") {
			appendUniqueFile(&candidates, seen, pwsh)
		}
		if sysRoot := os.Getenv("SystemRoot"); sysRoot != "" {
			appendUniqueFile(&candidates, seen, filepath.Join(sysRoot, "System32", "WindowsPowerShell", "v1.0", "powershell.exe"))
		}
		return ResolveShellFromCandidates(true, candidates)
	}

	for _, name := range []string{"bash", "zsh", "sh"} {
		for _, p := range findAllInPath(name) {
			appendUniqueFile(&candidates, seen, p)
		}
		for _, dir := range []string{"/bin", "/usr/bin", "/usr/local/bin"} {
			appendUniqueFile(&candidates, seen, filepath.Join(dir, name))
		}
	}
	return ResolveShellFromCandidates(false, candidates)
}

// DefaultShellToolName returns the wire name of the detected platform shell.
func DefaultShellToolName() string {
	return ResolvePlatformShell().Kind.ToolName()
}

// --- Destructive command guard ---

// ShellGuardDecision represents the outcome of pre-spawn shell command inspection.
type ShellGuardDecision struct {
	Allowed bool
	RuleID  string
	Reason  string
}

// ShellCommandGuard inspects a shell command before execution.
type ShellCommandGuard func(command string) ShellGuardDecision

func stripOuterQuotes(tok string) string {
	if len(tok) >= 2 && ((tok[0] == '"' && tok[len(tok)-1] == '"') || (tok[0] == '\'' && tok[len(tok)-1] == '\'')) {
		return tok[1 : len(tok)-1]
	}
	return tok
}

func shellTokens(segment string) []string {
	var tokens []string
	var cur strings.Builder
	var quote byte
	for i := 0; i < len(segment); i++ {
		ch := segment[i]
		if quote != 0 {
			if ch == '\\' && quote == '"' && i+1 < len(segment) && (segment[i+1] == '"' || segment[i+1] == '\\') {
				i++
				cur.WriteByte(segment[i])
				continue
			}
			if ch == quote {
				quote = 0
			} else {
				cur.WriteByte(ch)
			}
			continue
		}
		switch ch {
		case '\'', '"':
			quote = ch
		case ' ', '\t', '\r', '\n':
			if cur.Len() > 0 {
				tokens = append(tokens, cur.String())
				cur.Reset()
			}
		default:
			cur.WriteByte(ch)
		}
	}
	if cur.Len() > 0 {
		tokens = append(tokens, cur.String())
	}
	return tokens
}

func splitStatements(script string) []string {
	var out []string
	var cur strings.Builder
	var quote byte
	flush := func() {
		s := strings.TrimSpace(cur.String())
		if s != "" {
			out = append(out, s)
		}
		cur.Reset()
	}
	for i := 0; i < len(script); i++ {
		ch := script[i]
		if quote != 0 {
			cur.WriteByte(ch)
			if ch == '\\' && quote == '"' && i+1 < len(script) {
				i++
				cur.WriteByte(script[i])
			} else if ch == quote {
				quote = 0
			}
			continue
		}
		switch ch {
		case '\'', '"':
			quote = ch
			cur.WriteByte(ch)
		case '\n', '\r', ';':
			flush()
		case '&':
			if i+1 < len(script) && script[i+1] == '&' {
				i++
				flush()
			} else {
				cur.WriteByte(ch)
			}
		case '|':
			if i+1 < len(script) && script[i+1] == '|' {
				i++
				flush()
			} else {
				cur.WriteByte(ch)
			}
		default:
			cur.WriteByte(ch)
		}
	}
	flush()
	return out
}

func splitPipeline(statement string) []string {
	var stages []string
	var cur strings.Builder
	var quote byte
	flush := func() {
		s := strings.TrimSpace(cur.String())
		if s != "" {
			stages = append(stages, s)
		}
		cur.Reset()
	}
	for i := 0; i < len(statement); i++ {
		ch := statement[i]
		if quote != 0 {
			cur.WriteByte(ch)
			if ch == '\\' && quote == '"' && i+1 < len(statement) {
				i++
				cur.WriteByte(scriptChar(statement, i))
			} else if ch == quote {
				quote = 0
			}
			continue
		}
		switch ch {
		case '\'', '"':
			quote = ch
			cur.WriteByte(ch)
		case '|':
			flush()
		default:
			cur.WriteByte(ch)
		}
	}
	flush()
	return stages
}

func scriptChar(s string, i int) byte { return s[i] }

func commandVerbIndex(tokens []string) int {
	idx := 0
	for idx < len(tokens) {
		base := strings.ToLower(pathBaseName(tokens[idx]))
		if strings.Contains(base, "=") && !strings.HasPrefix(base, "-") {
			idx++
			continue
		}
		if base == "sudo" || base == "env" || base == "command" || base == "nice" || base == "nohup" {
			idx++
			for idx < len(tokens) && strings.HasPrefix(tokens[idx], "-") {
				idx++
			}
			continue
		}
		return idx
	}
	return -1
}

func verbBase(tok string) string {
	base := strings.ToLower(pathBaseName(tok))
	base = strings.TrimSuffix(base, ".exe")
	base = strings.TrimSuffix(base, ".com")
	return base
}

func isCatastrophicRootTarget(raw string) bool {
	t := strings.TrimSpace(stripOuterQuotes(raw))
	if t == "" {
		return false
	}
	if strings.Trim(t, "/") == "" {
		return true
	}
	if rest, ok := strings.CutPrefix(t, "/"); ok {
		trimmed := strings.TrimLeft(rest, "/")
		if trimmed == "*" || trimmed == "." || trimmed == ".." {
			return true
		}
		if len(trimmed) >= 1 && ((trimmed[0] >= 'a' && trimmed[0] <= 'z') || (trimmed[0] >= 'A' && trimmed[0] <= 'Z')) {
			tail := trimmed[1:]
			if tail == "" || tail == "/" || tail == "/*" {
				return true
			}
		}
	}
	switch t {
	case "~", "~/", "~/*", "$HOME", "${HOME}", "$HOME/", "${HOME}/", "$HOME/*", "${HOME}/*", `\`, `\*`:
		return true
	}
	if len(t) >= 2 && ((t[0] >= 'a' && t[0] <= 'z') || (t[0] >= 'A' && t[0] <= 'Z')) && t[1] == ':' {
		tail := t[2:]
		if tail == "" || tail == `\` || tail == "/" || tail == `\*` || tail == "/*" {
			return true
		}
	}
	return false
}

func isRawBlockDevice(target string) bool {
	lower := strings.ToLower(stripOuterQuotes(target))
	for _, prefix := range []string{"/dev/sd", "/dev/nvme", "/dev/hd", "/dev/vd", "/dev/xvd", "/dev/disk", `\\.\physicaldrive`} {
		if strings.HasPrefix(lower, prefix) {
			return true
		}
	}
	return false
}

func inspectSingleStage(stage string, depth int) ShellGuardDecision {
	tokens := shellTokens(stage)
	verbIdx := commandVerbIndex(tokens)
	if verbIdx < 0 {
		return ShellGuardDecision{Allowed: true}
	}
	verb := verbBase(tokens[verbIdx])
	args := tokens[verbIdx+1:]

	if depth < 4 {
		switch verb {
		case "sh", "bash", "zsh", "dash", "powershell", "pwsh", "cmd":
			for i := 0; i < len(args); i++ {
				flag := strings.ToLower(args[i])
				if flag == "-c" || flag == "-lc" || flag == "-cl" || flag == "/c" || flag == "-command" || flag == "-encodedcommand" {
					if i+1 < len(args) {
						d := inspectShellCommandDepth(args[i+1], depth+1)
						if !d.Allowed {
							return d
						}
					}
				}
			}
		}
	}

	if verb == "rm" {
		recursive := false
		pastDash := false
		var targets []string
		for _, arg := range args {
			if !pastDash && arg == "--" {
				pastDash = true
				continue
			}
			if !pastDash && strings.HasPrefix(arg, "-") {
				if arg == "--recursive" || (!strings.HasPrefix(arg, "--") && strings.ContainsAny(arg, "rR")) {
					recursive = true
				}
				continue
			}
			targets = append(targets, arg)
		}
		if recursive {
			for _, t := range targets {
				if isCatastrophicRootTarget(t) {
					return ShellGuardDecision{
						Allowed: false,
						RuleID:  "destructive-root-delete",
						Reason:  "Refusing recursive `rm` targeting filesystem or home root.",
					}
				}
			}
		}
	}

	if verb == "del" || verb == "erase" || verb == "rd" || verb == "rmdir" {
		hasRecursive := false
		targetsRoot := false
		for _, a := range args {
			if strings.EqualFold(a, "/s") {
				hasRecursive = true
			} else if !strings.HasPrefix(a, "/") && isCatastrophicRootTarget(a) {
				targetsRoot = true
			}
		}
		if hasRecursive && targetsRoot {
			return ShellGuardDecision{
				Allowed: false,
				RuleID:  "destructive-root-delete",
				Reason:  fmt.Sprintf("Refusing recursive `%s` targeting drive or filesystem root.", verb),
			}
		}
	}

	if verb == "remove-item" || verb == "ri" {
		hasRecurse, hasForce, targetsRoot := false, false, false
		for _, a := range args {
			l := strings.ToLower(a)
			if l == "-recurse" || l == "-r" {
				hasRecurse = true
			} else if l == "-force" || l == "-fo" {
				hasForce = true
			} else if !strings.HasPrefix(a, "-") && isCatastrophicRootTarget(a) {
				targetsRoot = true
			}
		}
		if hasRecurse && hasForce && targetsRoot {
			return ShellGuardDecision{
				Allowed: false,
				RuleID:  "destructive-root-delete",
				Reason:  "Refusing `Remove-Item -Recurse -Force` targeting drive or filesystem root.",
			}
		}
	}

	if verb == "mkfs" || strings.HasPrefix(verb, "mkfs.") {
		return ShellGuardDecision{
			Allowed: false,
			RuleID:  "disk-format-wipe",
			Reason:  fmt.Sprintf("Refusing filesystem formatting command `%s`.", verb),
		}
	}

	if verb == "dd" {
		for _, a := range args {
			lower := strings.ToLower(a)
			if target, ok := strings.CutPrefix(lower, "of="); ok && isRawBlockDevice(target) {
				return ShellGuardDecision{
					Allowed: false,
					RuleID:  "disk-format-wipe",
					Reason:  fmt.Sprintf("Refusing raw block-device write via `dd` (`%s`).", a),
				}
			}
		}
	}

	if verb == "format" {
		for _, a := range args {
			t := stripOuterQuotes(a)
			if len(t) == 2 && ((t[0] >= 'a' && t[0] <= 'z') || (t[0] >= 'A' && t[0] <= 'Z')) && t[1] == ':' {
				return ShellGuardDecision{
					Allowed: false,
					RuleID:  "disk-format-wipe",
					Reason:  "Refusing Windows drive formatting command `format <drive>:`.",
				}
			}
		}
	}

	return ShellGuardDecision{Allowed: true}
}

func inspectPipeline(statement string, depth int) ShellGuardDecision {
	stages := splitPipeline(statement)
	if len(stages) >= 2 {
		verbs := make([]string, len(stages))
		for i, s := range stages {
			toks := shellTokens(s)
			if vi := commandVerbIndex(toks); vi >= 0 {
				verbs[i] = verbBase(toks[vi])
			}
		}
		for i := 0; i < len(verbs)-1; i++ {
			left := verbs[i]
			if left == "" {
				continue
			}
			isUnixDL := left == "curl" || left == "wget"
			isPSDL := left == "iwr" || left == "irm" || left == "invoke-webrequest" || left == "invoke-restmethod"
			for _, right := range verbs[i+1:] {
				if isUnixDL && (right == "sh" || right == "bash" || right == "zsh" || right == "dash" || right == "ash" || right == "ksh") {
					return ShellGuardDecision{
						Allowed: false,
						RuleID:  "pipe-to-shell",
						Reason:  fmt.Sprintf("Refusing remote script execution (`%s ... | %s`).", left, right),
					}
				}
				if isPSDL && (right == "iex" || right == "invoke-expression") {
					return ShellGuardDecision{
						Allowed: false,
						RuleID:  "pipe-to-shell",
						Reason:  fmt.Sprintf("Refusing remote PowerShell execution (`%s ... | %s`).", left, right),
					}
				}
			}
		}
	}
	for _, stage := range stages {
		if d := inspectSingleStage(stage, depth); !d.Allowed {
			return d
		}
	}
	return ShellGuardDecision{Allowed: true}
}

func inspectShellCommandDepth(command string, depth int) ShellGuardDecision {
	var compact strings.Builder
	for _, r := range command {
		if !unicode.IsSpace(r) {
			compact.WriteRune(r)
		}
	}
	c := compact.String()
	if strings.Contains(c, ":(){:|:&};:") || strings.Contains(c, ":(){:|:&};") {
		return ShellGuardDecision{
			Allowed: false,
			RuleID:  "fork-bomb",
			Reason:  "Refusing fork-bomb payload.",
		}
	}
	for _, stmt := range splitStatements(command) {
		if d := inspectPipeline(stmt, depth); !d.Allowed {
			return d
		}
	}
	return ShellGuardDecision{Allowed: true}
}

// InspectShellCommand inspects a shell command for catastrophic destructive patterns.
func InspectShellCommand(command string) ShellGuardDecision {
	return inspectShellCommandDepth(command, 0)
}

// DefaultDestructiveCommandGuard returns the default pre-spawn destructive command guard.
func DefaultDestructiveCommandGuard() ShellCommandGuard {
	return InspectShellCommand
}

// ResolveEffectiveTimeout resolves shell timeout seconds with safe clamping.
func ResolveEffectiveTimeout(explicit, defaultVal float64) float64 {
	fallback := DefaultShellTimeoutSecs
	if defaultVal > 0 && !math.IsNaN(defaultVal) && !math.IsInf(defaultVal, 0) {
		fallback = min(defaultVal, maxShellTimeoutSecs)
	}
	if explicit > 0 && !math.IsNaN(explicit) && !math.IsInf(explicit, 0) {
		return min(explicit, maxShellTimeoutSecs)
	}
	return fallback
}

// --- Output accumulator & temp-file spill ---

type outputAccumulator struct {
	maxLines                 int
	maxBytes                 int
	maxRollingBytes          int
	tempFilePrefix           string
	utf8Pending              []byte
	rawChunks                [][]byte
	tailText                 string
	tailStartsAtLineBoundary bool
	totalRawBytes            int
	totalDecodedBytes        int
	completedLines           int
	totalLines               int
	currentLineBytes         int
	hasOpenLine              bool
	tempFile                 *os.File
	tempFilePath             string
	tempFileError            string
}

func newOutputAccumulator(prefix string) *outputAccumulator {
	return &outputAccumulator{
		maxLines:                 DefaultMaxLines,
		maxBytes:                 DefaultMaxBytes,
		maxRollingBytes:          DefaultMaxBytes * 2,
		tempFilePrefix:           prefix,
		tailStartsAtLineBoundary: true,
	}
}

func randomHex8() string {
	var b [8]byte
	_, _ = rand.Read(b[:])
	return hex.EncodeToString(b[:])
}

func (a *outputAccumulator) append(data []byte) {
	if len(data) == 0 {
		return
	}
	a.totalRawBytes += len(data)
	decoded := a.decodeStreamingUTF8(data, false)
	a.appendDecodedText(decoded)

	if a.tempFile != nil || a.shouldUseTempFile() {
		a.writeToTempFile(data)
	} else {
		cp := make([]byte, len(data))
		copy(cp, data)
		a.rawChunks = append(a.rawChunks, cp)
	}
}

func (a *outputAccumulator) finish() {
	decoded := a.decodeStreamingUTF8(nil, true)
	a.appendDecodedText(decoded)
	if a.shouldUseTempFile() {
		a.ensureTempFile()
	}
	if a.tempFile != nil {
		_ = a.tempFile.Sync()
		_ = a.tempFile.Close()
		a.tempFile = nil
	}
}

func (a *outputAccumulator) decodeStreamingUTF8(data []byte, flush bool) string {
	a.utf8Pending = append(a.utf8Pending, data...)
	var out strings.Builder
	for len(a.utf8Pending) > 0 {
		if utf8.Valid(a.utf8Pending) {
			out.Write(a.utf8Pending)
			a.utf8Pending = a.utf8Pending[:0]
			break
		}
		r, size := utf8.DecodeRune(a.utf8Pending)
		if r != utf8.RuneError || size > 1 {
			out.WriteRune(r)
			a.utf8Pending = a.utf8Pending[size:]
			continue
		}
		// Could be an incomplete trailing multibyte sequence if !flush and len < 4
		if !flush && len(a.utf8Pending) < utf8.UTFMax && !utf8.FullRune(a.utf8Pending) {
			break
		}
		out.WriteRune(utf8.RuneError)
		a.utf8Pending = a.utf8Pending[1:]
	}
	return out.String()
}

func (a *outputAccumulator) appendDecodedText(text string) {
	if text == "" {
		return
	}
	a.totalDecodedBytes += len(text)
	a.tailText += text
	if len(a.tailText) > a.maxRollingBytes*2 {
		a.trimTail()
	}

	newlines := strings.Count(text, "\n")
	if newlines == 0 {
		a.currentLineBytes += len(text)
		a.hasOpenLine = true
	} else {
		a.completedLines += newlines
		lastNL := strings.LastIndexByte(text, '\n')
		tail := text[lastNL+1:]
		a.currentLineBytes = len(tail)
		a.hasOpenLine = len(tail) > 0
	}
	a.totalLines = a.completedLines
	if a.hasOpenLine {
		a.totalLines++
	}
}

func (a *outputAccumulator) trimTail() {
	if len(a.tailText) <= a.maxRollingBytes {
		return
	}
	start := len(a.tailText) - a.maxRollingBytes
	for start < len(a.tailText) && !utf8.RuneStart(a.tailText[start]) {
		start++
	}
	if start > 0 {
		a.tailStartsAtLineBoundary = a.tailText[start-1] == '\n'
	}
	a.tailText = a.tailText[start:]
}

func (a *outputAccumulator) retainedText() string {
	clipped := a.tailText
	if !a.tailStartsAtLineBoundary {
		if pos := strings.IndexByte(a.tailText, '\n'); pos >= 0 {
			clipped = a.tailText[pos+1:]
		}
	}
	if strings.TrimSpace(clipped) == "" {
		return a.tailText
	}
	return clipped
}

func (a *outputAccumulator) shouldUseTempFile() bool {
	return a.totalRawBytes > a.maxBytes ||
		a.totalDecodedBytes > a.maxBytes ||
		a.totalLines > a.maxLines
}

func (a *outputAccumulator) ensureTempFile() {
	if a.tempFile != nil || a.tempFilePath != "" || a.tempFileError != "" {
		return
	}
	filename := fmt.Sprintf("%s-%s.log", a.tempFilePrefix, randomHex8())
	p := filepath.Join(os.TempDir(), filename)
	f, err := os.OpenFile(p, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, 0o600)
	if err != nil {
		a.tempFileError = err.Error()
		return
	}
	for _, chunk := range a.rawChunks {
		if _, err := f.Write(chunk); err != nil {
			a.tempFileError = err.Error()
			_ = f.Close()
			return
		}
	}
	a.rawChunks = nil
	a.tempFilePath = p
	a.tempFile = f
}

func (a *outputAccumulator) writeToTempFile(data []byte) {
	a.ensureTempFile()
	if a.tempFile != nil {
		if _, err := a.tempFile.Write(data); err != nil {
			a.tempFileError = err.Error()
			_ = a.tempFile.Close()
			a.tempFile = nil
		}
	}
}

func (a *outputAccumulator) snapshot(persistIfTruncated bool) (TruncationResult, string, string) {
	tail := TruncateTail(a.retainedText(), a.maxLines, a.maxBytes)
	truncated := a.totalLines > a.maxLines || a.totalDecodedBytes > a.maxBytes
	var truncatedBy TruncatedBy
	if truncated {
		if tail.TruncatedBy != "" {
			truncatedBy = tail.TruncatedBy
		} else if a.totalDecodedBytes > a.maxBytes {
			truncatedBy = TruncatedByBytes
		} else {
			truncatedBy = TruncatedByLines
		}
	}
	tail.Truncated = truncated
	tail.TruncatedBy = truncatedBy
	tail.TotalLines = a.totalLines
	tail.TotalBytes = a.totalDecodedBytes
	tail.MaxLines = a.maxLines
	tail.MaxBytes = a.maxBytes

	if persistIfTruncated && tail.Truncated {
		a.ensureTempFile()
	}
	return tail, a.tempFilePath, a.tempFileError
}

func (a *outputAccumulator) readFullOutput(maxBytes int) (string, bool) {
	if a.tempFilePath != "" && a.tempFileError == "" {
		f, err := os.Open(a.tempFilePath)
		if err == nil {
			defer f.Close()
			if st, err := f.Stat(); err == nil {
				size := int(st.Size())
				if size <= maxBytes {
					buf, err := io.ReadAll(f)
					if err == nil {
						return string(buf), false
					}
				} else {
					headBytes := maxBytes / 2
					tailBytes := maxBytes - headBytes
					head := make([]byte, headBytes)
					tail := make([]byte, tailBytes)
					if _, err := io.ReadFull(f, head); err == nil {
						if _, err := f.Seek(int64(-tailBytes), io.SeekEnd); err == nil {
							if _, err := io.ReadFull(f, tail); err == nil {
								tailStart := 0
								for tailStart < len(tail) && !utf8.RuneStart(tail[tailStart]) {
									tailStart++
								}
								omitted := max(size-(headBytes+tailBytes), 0)
								return fmt.Sprintf("%s\n\n[... %d bytes omitted ...]\n\n%s",
									string(head), omitted, string(tail[tailStart:])), true
							}
						}
					}
				}
			}
		}
	}
	var all []byte
	for _, c := range a.rawChunks {
		all = append(all, c...)
	}
	return string(all), false
}

// --- Shell tool details & structured output ---

// ShellToolDetails holds truncation & temp-file spill info compatible with web/tools.mjs terminalBody.
type ShellToolDetails struct {
	Truncation      *TruncationResult `json:"truncation,omitempty"`
	FullOutputPath  string            `json:"fullOutputPath,omitempty"`
	FullOutputError string            `json:"fullOutputError,omitempty"`
}

// ShellToolOutput is the structuredContent payload returned by ShellTool.
type ShellToolOutput struct {
	Output          string  `json:"output"`
	Truncated       bool    `json:"truncated"`
	FullOutputPath  string  `json:"full_output_path,omitempty"`
	FullOutputError string  `json:"full_output_error,omitempty"`
	ExitCode        int     `json:"exit_code"`
	WallTimeSeconds float64 `json:"wall_time_seconds"`
}

// ShellToolOptions configures ShellTool behavior.
type ShellToolOptions struct {
	CommandPrefix       string
	ShellPath           string
	Env                 map[string]string
	DefaultTimeoutSecs  float64
	CommandGuard        ShellCommandGuard
	DisableDefaultGuard bool
}

// ShellTool executes commands in the host's preferred shell with streaming updates,
// timeout + context cancellation process-tree killing, and tail truncation + spill.
type ShellTool struct {
	cwd         string
	kind        ShellKind
	options     ShellToolOptions
	description string
}

// NewShellTool creates a ShellTool for cwd and kind with optional ShellToolOptions.
func NewShellTool(cwd string, kind ShellKind, opts ShellToolOptions) *ShellTool {
	desc := fmt.Sprintf(
		"Execute a %s command in the current working directory. Returns stdout and stderr. Output is truncated to last %d lines or %dKB (whichever is hit first). If truncated, full output is saved to a temp file. Optionally provide a timeout in seconds.",
		kind.DisplayName(), DefaultMaxLines, DefaultMaxBytes/1024,
	)
	return &ShellTool{
		cwd:         cwd,
		kind:        kind,
		options:     opts,
		description: desc,
	}
}

// CreateShellTool creates the default platform shell tool for cwd.
func CreateShellTool(cwd string) agent.Tool {
	resolved := ResolvePlatformShell()
	return NewShellTool(cwd, resolved.Kind, ShellToolOptions{
		ShellPath: resolved.Program,
	})
}

// CreateBashTool creates a bash/Git-Bash shell tool for cwd.
func CreateBashTool(cwd string) agent.Tool {
	if runtime.GOOS == "windows" {
		resolved := ResolvePlatformShell()
		if resolved.Kind == ShellKindGitBash {
			return NewShellTool(cwd, ShellKindGitBash, ShellToolOptions{
				ShellPath: resolved.Program,
			})
		}
	}
	return NewShellTool(cwd, ShellKindBash, ShellToolOptions{})
}

// CreatePowerShellTool creates a PowerShell shell tool for cwd.
func CreatePowerShellTool(cwd string) agent.Tool {
	return NewShellTool(cwd, ShellKindPowerShell, ShellToolOptions{})
}

func (t *ShellTool) Kind() ShellKind                      { return t.kind }
func (t *ShellTool) Name() string                         { return t.kind.ToolName() }
func (t *ShellTool) Label() string                        { return t.kind.ToolName() }
func (t *ShellTool) Description() string                  { return t.description }
func (t *ShellTool) ExecutionMode() agent.ToolExecutionMode { return agent.ToolExecSequential }
func (t *ShellTool) Parameters() map[string]any {
	return map[string]any{
		"type": "object",
		"properties": map[string]any{
			"command": map[string]any{
				"type":        "string",
				"description": "Shell command to execute",
			},
			"timeout": map[string]any{
				"type":        "number",
				"description": "Timeout in seconds (optional, default: 120 seconds)",
			},
		},
		"required": []string{"command"},
	}
}

func formatShellOutput(trunc TruncationResult, fullPath, fullErr string, lastLineBytes int, emptyText string) (string, *ShellToolDetails) {
	text := trunc.Content
	if text == "" {
		text = emptyText
	}
	if !trunc.Truncated {
		return text, nil
	}

	var fullNotice string
	if fullErr != "" {
		fullNotice = fmt.Sprintf("Could not save the full output: %s", fullErr)
	} else if fullPath != "" {
		fullNotice = fmt.Sprintf("Full output: %s", fullPath)
	} else {
		fullNotice = "Full output unavailable"
	}

	startLine := max(trunc.TotalLines-trunc.OutputLines, 0) + 1
	endLine := trunc.TotalLines

	if trunc.LastLinePartial {
		text += fmt.Sprintf("\n\n[Showing last %s of line %d (line is %s). %s]",
			FormatSize(trunc.OutputBytes), startLine, FormatSize(lastLineBytes), fullNotice)
	} else if trunc.TruncatedBy == TruncatedByLines {
		text += fmt.Sprintf("\n\n[Showing lines %d-%d of %d. %s]",
			startLine, endLine, trunc.TotalLines, fullNotice)
	} else {
		text += fmt.Sprintf("\n\n[Showing lines %d-%d of %d (%s limit). %s]",
			startLine, endLine, trunc.TotalLines, FormatSize(DefaultMaxBytes), fullNotice)
	}

	tCopy := trunc
	return text, &ShellToolDetails{
		Truncation:      &tCopy,
		FullOutputPath:  fullPath,
		FullOutputError: fullErr,
	}
}

func appendShellStatus(text, status string) string {
	if text == "" {
		return status
	}
	return text + "\n\n" + status
}

func (t *ShellTool) buildCmd(command string) *exec.Cmd {
	var cmd *exec.Cmd
	switch t.kind {
	case ShellKindPowerShell:
		exe := t.options.ShellPath
		if exe == "" {
			exe = "powershell.exe"
		}
		isWinPS := strings.EqualFold(pathBaseName(exe), "powershell.exe")
		suffix := ""
		if isWinPS && !strings.HasSuffix(command, "`") {
			suffix = windowsPowerShellExitSuffix
		}
		fullScript := utf8OutputPrefix + command + suffix
		cmd = exec.Command(exe, "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", fullScript)
		cmd.Env = os.Environ()
		if os.Getenv("POWERSHELL_TELEMETRY_OPTOUT") == "" {
			cmd.Env = append(cmd.Env, "POWERSHELL_TELEMETRY_OPTOUT=1")
		}
	case ShellKindGitBash:
		exe := t.options.ShellPath
		if exe == "" {
			resolved := ResolvePlatformShell()
			if resolved.Kind == ShellKindGitBash {
				exe = resolved.Program
			} else {
				exe = "bash.exe"
			}
		}
		cmd = exec.Command(exe, "-c", command)
		cmd.Env = os.Environ()
		if os.Getenv("LANG") == "" {
			cmd.Env = append(cmd.Env, "LANG=C.UTF-8")
		}
		if os.Getenv("LC_ALL") == "" {
			cmd.Env = append(cmd.Env, "LC_ALL=C.UTF-8")
		}
	case ShellKindBash:
		exe := t.options.ShellPath
		if exe == "" {
			exe = "bash"
		}
		cmd = exec.Command(exe, "-lc", command)
		cmd.Env = os.Environ()
	case ShellKindZsh:
		exe := t.options.ShellPath
		if exe == "" {
			exe = "zsh"
		}
		cmd = exec.Command(exe, "-lc", command)
		cmd.Env = os.Environ()
	default: // ShellKindSh
		exe := t.options.ShellPath
		if exe == "" {
			exe = "sh"
		}
		cmd = exec.Command(exe, "-c", command)
		cmd.Env = os.Environ()
	}

	cmd.Dir = t.cwd
	for k, v := range t.options.Env {
		cmd.Env = append(cmd.Env, k+"="+v)
	}
	configureShellCommand(cmd)
	return cmd
}

func (t *ShellTool) Execute(ctx context.Context, _ string, args map[string]any, onUpdate agent.ToolUpdateCallback) (agent.ToolResult, error) {
	rawCommand, ok := stringArg(args, "command")
	if !ok {
		return agent.ToolResult{}, errors.New("Missing required string parameter `command`")
	}

	explicitTimeout, _ := floatArg(args, "timeout")
	timeoutSecs := ResolveEffectiveTimeout(explicitTimeout, t.options.DefaultTimeoutSecs)

	command := rawCommand
	if t.options.CommandPrefix != "" {
		command = t.options.CommandPrefix + "\n" + rawCommand
	}

	var guardDecision ShellGuardDecision
	if t.options.CommandGuard != nil {
		guardDecision = t.options.CommandGuard(command)
	} else if !t.options.DisableDefaultGuard {
		guardDecision = InspectShellCommand(command)
	} else {
		guardDecision = ShellGuardDecision{Allowed: true}
	}
	if !guardDecision.Allowed {
		return agent.ToolResult{}, fmt.Errorf("[shell_guard:%s] Blocked destructive command: %s", guardDecision.RuleID, guardDecision.Reason)
	}

	if ctx.Err() != nil {
		return agent.ToolResult{}, errors.New("Command aborted")
	}
	if _, err := os.Stat(t.cwd); err != nil {
		return agent.ToolResult{}, fmt.Errorf("Working directory does not exist: %s\nCannot execute %s commands.", t.cwd, t.kind.DisplayName())
	}

	cmd := t.buildCmd(command)
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		return agent.ToolResult{}, fmt.Errorf("Failed to attach stdout: %w", err)
	}
	stderr, err := cmd.StderrPipe()
	if err != nil {
		return agent.ToolResult{}, fmt.Errorf("Failed to attach stderr: %w", err)
	}

	startedAt := time.Now()
	if err := cmd.Start(); err != nil {
		return agent.ToolResult{}, fmt.Errorf("Failed to spawn shell: %w", err)
	}
	pid := cmd.Process.Pid

	var accMu sync.Mutex
	acc := newOutputAccumulator(t.kind.TempFilePrefix())
	var lastUpdate time.Time

	onChunk := func(chunk []byte) {
		var partial *agent.ToolResult
		accMu.Lock()
		acc.append(chunk)
		if onUpdate != nil && (lastUpdate.IsZero() || time.Since(lastUpdate) >= shellUpdateThrottle) {
			lastUpdate = time.Now()
			trunc, fPath, fErr := acc.snapshot(true)
			var truncPtr *TruncationResult
			if trunc.Truncated {
				tc := trunc
				truncPtr = &tc
			}
			res := agent.ToolResult{
				Content: []ai.ContentBlock{ai.TextBlock(trunc.Content)},
				Details: ShellToolDetails{
					Truncation:      truncPtr,
					FullOutputPath:  fPath,
					FullOutputError: fErr,
				},
			}
			partial = &res
		}
		accMu.Unlock()
		if partial != nil {
			onUpdate(*partial)
		}
	}

	readPipe := func(r io.Reader) {
		buf := make([]byte, 8192)
		for {
			n, err := r.Read(buf)
			if n > 0 {
				onChunk(buf[:n])
			}
			if err != nil {
				return
			}
		}
	}

	var ioWG sync.WaitGroup
	ioWG.Add(2)
	go func() {
		defer ioWG.Done()
		readPipe(stdout)
	}()
	go func() {
		defer ioWG.Done()
		readPipe(stderr)
	}()

	waitCh := make(chan error, 1)
	go func() {
		ioWG.Wait()
		waitCh <- cmd.Wait()
	}()

	timer := time.NewTimer(time.Duration(timeoutSecs * float64(time.Second)))
	defer timer.Stop()

	var waitErr error
	aborted := false
	timedOut := false

	select {
	case waitErr = <-waitCh:
		if ctx.Err() != nil {
			aborted = true
		}
	case <-ctx.Done():
		aborted = true
		killProcessTree(pid)
		_ = cmd.Process.Kill()
		select {
		case <-waitCh:
		case <-time.After(2 * time.Second):
		}
	case <-timer.C:
		timedOut = true
		killProcessTree(pid)
		_ = cmd.Process.Kill()
		select {
		case <-waitCh:
		case <-time.After(2 * time.Second):
		}
	}

	accMu.Lock()
	acc.finish()
	trunc, fullPath, fullErr := acc.snapshot(true)
	lastLineBytes := acc.currentLineBytes
	fullOutput, fullTruncated := acc.readFullOutput(structuredOutputMaxBytes)
	accMu.Unlock()

	if onUpdate != nil {
		var truncPtr *TruncationResult
		if trunc.Truncated {
			tc := trunc
			truncPtr = &tc
		}
		onUpdate(agent.ToolResult{
			Content: []ai.ContentBlock{ai.TextBlock(trunc.Content)},
			Details: ShellToolDetails{
				Truncation:      truncPtr,
				FullOutputPath:  fullPath,
				FullOutputError: fullErr,
			},
		})
	}

	if aborted {
		text, _ := formatShellOutput(trunc, fullPath, fullErr, lastLineBytes, "")
		return agent.ToolResult{}, errors.New(appendShellStatus(text, "Command aborted"))
	}
	if timedOut {
		text, _ := formatShellOutput(trunc, fullPath, fullErr, lastLineBytes, "")
		return agent.ToolResult{}, errors.New(appendShellStatus(text, fmt.Sprintf("Command timed out after %g seconds", timeoutSecs)))
	}

	exitCode := 0
	if waitErr != nil {
		var exitErr *exec.ExitError
		if errors.As(waitErr, &exitErr) {
			exitCode = exitErr.ExitCode()
		} else {
			return agent.ToolResult{}, fmt.Errorf("Failed waiting for shell: %w", waitErr)
		}
	}

	outputText, detailsPtr := formatShellOutput(trunc, fullPath, fullErr, lastLineBytes, "(no output)")
	wallSecs := math.Round(time.Since(startedAt).Seconds()*10) / 10
	structured := ShellToolOutput{
		Output:          fullOutput,
		Truncated:       fullTruncated,
		ExitCode:        exitCode,
		WallTimeSeconds: wallSecs,
	}
	if fullTruncated {
		structured.FullOutputPath = fullPath
		structured.FullOutputError = fullErr
	}

	var detailsAny any = map[string]any{}
	if detailsPtr != nil {
		detailsAny = *detailsPtr
	}

	if exitCode != 0 {
		return agent.ToolResult{
			Content:           []ai.ContentBlock{ai.TextBlock(appendShellStatus(outputText, fmt.Sprintf("Command exited with code %d", exitCode)))},
			Details:           detailsAny,
			StructuredContent: structured,
			IsError:           true,
		}, nil
	}

	return agent.ToolResult{
		Content:           []ai.ContentBlock{ai.TextBlock(outputText)},
		Details:           detailsAny,
		StructuredContent: structured,
	}, nil
}
