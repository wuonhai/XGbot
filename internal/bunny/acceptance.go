package bunny

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"unicode/utf8"

	"github.com/wuonhai/XGbot/internal/simdaccel"
)

// AcceptanceTier controls the rigor of 2-step acceptance & claim locking.
type AcceptanceTier string

const (
	TierLight    AcceptanceTier = "light"
	TierStandard AcceptanceTier = "standard"
	TierHeavy    AcceptanceTier = "heavy"
)

// Step1Spec defines zero-token deterministic machine checks for a deliverable.
type Step1Spec struct {
	FileExists  []string `json:"file_exists,omitempty"`
	Contains    []string `json:"contains,omitempty"`
	NotContains []string `json:"not_contains,omitempty"`
	Headings    []string `json:"headings,omitempty"`
}

// Step1CheckResult records one deterministic machine check outcome.
type Step1CheckResult struct {
	Kind   string `json:"kind"`
	Target string `json:"target"`
	Passed bool   `json:"passed"`
	Detail string `json:"detail,omitempty"`
}

// Step1Report is the zero-token machine verification output plus `<task-report>` XML.
type Step1Report struct {
	Passed             bool               `json:"passed"`
	Checks             []Step1CheckResult `json:"checks"`
	PlaceholderMatches []string           `json:"placeholder_matches,omitempty"`
	Truncated          bool               `json:"truncated"`
	TruncationReason   string             `json:"truncation_reason,omitempty"`
	XML                string             `json:"xml"`
}

// Step2Verdict is the read-only Verifier verdict parsed backwards from fenced JSON.
type Step2Verdict struct {
	Verdict string   `json:"verdict"` // "PASS" | "FAIL"
	Reason  string   `json:"reason"`
	Missing []string `json:"missing,omitempty"`
	Source  string   `json:"source"` // "fenced_json_backwards" | "deterministic_verifier"
}

// AutoTier classifies an assignment into Light, Standard, or Heavy acceptance rigor.
func AutoTier(title, prompt string, spec Step1Spec, strictClaim bool) AcceptanceTier {
	if strictClaim {
		return TierHeavy
	}
	low := strings.ToLower(title + " " + prompt)
	for _, kw := range []string{"migration", "deploy", "production", "security", "auth", "payment", "schema", "delete", "release", "迁移", "发布", "生产", "安全", "权限"} {
		if strings.Contains(low, kw) {
			return TierHeavy
		}
	}
	if len(spec.FileExists) >= 3 || len(spec.Contains)+len(spec.Headings) >= 4 {
		return TierHeavy
	}
	if len(spec.FileExists) > 0 || len(spec.Contains) > 0 || len(spec.Headings) > 0 || len(prompt) > 140 {
		return TierStandard
	}
	return TierLight
}

var placeholderTokens = []string{
	"TODO",
	"FIXME",
	"TBD",
	"Lorem ipsum",
	"[insert ",
	"<placeholder>",
	"placeholder_here",
}

// RunStep1Checks executes zero-token machine checks on output and workspace files,
// generating `<task-report>` XML for Step-2 verification.
func RunStep1Checks(cwd, output string, spec Step1Spec) Step1Report {
	var checks []Step1CheckResult
	allPass := true

	for _, rel := range spec.FileExists {
		p := rel
		if !filepath.IsAbs(p) && cwd != "" {
			p = filepath.Join(cwd, p)
		}
		_, err := os.Stat(p)
		ok := err == nil
		if !ok {
			allPass = false
		}
		checks = append(checks, Step1CheckResult{
			Kind:   "file_exists",
			Target: rel,
			Passed: ok,
			Detail: func() string {
				if ok {
					return "found"
				}
				return "missing file"
			}(),
		})
	}

	outBytes := []byte(output)
	for _, needle := range spec.Contains {
		ok := simdaccel.ContainsLiteral(outBytes, []byte(needle))
		if !ok {
			allPass = false
		}
		checks = append(checks, Step1CheckResult{
			Kind:   "contains",
			Target: needle,
			Passed: ok,
		})
	}
	for _, forbid := range spec.NotContains {
		ok := !simdaccel.ContainsLiteral(outBytes, []byte(forbid))
		if !ok {
			allPass = false
		}
		checks = append(checks, Step1CheckResult{
			Kind:   "not_contains",
			Target: forbid,
			Passed: ok,
		})
	}
	for _, h := range spec.Headings {
		ok := simdaccel.ContainsLiteral(outBytes, []byte("# "+h)) ||
			simdaccel.ContainsLiteral(outBytes, []byte("## "+h)) ||
			simdaccel.ContainsLiteral(outBytes, []byte("### "+h))
		if !ok {
			allPass = false
		}
		checks = append(checks, Step1CheckResult{
			Kind:   "heading",
			Target: h,
			Passed: ok,
		})
	}

	// Placeholder scan (AVX2 literal search).
	var placeholders []string
	for _, ph := range placeholderTokens {
		if simdaccel.ContainsLiteral(outBytes, []byte(ph)) {
			placeholders = append(placeholders, ph)
		}
	}
	if len(placeholders) > 0 {
		allPass = false
	}

	// Truncation scan: unclosed code fence or abrupt empty output.
	truncated := false
	truncReason := ""
	trimmed := strings.TrimSpace(output)
	if trimmed == "" {
		truncated = true
		truncReason = "empty deliverable output"
		allPass = false
	} else {
		fences := strings.Count(trimmed, "```")
		if fences%2 != 0 {
			truncated = true
			truncReason = "unclosed markdown code fence"
			allPass = false
		} else if strings.HasSuffix(trimmed, "...") && utf8.RuneCountInString(trimmed) < 40 {
			truncated = true
			truncReason = "truncated short stub"
			allPass = false
		}
	}

	var xml strings.Builder
	xml.WriteString("<task-report>\n")
	xml.WriteString(fmt.Sprintf("  <step1 passed=\"%v\" truncated=\"%v\" placeholders=\"%d\">\n", allPass, truncated, len(placeholders)))
	for _, c := range checks {
		xml.WriteString(fmt.Sprintf("    <check kind=%q target=%q passed=\"%v\" />\n", c.Kind, c.Target, c.Passed))
	}
	if len(placeholders) > 0 {
		xml.WriteString(fmt.Sprintf("    <placeholders>%s</placeholders>\n", strings.Join(placeholders, ", ")))
	}
	if truncated {
		xml.WriteString(fmt.Sprintf("    <truncation>%s</truncation>\n", truncReason))
	}
	xml.WriteString("  </step1>\n")
	xml.WriteString("</task-report>")

	return Step1Report{
		Passed:             allPass,
		Checks:             checks,
		PlaceholderMatches: placeholders,
		Truncated:          truncated,
		TruncationReason:   truncReason,
		XML:                xml.String(),
	}
}

