package session

import (
	"encoding/json"
	"fmt"
	"os"
	"path"
	"path/filepath"
	"runtime"
	"sort"
	"strconv"
	"strings"
)

const (
	MaxNameLength        = 64
	MaxDescriptionLength = 1024
)

var (
	ignoreFileNames = []string{".gitignore", ".ignore", ".fdignore"}
	skippedDirs     = map[string]struct{}{
		".git":         {},
		"node_modules": {},
		"target":       {},
	}
)

// Skill is a discovered SKILL.md (or root .md) skill definition.
type Skill struct {
	Name                   string `json:"name"`
	Description            string `json:"description"`
	FilePath               string `json:"filePath"`
	BaseDir                string `json:"baseDir"`
	Source                 string `json:"source"`
	DisableModelInvocation bool   `json:"disableModelInvocation"`
}

// DiagnosticKind classifies skill discovery diagnostics.
type DiagnosticKind string

const (
	DiagnosticWarning   DiagnosticKind = "warning"
	DiagnosticError     DiagnosticKind = "error"
	DiagnosticCollision DiagnosticKind = "collision"
)

// SkillDiagnostic records a warning, error, or name collision encountered during skill loading.
type SkillDiagnostic struct {
	Kind    DiagnosticKind `json:"kind"`
	Message string         `json:"message"`
	Path    string         `json:"path"`
}

// LoadSkillsResult holds discovered skills and any diagnostics emitted.
type LoadSkillsResult struct {
	Skills      []Skill           `json:"skills"`
	Diagnostics []SkillDiagnostic `json:"diagnostics"`
}

// LoadSkillsOptions configures LoadSkills discovery locations.
type LoadSkillsOptions struct {
	Cwd             string
	AgentDir        string
	SkillPaths      []string
	IncludeDefaults bool
}

func stripBOM(content string) string {
	return strings.TrimPrefix(content, "\ufeff")
}

func parseYAMLScalar(raw string) (any, error) {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" || trimmed == "~" || trimmed == "null" {
		return nil, nil
	}
	if trimmed == "true" {
		return true, nil
	}
	if trimmed == "false" {
		return false, nil
	}
	if strings.HasPrefix(trimmed, "\"") {
		if !strings.HasSuffix(trimmed, "\"") || len(trimmed) < 2 {
			return nil, fmt.Errorf("unterminated double-quoted string")
		}
		var s string
		if err := json.Unmarshal([]byte(trimmed), &s); err != nil {
			return nil, fmt.Errorf("invalid double-quoted string: %w", err)
		}
		return s, nil
	}
	if strings.HasPrefix(trimmed, "'") {
		if !strings.HasSuffix(trimmed, "'") || len(trimmed) < 2 {
			return nil, fmt.Errorf("unterminated single-quoted string")
		}
		inner := trimmed[1 : len(trimmed)-1]
		return strings.ReplaceAll(inner, "''", "'"), nil
	}
	if n, err := strconv.ParseInt(trimmed, 10, 64); err == nil {
		return n, nil
	}
	return trimmed, nil
}

