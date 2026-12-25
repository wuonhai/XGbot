package bunny

import (
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"
	"unicode/utf8"
)

// BriefSections defines the 7 fixed canonical sections of a Bunny Space Brief.
var BriefSections = []string{
	"Goal",
	"Constraints",
	"Plan",
	"Active Work",
	"Decisions",
	"Open Questions",
	"Context",
}

const (
	BriefSoftCharLimit = 12_000
	MemorySoftLineCap  = 200
)

// DiskStore manages atomic Markdown persistence under <root>/.xgbot/bunny/.
type DiskStore struct {
	Root string
}

// NewDiskStore creates a DiskStore rooted at <cwd>/.xgbot/bunny (or explicit dir).
func NewDiskStore(bunnyRoot string) *DiskStore {
	return &DiskStore{Root: bunnyRoot}
}

// AtomicWriteFile writes data to a sibling temp file, fsyncs, and atomically renames it to target.
func AtomicWriteFile(target string, data []byte) error {
	dir := filepath.Dir(target)
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return err
	}
	tmp, err := os.CreateTemp(dir, ".tmp-*")
	if err != nil {
		return err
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
		return err
	}
	if err := tmp.Sync(); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	if err := os.Rename(tmpName, target); err != nil {
		return err
	}
	cleanup = false
	return nil
}

// BriefRevision computes the 12-hex SHA-256 optimistic concurrency revision token for a brief.
func BriefRevision(content string) string {
	sum := sha256.Sum256([]byte(content))
	return hex.EncodeToString(sum[:])[:12]
}

// RenderBrief renders a canonical 7-section Space Brief Markdown document.
func RenderBrief(title string, sections map[string]string) string {
	var b strings.Builder
	b.Grow(1024)
	if strings.TrimSpace(title) == "" {
		title = "Workspace Space"
	}
	b.WriteString("# ")
	b.WriteString(strings.TrimSpace(title))
	b.WriteString("\n\n")
	for _, sec := range BriefSections {
		b.WriteString("## ")
		b.WriteString(sec)
		b.WriteString("\n")
		body := strings.TrimSpace(sections[sec])
		if body == "" {
			body = "- (empty)"
		}
		b.WriteString(body)
		b.WriteString("\n\n")
	}
	return b.String()
}

// ParseBriefSections parses a 7-section Markdown brief while respecting fenced code blocks
// so `## ` lines inside ``` blocks are never misinterpreted as section headings.
func ParseBriefSections(md string) map[string]string {
	out := make(map[string]string, len(BriefSections))
	for _, s := range BriefSections {
		out[s] = ""
	}
	canonical := make(map[string]string, len(BriefSections))
	for _, s := range BriefSections {
		canonical[strings.ToLower(s)] = s
	}

	var cur string
	var buf strings.Builder
	inFence := false

	flush := func() {
		if cur != "" {
			out[cur] = strings.TrimSpace(buf.String())
			buf.Reset()
		}
	}

	for _, line := range strings.Split(strings.ReplaceAll(md, "\r\n", "\n"), "\n") {
		trimmed := strings.TrimSpace(line)
		if strings.HasPrefix(trimmed, "```") {
			inFence = !inFence
		}
		if !inFence && strings.HasPrefix(trimmed, "## ") {
			heading := strings.TrimSpace(strings.TrimPrefix(trimmed, "## "))
			if canon, ok := canonical[strings.ToLower(heading)]; ok {
				flush()
				cur = canon
				continue
			}
		}
		if cur != "" {
			if buf.Len() > 0 {
				buf.WriteByte('\n')
			}
			buf.WriteString(line)
		}
	}
	flush()
	return out
}

// SanitizeSlug normalizes a space identifier to a safe filesystem slug.
func SanitizeSlug(raw string) string {
	raw = strings.ToLower(strings.TrimSpace(raw))
	var b strings.Builder
	for _, r := range raw {
		if (r >= 'a' && r <= 'z') || (r >= '0' && r <= '9') || r == '-' || r == '_' {
			b.WriteRune(r)
		} else if r == ' ' || r == '/' {
			b.WriteByte('-')
		}
	}
	slug := strings.Trim(b.String(), "-_")
	if slug == "" {
		return "default"
	}
	if len(slug) > 48 {
		slug = slug[:48]
	}
	return slug
}

func (d *DiskStore) spaceDir(slug string) string {
	return filepath.Join(d.Root, "spaces", SanitizeSlug(slug))
}