// RunStep2Verify evaluates Step-1 XML and optional Verifier LLM text.
// If verifierText contains fenced JSON, it uses AVX2 backwards scanning (`FindLastFencedJSONString`)
// so prompt injection earlier in worker outputs can never spoof a PASS verdict.
func RunStep2Verify(step1 Step1Report, verifierText string) Step2Verdict {
	if !step1.Passed {
		var missing []string
		for _, c := range step1.Checks {
			if !c.Passed {
				missing = append(missing, fmt.Sprintf("%s:%s", c.Kind, c.Target))
			}
		}
		if len(step1.PlaceholderMatches) > 0 {
			missing = append(missing, "placeholders:"+strings.Join(step1.PlaceholderMatches, ","))
		}
		if step1.Truncated {
			missing = append(missing, "truncated:"+step1.TruncationReason)
		}
		return Step2Verdict{
			Verdict: "FAIL",
			Reason:  "Step-1 zero-token machine checks failed",
			Missing: missing,
			Source:  "deterministic_verifier",
		}
	}

	if strings.TrimSpace(verifierText) != "" {
		if rawJSON, ok := simdaccel.FindLastFencedJSONString(verifierText); ok {
			var parsed struct {
				Verdict string   `json:"verdict"`
				Reason  string   `json:"reason"`
				Missing []string `json:"missing"`
			}
			if err := json.Unmarshal([]byte(rawJSON), &parsed); err == nil {
				v := strings.ToUpper(strings.TrimSpace(parsed.Verdict))
				if v == "PASS" || v == "FAIL" {
					return Step2Verdict{
						Verdict: v,
						Reason:  strings.TrimSpace(parsed.Reason),
						Missing: parsed.Missing,
						Source:  "fenced_json_backwards",
					}
				}
			}
		}
	}

	return Step2Verdict{
		Verdict: "PASS",
		Reason:  "All Step-1 machine checks and read-only verifier invariants satisfied",
		Source:  "deterministic_verifier",
	}
}

// FormatPyramidL2 produces a concise pyramid-principle L2 notification strictly < 450 Unicode runes.
func FormatPyramidL2(title, verdict, summary string, artifacts []string) string {
	var b strings.Builder
	b.WriteString("【")
	b.WriteString(verdict)
	b.WriteString("】")
	b.WriteString(strings.TrimSpace(title))
	b.WriteString("\n结论：")
	b.WriteString(strings.TrimSpace(summary))
	if len(artifacts) > 0 {
		b.WriteString("\n产物：")
		b.WriteString(strings.Join(artifacts, ", "))
	}
	res := b.String()
	if utf8.RuneCountInString(res) < 450 {
		return res
	}
	var out strings.Builder
	n := 0
	for _, r := range res {
		if n >= 445 {
			break
		}
		out.WriteRune(r)
		n++
	}
	out.WriteString("...")
	return out.String()
}

// FirstParagraphSlice returns the first paragraph capped strictly at <= maxTokens (default 300).
func FirstParagraphSlice(text string, maxTokens int) string {
	if maxTokens <= 0 {
		maxTokens = 300
	}
	trimmed := strings.TrimSpace(text)
	if trimmed == "" {
		return ""
	}
	if idx := strings.Index(trimmed, "\n\n"); idx > 0 {
		trimmed = strings.TrimSpace(trimmed[:idx])
	}
	if simdaccel.EstimateTokens(trimmed) <= maxTokens {
		return trimmed
	}
	runes := []rune(trimmed)
	lo, hi := 0, len(runes)
	for lo < hi {
		mid := (lo + hi + 1) / 2
		if simdaccel.EstimateTokens(string(runes[:mid])) <= maxTokens-2 {
			lo = mid
		} else {
			hi = mid - 1
		}
	}
	return strings.TrimSpace(string(runes[:lo])) + "..."
}