// ParseFrontmatter parses YAML frontmatter (`--- ... ---`) and markdown body from a skill file.
func ParseFrontmatter(content string) (map[string]any, string, error) {
	normalized := strings.ReplaceAll(strings.ReplaceAll(stripBOM(content), "\r\n", "\n"), "\r", "\n")

	if !strings.HasPrefix(normalized, "---") {
		return map[string]any{}, strings.TrimSpace(normalized), nil
	}
	rest := normalized[3:]
	firstNL := strings.IndexByte(rest, '\n')
	if firstNL < 0 {
		return map[string]any{}, strings.TrimSpace(normalized), nil
	}
	if strings.TrimSpace(rest[:firstNL]) != "" {
		return map[string]any{}, strings.TrimSpace(normalized), nil
	}

	afterOpen := rest[firstNL+1:]
	var yamlLines []string
	closingByteOffset := -1
	offset := 0

	for offset < len(afterOpen) {
		nl := strings.IndexByte(afterOpen[offset:], '\n')
		var line string
		var step int
		if nl < 0 {
			line = afterOpen[offset:]
			step = len(line)
		} else {
			line = afterOpen[offset : offset+nl]
			step = nl + 1
		}
		if strings.TrimSpace(line) == "---" {
			closingByteOffset = offset + step
			break
		}
		yamlLines = append(yamlLines, line)
		offset += step
	}

	if closingByteOffset < 0 {
		return map[string]any{}, strings.TrimSpace(normalized), nil
	}

	body := strings.TrimSpace(afterOpen[closingByteOffset:])
	out := make(map[string]any)
	i := 0
	for i < len(yamlLines) {
		line := yamlLines[i]
		trimmed := strings.TrimSpace(line)
		if trimmed == "" || strings.HasPrefix(trimmed, "#") {
			i++
			continue
		}

		indent := len(line) - len(strings.TrimLeft(line, " "))
		if indent > 0 {
			return nil, "", fmt.Errorf("unexpected indentation at line %d", i+2)
		}

		colonPos := strings.IndexByte(line, ':')
		if colonPos < 0 {
			return nil, "", fmt.Errorf("invalid YAML mapping entry at line %d", i+2)
		}
		key := strings.TrimSpace(line[:colonPos])
		if key == "" {
			return nil, "", fmt.Errorf("empty YAML key at line %d", i+2)
		}
		valPart := strings.TrimSpace(line[colonPos+1:])

		// Block scalars (|, |-, |+, >, >-, >+)
		if valPart == "|" || valPart == "|-" || valPart == "|+" || valPart == ">" || valPart == ">-" || valPart == ">+" {
			folded := strings.HasPrefix(valPart, ">")
			chompStrip := strings.HasSuffix(valPart, "-")
			var blockLines []string
			blockIndent := -1
			i++
			for i < len(yamlLines) {
				bl := yamlLines[i]
				if strings.TrimSpace(bl) == "" {
					blockLines = append(blockLines, "")
					i++
					continue
				}
				ind := len(bl) - len(strings.TrimLeft(bl, " "))
				if ind == 0 {
					break
				}
				if blockIndent < 0 {
					blockIndent = ind
				}
				cut := blockIndent
				if ind < cut {
					cut = ind
				}
				blockLines = append(blockLines, bl[cut:])
				i++
			}
			for len(blockLines) > 0 && blockLines[len(blockLines)-1] == "" {
				blockLines = blockLines[:len(blockLines)-1]
			}
			var text string
			if folded {
				text = strings.Join(blockLines, " ")
			} else {
				text = strings.Join(blockLines, "\n")
			}
			if !chompStrip && text != "" && !folded {
				text += "\n"
			}
			out[key] = text
			continue
		}

		// Empty value followed by nested YAML block
		if valPart == "" {
			var nested []string
			i++
			for i < len(yamlLines) {
				nl := yamlLines[i]
				if strings.TrimSpace(nl) == "" {
					i++
					continue
				}
				ind := len(nl) - len(strings.TrimLeft(nl, " "))
				if ind == 0 {
					break
				}
				nested = append(nested, strings.TrimSpace(nl))
				i++
			}
			if len(nested) == 0 {
				out[key] = nil
			} else {
				arr := make([]any, len(nested))
				for idx, s := range nested {
					arr[idx] = s
				}
				out[key] = arr
			}
			continue
		}

		val, err := parseYAMLScalar(valPart)
		if err != nil {
			return nil, "", fmt.Errorf("%s at line %d", err.Error(), i+2)
		}
		out[key] = val
		i++
	}

	return out, body, nil
}