// SaveBrief atomically writes spaces/<slug>/brief.md and performs 12k soft-tidy archival
// to spaces/<slug>/context-archive.md if the brief exceeds BriefSoftCharLimit.
func (d *DiskStore) SaveBrief(slug, title, markdown string) (finalContent string, revision string, archivedChars int, err error) {
	finalContent = markdown
	if utf8.RuneCountInString(finalContent) > BriefSoftCharLimit {
		secs := ParseBriefSections(finalContent)
		ctxLines := strings.Split(secs["Context"], "\n")
		if len(ctxLines) > 12 {
			cut := len(ctxLines) - 12
			archived := strings.Join(ctxLines[:cut], "\n")
			archivedChars = utf8.RuneCountInString(archived)
			secs["Context"] = strings.Join(ctxLines[cut:], "\n")
			finalContent = RenderBrief(title, secs)
			archivePath := filepath.Join(d.spaceDir(slug), "context-archive.md")
			prev, _ := os.ReadFile(archivePath)
			stamp := time.Now().UTC().Format(time.RFC3339)
			next := string(prev) + fmt.Sprintf("\n<!-- archived %s -->\n%s\n", stamp, archived)
			_ = AtomicWriteFile(archivePath, []byte(next))
		}
	}
	target := filepath.Join(d.spaceDir(slug), "brief.md")
	if err = AtomicWriteFile(target, []byte(finalContent)); err != nil {
		return "", "", 0, err
	}
	return finalContent, BriefRevision(finalContent), archivedChars, nil
}

// ReadBrief loads spaces/<slug>/brief.md if it exists.
func (d *DiskStore) ReadBrief(slug string) (string, bool) {
	b, err := os.ReadFile(filepath.Join(d.spaceDir(slug), "brief.md"))
	if err != nil {
		return "", false
	}
	return string(b), true
}

// SaveWorkerConstraints writes the active 70/30 Work-State Ledger constraints for workers.
func (d *DiskStore) SaveWorkerConstraints(slug, markdown string) error {
	target := filepath.Join(d.spaceDir(slug), "worker-constraints.md")
	return AtomicWriteFile(target, []byte(markdown))
}

// AppendMemoryNote appends a line to memory/memory.md, rotating older lines beyond 200
// into memory/archive.md, and appends to daily/YYYY-MM-DD.md.
func (d *DiskStore) AppendMemoryNote(note string, now time.Time) error {
	note = strings.TrimSpace(note)
	if note == "" {
		return nil
	}
	memPath := filepath.Join(d.Root, "memory", "memory.md")
	prevBytes, _ := os.ReadFile(memPath)
	lines := []string{}
	for _, ln := range strings.Split(strings.TrimSpace(string(prevBytes)), "\n") {
		if strings.TrimSpace(ln) != "" {
			lines = append(lines, ln)
		}
	}
	entry := fmt.Sprintf("- [%s] %s", now.UTC().Format("2006-01-02 15:04"), note)
	lines = append(lines, entry)

	if len(lines) > MemorySoftLineCap {
		overflow := lines[:len(lines)-MemorySoftLineCap]
		lines = lines[len(lines)-MemorySoftLineCap:]
		archPath := filepath.Join(d.Root, "memory", "archive.md")
		prevArch, _ := os.ReadFile(archPath)
		archOut := string(prevArch) + strings.Join(overflow, "\n") + "\n"
		_ = AtomicWriteFile(archPath, []byte(archOut))
	}
	if err := AtomicWriteFile(memPath, []byte(strings.Join(lines, "\n")+"\n")); err != nil {
		return err
	}

	dailyPath := filepath.Join(d.Root, "daily", now.UTC().Format("2006-01-02")+".md")
	prevDaily, _ := os.ReadFile(dailyPath)
	return AtomicWriteFile(dailyPath, []byte(string(prevDaily)+entry+"\n"))
}

// AppendForgotten records a forgotten memory key into forgotten.md for auditability.
func (d *DiskStore) AppendForgotten(key string, now time.Time) error {
	p := filepath.Join(d.Root, "forgotten.md")
	prev, _ := os.ReadFile(p)
	line := fmt.Sprintf("- %s | %s\n", now.UTC().Format(time.RFC3339), key)
	return AtomicWriteFile(p, []byte(string(prev)+line))
}

// SaveSkillCandidate writes a promoted repeated-workflow SKILL.md candidate to disk.
func (d *DiskStore) SaveSkillCandidate(fingerprint, title, template string, count int) (string, error) {
	sum := sha256.Sum256([]byte(fingerprint))
	short := hex.EncodeToString(sum[:])[:8]
	filename := fmt.Sprintf("wf-%s.md", short)
	target := filepath.Join(d.Root, "skills", "candidates", filename)
	body := fmt.Sprintf("---\nname: wf-%s\ndescription: Auto-extracted repeated workflow (%dx) — %s\n---\n\n# %s\n\nObserved Count: %d\n\n## Workflow Steps\n\n%s\n",
		short, count, title, title, count, strings.TrimSpace(template))
	if err := AtomicWriteFile(target, []byte(body)); err != nil {
		return "", err
	}
	return target, nil
}
