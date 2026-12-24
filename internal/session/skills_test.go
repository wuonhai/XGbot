package session

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func writeSkillFile(t *testing.T, path, content string) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatalf("MkdirAll %s: %v", path, err)
	}
	if err := os.WriteFile(path, []byte(content), 0o600); err != nil {
		t.Fatalf("WriteFile %s: %v", path, err)
	}
}

func TestParseFrontmatter_ScalarsQuotesBlockScalarsAndBOM(t *testing.T) {
	raw := "\ufeff---\r\nname: my-skill\r\ndescription: >\r\n  First line\r\n  second line\r\ndisable-model-invocation: true\r\nnotes: \"quoted: value\"\r\n---\r\n# Body\r\nHello skill"
	fm, body, err := ParseFrontmatter(raw)
	if err != nil {
		t.Fatalf("ParseFrontmatter failed: %v", err)
	}
	if fm["name"] != "my-skill" {
		t.Fatalf("expected name=my-skill, got %v", fm["name"])
	}
	if fm["description"] != "First line second line" {
		t.Fatalf("unexpected folded description: %q", fm["description"])
	}
	if fm["disable-model-invocation"] != true {
		t.Fatalf("expected disable-model-invocation=true, got %v", fm["disable-model-invocation"])
	}
	if fm["notes"] != "quoted: value" {
		t.Fatalf("unexpected notes: %q", fm["notes"])
	}
	if body != "# Body\nHello skill" {
		t.Fatalf("unexpected body: %q", body)
	}
}

func TestLoadSkills_DefaultsIgnoreDedupAndCollisions(t *testing.T) {
	cwd := t.TempDir()
	agentDir := t.TempDir()

	// 1. User skill in agentDir/skills
	writeSkillFile(t, filepath.Join(agentDir, "skills", "alpha", "SKILL.md"), "---\nname: alpha\ndescription: User alpha skill\n---\nAlpha body")

	// 2. Project skill in <cwd>/.xgbot/skills (also collides on alpha!)
	writeSkillFile(t, filepath.Join(cwd, ".xgbot", "skills", "alpha", "SKILL.md"), "---\nname: alpha\ndescription: Project alpha collision\n---\nCollision")
	writeSkillFile(t, filepath.Join(cwd, ".xgbot", "skills", "beta", "SKILL.md"), "---\nname: beta\ndescription: Beta from .xgbot\n---\nBeta body")

	// 3. Project skill in <cwd>/skills
	writeSkillFile(t, filepath.Join(cwd, "skills", "gamma", "SKILL.md"), "---\nname: gamma\ndescription: Gamma from skills/\n---\nGamma body")

	// 4. Hidden/disabled skill in <cwd>/.pi/skills
	writeSkillFile(t, filepath.Join(cwd, ".pi", "skills", "secret", "SKILL.md"), "---\nname: secret\ndescription: Manual only\ndisable-model-invocation: true\n---\nSecret body")

	// 5. Ignored via .gitignore and skipped dirs (node_modules, .git, target)
	writeSkillFile(t, filepath.Join(cwd, "skills", ".gitignore"), "ignored-skill/\n*.tmp.md\n!kept-dir/\n")
	writeSkillFile(t, filepath.Join(cwd, "skills", "ignored-skill", "SKILL.md"), "---\nname: ignored-skill\ndescription: Should be ignored\n---\n")
	writeSkillFile(t, filepath.Join(cwd, "skills", "node_modules", "nm-skill", "SKILL.md"), "---\nname: nm-skill\ndescription: Should be skipped\n---\n")
	writeSkillFile(t, filepath.Join(cwd, "skills", "target", "tgt-skill", "SKILL.md"), "---\nname: tgt-skill\ndescription: Should be skipped\n---\n")

	// 6. Explicit skill path referencing an already-loaded skill (canonical dedup -> no collision!)
	betaFile := filepath.Join(cwd, ".xgbot", "skills", "beta", "SKILL.md")

	res := LoadSkills(LoadSkillsOptions{
		Cwd:             cwd,
		AgentDir:        agentDir,
		SkillPaths:      []string{betaFile, filepath.Join(cwd, "nonexistent")},
		IncludeDefaults: true,
	})

	if len(res.Skills) != 4 {
		t.Fatalf("expected 4 unique skills (alpha, beta, gamma, secret), got %d: %+v", len(res.Skills), res.Skills)
	}
	// First winner for alpha must be user skill
	alpha, ok := FindSkill(res.Skills, "alpha")
	if !ok || alpha.Source != "user" || alpha.Description != "User alpha skill" {
		t.Fatalf("expected user alpha to win, got %+v", alpha)
	}

	// Verify collision diagnostic for project alpha, and warning for nonexistent path,
	// and NO collision for canonical-duplicate betaFile.
	collisions := 0
	warnings := 0
	for _, d := range res.Diagnostics {
		switch d.Kind {
		case DiagnosticCollision:
			collisions++
			if !strings.Contains(d.Message, `"alpha"`) {
				t.Fatalf("unexpected collision diagnostic: %+v", d)
			}
		case DiagnosticWarning:
			warnings++
		}
	}
	if collisions != 1 {
		t.Fatalf("expected exactly 1 collision diagnostic, got %d (%+v)", collisions, res.Diagnostics)
	}
	if warnings != 1 {
		t.Fatalf("expected 1 warning for nonexistent path, got %d (%+v)", warnings, res.Diagnostics)
	}

	// FormatSkillsForPrompt must exclude disable-model-invocation skills and escape XML
	promptBlock := FormatSkillsForPrompt(res.Skills)
	if !strings.Contains(promptBlock, "<available_skills>") || !strings.Contains(promptBlock, "<name>alpha</name>") || !strings.Contains(promptBlock, "<name>gamma</name>") {
		t.Fatalf("unexpected skills prompt block:\n%s", promptBlock)
	}
	if strings.Contains(promptBlock, "secret") {
		t.Fatalf("disabled skill 'secret' leaked into prompt block:\n%s", promptBlock)
	}

	// ReadSkillBody still works on disabled skill
	secret, ok := FindSkill(res.Skills, "secret")
	if !ok {
		t.Fatalf("FindSkill should find disabled skill")
	}
	body, err := ReadSkillBody(secret)
	if err != nil || body != "Secret body" {
		t.Fatalf("ReadSkillBody failed: body=%q err=%v", body, err)
	}
}

func TestFormatSkillsForPrompt_EscapesXMLAndEmptyWhenHidden(t *testing.T) {
	hidden := []Skill{{Name: "h", Description: "d", DisableModelInvocation: true}}
	if out := FormatSkillsForPrompt(hidden); out != "" {
		t.Fatalf("expected empty output when all skills disabled, got %q", out)
	}

	xmlSkills := []Skill{{
		Name:        "doc-tool",
		Description: `Handles <xlsx> & "docx" 'pdf'`,
		FilePath:    `/tmp/a&b/SKILL.md`,
	}}
	out := FormatSkillsForPrompt(xmlSkills)
	if !strings.Contains(out, `&lt;xlsx&gt; &amp; &quot;docx&quot; &apos;pdf&apos;`) {
		t.Fatalf("expected XML entities escaped, got:\n%s", out)
	}
}