func validateSkillName(name, parentDirName string, isDeclaredSkill bool) []string {
	var warnings []string
	if len(name) > MaxNameLength {
		warnings = append(warnings, fmt.Sprintf("name exceeds %d characters (%d)", MaxNameLength, len(name)))
	}
	validChars := true
	for _, r := range name {
		if !((r >= 'a' && r <= 'z') || (r >= '0' && r <= '9') || r == '-') {
			validChars = false
			break
		}
	}
	if !validChars {
		warnings = append(warnings, "name contains invalid characters (must be lowercase a-z, 0-9, hyphens only)")
	}
	if strings.HasPrefix(name, "-") || strings.HasSuffix(name, "-") {
		warnings = append(warnings, "name must not start or end with a hyphen")
	}
	if strings.Contains(name, "--") {
		warnings = append(warnings, "name must not contain consecutive hyphens")
	}
	if isDeclaredSkill && parentDirName != "" && name != parentDirName {
		warnings = append(warnings, fmt.Sprintf("name %q does not match parent directory %q", name, parentDirName))
	}
	return warnings
}

func loadSkillFromFile(filePath, source string) (*Skill, []SkillDiagnostic) {
	var diagnostics []SkillDiagnostic
	isDeclaredSkill := filepath.Base(filePath) == "SKILL.md"

	rawBytes, err := os.ReadFile(filePath)
	if err != nil {
		diagnostics = append(diagnostics, SkillDiagnostic{
			Kind:    DiagnosticWarning,
			Message: fmt.Sprintf("failed to read skill file: %v", err),
			Path:    filePath,
		})
		return nil, diagnostics
	}

	fm, _, err := ParseFrontmatter(string(rawBytes))
	if err != nil {
		if isDeclaredSkill {
			diagnostics = append(diagnostics, SkillDiagnostic{
				Kind:    DiagnosticError,
				Message: err.Error(),
				Path:    filePath,
			})
		}
		return nil, diagnostics
	}

	descRaw, _ := fm["description"].(string)
	description := strings.TrimSpace(descRaw)
	if description == "" {
		if isDeclaredSkill {
			diagnostics = append(diagnostics, SkillDiagnostic{
				Kind:    DiagnosticError,
				Message: "description is required",
				Path:    filePath,
			})
		}
		return nil, diagnostics
	}

	if len(description) > MaxDescriptionLength {
		diagnostics = append(diagnostics, SkillDiagnostic{
			Kind:    DiagnosticWarning,
			Message: fmt.Sprintf("description exceeds %d characters (%d)", MaxDescriptionLength, len(description)),
			Path:    filePath,
		})
	}

	baseDir := filepath.Dir(filePath)
	parentDirName := filepath.Base(baseDir)
	fallbackName := parentDirName
	if !isDeclaredSkill {
		base := filepath.Base(filePath)
		fallbackName = strings.TrimSuffix(base, filepath.Ext(base))
	}

	nameRaw, _ := fm["name"].(string)
	name := strings.TrimSpace(nameRaw)
	if name == "" {
		name = fallbackName
	}

	for _, w := range validateSkillName(name, parentDirName, isDeclaredSkill) {
		diagnostics = append(diagnostics, SkillDiagnostic{
			Kind:    DiagnosticWarning,
			Message: w,
			Path:    filePath,
		})
	}

	disableModel, _ := fm["disable-model-invocation"].(bool)

	return &Skill{
		Name:                   name,
		Description:            description,
		FilePath:               filePath,
		BaseDir:                baseDir,
		Source:                 source,
		DisableModelInvocation: disableModel,
	}, diagnostics
}

// Lightweight .gitignore/.ignore/.fdignore matcher implemented in pure Go stdlib.
type ignoreRule struct {
	negated   bool
	dirOnly   bool
	anchored  bool
	pattern   string
}

type dirIgnore struct {
	baseDir string
	rules   []ignoreRule
}

func buildDirIgnore(dir string) *dirIgnore {
	var rules []ignoreRule
	for _, name := range ignoreFileNames {
		p := filepath.Join(dir, name)
		info, err := os.Stat(p)
		if err != nil || info.IsDir() {
			continue
		}
		raw, err := os.ReadFile(p)
		if err != nil {
			continue
		}
		for _, line := range strings.Split(strings.ReplaceAll(string(raw), "\r\n", "\n"), "\n") {
			trimmed := strings.TrimRight(line, " \t")
			if trimmed == "" || strings.HasPrefix(trimmed, "#") {
				continue
			}
			r := ignoreRule{}
			if strings.HasPrefix(trimmed, "!") {
				r.negated = true
				trimmed = trimmed[1:]
			} else if strings.HasPrefix(trimmed, `\#`) || strings.HasPrefix(trimmed, `\!`) {
				trimmed = trimmed[1:]
			}
			if strings.HasSuffix(trimmed, "/") {
				r.dirOnly = true
				trimmed = strings.TrimSuffix(trimmed, "/")
			}
			if trimmed == "" {
				continue
			}
			if strings.HasPrefix(trimmed, "/") {
				r.anchored = true
				trimmed = strings.TrimPrefix(trimmed, "/")
			} else if strings.Contains(trimmed, "/") {
				r.anchored = true
			}
			r.pattern = trimmed
			rules = append(rules, r)
		}
	}
	if len(rules) == 0 {
		return nil
	}
	return &dirIgnore{baseDir: dir, rules: rules}
}

func globMatchSegment(pattern, s string) bool {
	matched, err := path.Match(pattern, s)
	return err == nil && matched
}

func globMatchRel(pattern, rel string) bool {
	if !strings.Contains(pattern, "**") {
		return globMatchSegment(pattern, rel)
	}
	patParts := strings.Split(pattern, "/")
	relParts := strings.Split(rel, "/")
	return matchSegments(patParts, relParts)
}

func matchSegments(pat, rel []string) bool {
	for len(pat) > 0 {
		if pat[0] == "**" {
			pat = pat[1:]
			if len(pat) == 0 {
				return true
			}
			for i := 0; i <= len(rel); i++ {
				if matchSegments(pat, rel[i:]) {
					return true
				}
			}
			return false
		}
		if len(rel) == 0 {
			return false
		}
		if !globMatchSegment(pat[0], rel[0]) {
			return false
		}
		pat = pat[1:]
		rel = rel[1:]
	}
	return len(rel) == 0
}

// match returns: 1 = ignored, -1 = whitelisted, 0 = no match.
func (ig *dirIgnore) match(targetPath string, isDir bool) int {
	rel, err := filepath.Rel(ig.baseDir, targetPath)
	if err != nil || rel == "." || strings.HasPrefix(rel, "..") {
		return 0
	}
	relSlash := filepath.ToSlash(rel)
	parts := strings.Split(relSlash, "/")

	result := 0
	for _, r := range ig.rules {
		matched := false
		if r.anchored {
			// Match full relative path or any parent directory prefix
			if !r.dirOnly {
				if globMatchRel(r.pattern, relSlash) {
					matched = true
				}
			} else if isDir && globMatchRel(r.pattern, relSlash) {
				matched = true
			}
			if !matched {
				// Check parent directories along the path
				for i := 1; i < len(parts); i++ {
					prefix := strings.Join(parts[:i], "/")
					if globMatchRel(r.pattern, prefix) {
						matched = true
						break
					}
				}
			}
		} else {
			// Unanchored: matches basename or any parent directory name
			if !r.dirOnly {
				if globMatchSegment(r.pattern, parts[len(parts)-1]) {
					matched = true
				}
			} else if isDir && globMatchSegment(r.pattern, parts[len(parts)-1]) {
				matched = true
			}
			if !matched {
				for i := 0; i < len(parts)-1; i++ {
					if globMatchSegment(r.pattern, parts[i]) {
						matched = true
						break
					}
				}
			}
		}
		if matched {
			if r.negated {
				result = -1
			} else {
				result = 1
			}
		}
	}
	return result
}

func isIgnoredByStack(ignores []*dirIgnore, targetPath string, isDir bool) bool {
	for i := len(ignores) - 1; i >= 0; i-- {
		m := ignores[i].match(targetPath, isDir)
		if m > 0 {
			return true
		}
		if m < 0 {
			return false
		}
	}
	return false
}

func scanSkillsDir(dir, source string, includeRootFiles bool, ignores *[]*dirIgnore, out *LoadSkillsResult) {
	info, err := os.Stat(dir)
	if err != nil || !info.IsDir() {
		return
	}

	pushed := false
	if ig := buildDirIgnore(dir); ig != nil {
		*ignores = append(*ignores, ig)
		pushed = true
	}
	defer func() {
		if pushed {
			*ignores = (*ignores)[:len(*ignores)-1]
		}
	}()

	dirEntries, err := os.ReadDir(dir)
	if err != nil {
		return
	}
	sort.Slice(dirEntries, func(i, j int) bool {
		return dirEntries[i].Name() < dirEntries[j].Name()
	})

	// First pass: check if this directory itself is a skill root (contains SKILL.md)
	for _, de := range dirEntries {
		if de.Name() == "SKILL.md" {
			fullPath := filepath.Join(dir, de.Name())
			fi, err := os.Stat(fullPath)
			if err == nil && !fi.IsDir() && !isIgnoredByStack(*ignores, fullPath, false) {
				skill, diags := loadSkillFromFile(fullPath, source)
				if skill != nil {
					out.Skills = append(out.Skills, *skill)
				}
				out.Diagnostics = append(out.Diagnostics, diags...)
				return
			}
		}
	}

	// Second pass: recurse into subdirectories and optionally load direct root *.md files
	for _, de := range dirEntries {
		name := de.Name()
		if strings.HasPrefix(name, ".") {
			continue
		}
		if _, skip := skippedDirs[name]; skip {
			continue
		}

		fullPath := filepath.Join(dir, name)
		fi, err := os.Stat(fullPath)
		if err != nil {
			continue
		}
		isDir := fi.IsDir()
		if isIgnoredByStack(*ignores, fullPath, isDir) {
			continue
		}

		if isDir {
			scanSkillsDir(fullPath, source, false, ignores, out)
		} else if includeRootFiles && strings.HasSuffix(name, ".md") {
			skill, diags := loadSkillFromFile(fullPath, source)
			if skill != nil {
				out.Skills = append(out.Skills, *skill)
			}
			out.Diagnostics = append(out.Diagnostics, diags...)
		}
	}
}

// LoadSkillsFromDir scans a directory for SKILL.md skills and direct root .md files.
func LoadSkillsFromDir(dir, source string) LoadSkillsResult {
	var out LoadSkillsResult
	var ignores []*dirIgnore
	scanSkillsDir(dir, source, true, &ignores, &out)
	return out
}

func canonicalPathKey(p string) string {
	resolved := p
	if abs, err := filepath.Abs(p); err == nil {
		resolved = abs
	}
	if eval, err := filepath.EvalSymlinks(resolved); err == nil {
		resolved = eval
	}
	resolved = filepath.Clean(resolved)
	if runtime.GOOS == "windows" {
		resolved = strings.ToLower(resolved)
	}
	return resolved
}

// LoadSkills discovers skills from configured default directories and explicit paths,
// deduplicating by canonical path and name (first winner + collision diagnostic).
func LoadSkills(opts LoadSkillsOptions) LoadSkillsResult {
	byName := make(map[string]Skill)
	var orderedNames []string
	seenRealPaths := make(map[string]struct{})
	var diagnostics []SkillDiagnostic
	var collisionDiagnostics []SkillDiagnostic

	addResult := func(res LoadSkillsResult) {
		diagnostics = append(diagnostics, res.Diagnostics...)
		for _, skill := range res.Skills {
			realKey := canonicalPathKey(skill.FilePath)
			if _, seen := seenRealPaths[realKey]; seen {
				continue
			}
			if existing, dup := byName[skill.Name]; dup {
				collisionDiagnostics = append(collisionDiagnostics, SkillDiagnostic{
					Kind:    DiagnosticCollision,
					Message: fmt.Sprintf("name %q collision: already loaded from %s", skill.Name, existing.FilePath),
					Path:    skill.FilePath,
				})
			} else {
				orderedNames = append(orderedNames, skill.Name)
				byName[skill.Name] = skill
				seenRealPaths[realKey] = struct{}{}
			}
		}
	}

	if opts.IncludeDefaults {
		if opts.AgentDir != "" {
			addResult(LoadSkillsFromDir(filepath.Join(opts.AgentDir, "skills"), "user"))
		}
		if opts.Cwd != "" {
			addResult(LoadSkillsFromDir(filepath.Join(opts.Cwd, ".xgbot", "skills"), "project"))
			addResult(LoadSkillsFromDir(filepath.Join(opts.Cwd, "skills"), "project"))
			addResult(LoadSkillsFromDir(filepath.Join(opts.Cwd, ".pi", "skills"), "project"))
		}
	}

	for _, rawPath := range opts.SkillPaths {
		resolved := rawPath
		if !filepath.IsAbs(rawPath) && opts.Cwd != "" {
			resolved = filepath.Join(opts.Cwd, rawPath)
		}
		fi, err := os.Stat(resolved)
		if err != nil {
			addResult(LoadSkillsResult{
				Diagnostics: []SkillDiagnostic{{
					Kind:    DiagnosticWarning,
					Message: "skill path does not exist",
					Path:    resolved,
				}},
			})
			continue
		}
		if fi.IsDir() {
			addResult(LoadSkillsFromDir(resolved, "path"))
		} else if strings.EqualFold(filepath.Ext(resolved), ".md") {
			skill, diags := loadSkillFromFile(resolved, "path")
			var skills []Skill
			if skill != nil {
				skills = append(skills, *skill)
			}
			addResult(LoadSkillsResult{Skills: skills, Diagnostics: diags})
		} else {
			addResult(LoadSkillsResult{
				Diagnostics: []SkillDiagnostic{{
					Kind:    DiagnosticWarning,
					Message: "skill path is not a markdown file",
					Path:    resolved,
				}},
			})
		}
	}

	diagnostics = append(diagnostics, collisionDiagnostics...)
	skills := make([]Skill, 0, len(orderedNames))
	for _, name := range orderedNames {
		skills = append(skills, byName[name])
	}
	return LoadSkillsResult{
		Skills:      skills,
		Diagnostics: diagnostics,
	}
}

func escapeXML(s string) string {
	r := strings.NewReplacer(
		"&", "&amp;",
		"<", "&lt;",
		">", "&gt;",
		"\"", "&quot;",
		"'", "&apos;",
	)
	return r.Replace(s)
}

// FormatSkillsForPrompt formats visible skills into Pi's `<available_skills>` XML prompt block,
// excluding skills with DisableModelInvocation == true.
func FormatSkillsForPrompt(skills []Skill) string {
	var visible []Skill
	for _, s := range skills {
		if !s.DisableModelInvocation {
			visible = append(visible, s)
		}
	}
	if len(visible) == 0 {
		return ""
	}

	lines := []string{
		"\n\nThe following skills provide specialized instructions for specific tasks.",
		"Use the read tool to load a skill's file when the task matches its description.",
		"Resolve relative paths against the skill's directory (parent of SKILL.md). Use absolute paths in tool calls.",
		"",
		"<available_skills>",
	}
	for _, skill := range visible {
		lines = append(lines,
			"  <skill>",
			fmt.Sprintf("    <name>%s</name>", escapeXML(skill.Name)),
			fmt.Sprintf("    <description>%s</description>", escapeXML(skill.Description)),
			fmt.Sprintf("    <location>%s</location>", escapeXML(skill.FilePath)),
			"  </skill>",
		)
	}
	lines = append(lines, "</available_skills>")
	return strings.Join(lines, "\n")
}

// FindSkill finds a skill by exact name (including skills with DisableModelInvocation == true).
func FindSkill(skills []Skill, name string) (Skill, bool) {
	for _, s := range skills {
		if s.Name == name {
			return s, true
		}
	}
	return Skill{}, false
}

// ReadSkillBody reads a skill's markdown body (stripping YAML frontmatter) for explicit invocation.
func ReadSkillBody(skill Skill) (string, error) {
	raw, err := os.ReadFile(skill.FilePath)
	if err != nil {
		return "", err
	}
	_, body, err := ParseFrontmatter(string(raw))
	if err != nil {
		return "", fmt.Errorf("%w: %s", ErrSkill, err.Error())
	}
	return body, nil
}
