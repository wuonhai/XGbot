package ai

import (
	"encoding/json"
	"fmt"
	"math"
	"regexp"
	"strconv"
	"strings"
	"unicode/utf16"
	"unicode/utf8"
)

var (
	jsonNumberRe        = regexp.MustCompile(`^-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?$`)
	jsonNumberMantissaRe = regexp.MustCompile(`^(-?(?:0|[1-9]\d*)(?:\.\d+)?)[eE][+-]?$`)
)

// RepairJSON repairs malformed JSON string literals by escaping unescaped control characters
// inside strings and doubling backslashes before invalid escape characters.
func RepairJSON(raw string) string {
	runes := []rune(raw)
	var out strings.Builder
	out.Grow(len(raw))

	inString := false
	for i := 0; i < len(runes); {
		ch := runes[i]
		if !inString {
			out.WriteRune(ch)
			if ch == '"' {
				inString = true
			}
			i++
			continue
		}

		if ch == '"' {
			out.WriteRune(ch)
			inString = false
			i++
			continue
		}

		if ch == '\\' {
			if i+1 >= len(runes) {
				out.WriteString(`\\`)
				i++
				continue
			}
			next := runes[i+1]
			if next == 'u' && i+5 < len(runes) &&
				isHexRune(runes[i+2]) && isHexRune(runes[i+3]) &&
				isHexRune(runes[i+4]) && isHexRune(runes[i+5]) {
				out.WriteString(`\u`)
				out.WriteRune(runes[i+2])
				out.WriteRune(runes[i+3])
				out.WriteRune(runes[i+4])
				out.WriteRune(runes[i+5])
				i += 6
				continue
			}
			if isValidJSONEscape(next) {
				out.WriteRune('\\')
				out.WriteRune(next)
				i += 2
				continue
			}
			out.WriteString(`\\`)
			i++
			continue
		}

		if ch >= 0 && ch <= 0x1F {
			out.WriteString(escapeJSONControlChar(ch))
		} else {
			out.WriteRune(ch)
		}
		i++
	}
	return out.String()
}

func isValidJSONEscape(ch rune) bool {
	switch ch {
	case '"', '\\', '/', 'b', 'f', 'n', 'r', 't':
		return true
	default:
		return false
	}
}

func isHexRune(ch rune) bool {
	return (ch >= '0' && ch <= '9') || (ch >= 'a' && ch <= 'f') || (ch >= 'A' && ch <= 'F')
}

func escapeJSONControlChar(ch rune) string {
	switch ch {
	case '\b':
		return `\b`
	case '\f':
		return `\f`
	case '\n':
		return `\n`
	case '\r':
		return `\r`
	case '\t':
		return `\t`
	default:
		return fmt.Sprintf(`\u%04x`, ch)
	}
}

// ParseToolCallArguments strictly parses finished tool-call arguments as a JSON object,
// applying string literal repair as fallback. Empty input returns an empty object and nil error.
func ParseToolCallArguments(raw string) (map[string]any, error) {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return map[string]any{}, nil
	}

	var val any
	origErr := json.Unmarshal([]byte(trimmed), &val)
	if origErr != nil {
		repaired := RepairJSON(trimmed)
		if repaired != trimmed {
			if err := json.Unmarshal([]byte(repaired), &val); err == nil {
				origErr = nil
			}
		}
	}
	if origErr != nil {
		return nil, fmt.Errorf("%v\n\nReceived arguments:\n%s", origErr, raw)
	}

	obj, ok := val.(map[string]any)
	if !ok {
		return nil, fmt.Errorf("tool arguments must be a JSON object\n\nReceived arguments:\n%s", raw)
	}
	if obj == nil {
		obj = map[string]any{}
	}
	return obj, nil
}

// ParseStreamingJSON incrementally repairs and parses potentially incomplete JSON during
// streaming, always returning a non-nil map[string]any without panicking.
func ParseStreamingJSON(raw string) map[string]any {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return map[string]any{}
	}

	// Fast path: already complete JSON object.
	var direct any
	if err := json.Unmarshal([]byte(trimmed), &direct); err == nil {
		if obj, ok := direct.(map[string]any); ok && obj != nil {
			return obj
		}
		return map[string]any{}
	}
	if repaired := RepairJSON(trimmed); repaired != trimmed {
		if err := json.Unmarshal([]byte(repaired), &direct); err == nil {
			if obj, ok := direct.(map[string]any); ok && obj != nil {
				return obj
			}
			return map[string]any{}
		}
	}

	p := &streamingJSONParser{}
	p.append(trimmed)
	val := p.snapshot()
	if obj, ok := val.(map[string]any); ok && obj != nil {
		return obj
	}
	return map[string]any{}
}

// --- Incremental tolerant streaming JSON parser ---

type sjSlotKind int

const (
	sjSlotNone sjSlotKind = iota
	sjSlotRoot
	sjSlotMember
	sjSlotElement
)

type sjSlot struct {
	kind  sjSlotKind
	key   string
	index int
}

type sjPhase int

const (
	sjPhaseKey sjPhase = iota
	sjPhaseColon
	sjPhaseValue
	sjPhaseComma
)

type sjFrame struct {
	isArray bool
	obj     map[string]any
	arr     []any
	slot    sjSlot
	key     string
	hasKey  bool
	phase   sjPhase
}

type sjOpenString struct {
	isKey         bool
	slot          sjSlot
	text          strings.Builder
	escape        strings.Builder
	hasPendingHi  bool
	pendingHi     uint16
}

type streamingJSONParser struct {
	root       any
	hasRoot    bool
	done       bool
	stack      []*sjFrame
	openStr    *sjOpenString
	scalar     strings.Builder
	scalarSlot sjSlot
}

func (p *streamingJSONParser) append(text string) {
	i := 0
	for i < len(text) && !p.done {
		if p.openStr != nil {
			i = p.readString(text, i)
		} else if p.scalar.Len() > 0 {
			i = p.readScalar(text, i)
		} else {
			r, size := utf8.DecodeRuneInString(text[i:])
			if size == 0 {
				break
			}
			i += size
			p.structural(r)
		}
	}
}

func (p *streamingJSONParser) readString(text string, start int) int {
	runStart := start
	for i := start; i < len(text); {
		r, size := utf8.DecodeRuneInString(text[i:])
		if size == 0 {
			break
		}
		if p.openStr.escape.Len() > 0 {
			if p.continueEscape(r) {
				i += size
				runStart = i
				continue
			}
			runStart = i
		}
		if r == '"' {
			if i > runStart {
				p.appendStringRun(text[runStart:i])
			}
			p.endString()
			return i + size
		}
		if r == '\\' {
			if i > runStart {
				p.appendStringRun(text[runStart:i])
			}
			p.openStr.escape.WriteByte('\\')
			i += size
			runStart = i
			continue
		}
		i += size
	}
	if len(text) > runStart {
		p.appendStringRun(text[runStart:])
	}
	return len(text)
}

func (p *streamingJSONParser) flushPendingSurrogate() {
	if p.openStr != nil && p.openStr.hasPendingHi {
		p.openStr.hasPendingHi = false
		p.appendDecoded("\uFFFD")
	}
}

func (p *streamingJSONParser) continueEscape(ch rune) bool {
	esc := p.openStr.escape.String()
	if esc == `\` {
		if decoded, ok := simpleJSONEscape(ch); ok {
			p.openStr.escape.Reset()
			p.flushPendingSurrogate()
			p.appendDecoded(string(decoded))
			return true
		}
		if ch == 'u' {
			p.openStr.escape.WriteByte('u')
			return true
		}
		p.openStr.escape.Reset()
		p.flushPendingSurrogate()
		p.appendDecoded(`\`)
		return false
	}

	if isHexRune(ch) {
		p.openStr.escape.WriteRune(ch)
		if p.openStr.escape.Len() < 6 {
			return true
		}
		hexStr := p.openStr.escape.String()[2:6]
		p.openStr.escape.Reset()
		code64, err := strconv.ParseUint(hexStr, 16, 16)
		if err != nil {
			p.flushPendingSurrogate()
			return true
		}
		code := uint16(code64)
		hasHi := p.openStr.hasPendingHi
		hi := p.openStr.pendingHi
		p.openStr.hasPendingHi = false

		switch {
		case hasHi && code >= 0xDC00 && code <= 0xDFFF:
			r := utf16.DecodeRune(rune(hi), rune(code))
			p.appendDecoded(string(r))
		case hasHi && code >= 0xD800 && code <= 0xDBFF:
			p.appendDecoded("\uFFFD")
			p.openStr.hasPendingHi = true
			p.openStr.pendingHi = code
		case hasHi:
			p.appendDecoded("\uFFFD")
			p.appendDecoded(string(rune(code)))
		case code >= 0xD800 && code <= 0xDBFF:
			p.openStr.hasPendingHi = true
			p.openStr.pendingHi = code
		case code >= 0xDC00 && code <= 0xDFFF:
			p.appendDecoded("\uFFFD")
		default:
			p.appendDecoded(string(rune(code)))
		}
		return true
	}

	literal := p.openStr.escape.String()
	p.openStr.escape.Reset()
	p.flushPendingSurrogate()
	p.appendDecoded(literal)
	return false
}

func simpleJSONEscape(ch rune) (rune, bool) {
	switch ch {
	case '"':
		return '"', true
	case '\\':
		return '\\', true
	case '/':
		return '/', true
	case 'b':
		return '\b', true
	case 'f':
		return '\f', true
	case 'n':
		return '\n', true
	case 'r':
		return '\r', true
	case 't':
		return '\t', true
	default:
		return 0, false
	}
}

func (p *streamingJSONParser) appendStringRun(s string) {
	p.flushPendingSurrogate()
	p.appendDecoded(s)
}

func (p *streamingJSONParser) appendDecoded(s string) {
	p.openStr.text.WriteString(s)
	if p.openStr.isKey {
		return
	}
	cur := p.openStr.text.String()
	p.place(p.openStr.slot, cur)
}

func (p *streamingJSONParser) endString() {
	p.flushPendingSurrogate()
	open := p.openStr
	p.openStr = nil
	if open.isKey {
		if len(p.stack) > 0 {
			top := p.stack[len(p.stack)-1]
			top.key = open.text.String()
			top.hasKey = true
			top.phase = sjPhaseColon
		}
		return
	}
	p.valueEnded()
}

func (p *streamingJSONParser) readScalar(text string, start int) int {
	end := start
	for i := start; i < len(text); {
		r, size := utf8.DecodeRuneInString(text[i:])
		if size == 0 || isJSONDelimiter(r) {
			break
		}
		end = i + size
		i += size
	}
	if end > start {
		p.scalar.WriteString(text[start:end])
	}
	if end < len(text) {
		p.endScalar()
	}
	return end
}

func (p *streamingJSONParser) endScalar() {
	token := p.scalar.String()
	slot := p.scalarSlot
	p.scalar.Reset()
	p.scalarSlot = sjSlot{}
	if val, ok := parseScalarValue(token); ok {
		p.place(slot, val)
	}
	p.valueEnded()
}

func (p *streamingJSONParser) structural(ch rune) {
	switch ch {
	case ' ', '\t', '\n', '\r':
	case '"':
		p.startString()
	case '{':
		p.openContainer(false)
	case '[':
		p.openContainer(true)
	case '}', ']':
		p.closeContainer()
	case ':':
		if len(p.stack) > 0 {
			top := p.stack[len(p.stack)-1]
			if !top.isArray && top.phase == sjPhaseColon {
				top.phase = sjPhaseValue
			}
		}
	case ',':
		if len(p.stack) > 0 {
			top := p.stack[len(p.stack)-1]
			if top.isArray {
				top.phase = sjPhaseValue
			} else {
				top.phase = sjPhaseKey
			}
		}
	default:
		p.scalar.Reset()
		p.scalar.WriteRune(ch)
		p.scalarSlot = p.valueSlot()
	}
}

func (p *streamingJSONParser) valueSlot() sjSlot {
	if len(p.stack) == 0 {
		if !p.hasRoot {
			return sjSlot{kind: sjSlotRoot}
		}
		return sjSlot{}
	}
	top := p.stack[len(p.stack)-1]
	if top.isArray {
		return sjSlot{kind: sjSlotElement, index: len(top.arr)}
	}
	if (top.phase == sjPhaseValue || top.phase == sjPhaseColon) && top.hasKey {
		return sjSlot{kind: sjSlotMember, key: top.key}
	}
	return sjSlot{}
}

func (p *streamingJSONParser) startString() {
	if len(p.stack) > 0 {
		top := p.stack[len(p.stack)-1]
		if !top.isArray && (top.phase == sjPhaseKey || top.phase == sjPhaseComma) {
			p.openStr = &sjOpenString{isKey: true}
			return
		}
	}
	slot := p.valueSlot()
	p.place(slot, "")
	p.openStr = &sjOpenString{isKey: false, slot: slot}
}

func (p *streamingJSONParser) openContainer(isArray bool) {
	slot := p.valueSlot()
	var frame *sjFrame
	if isArray {
		arr := []any{}
		p.place(slot, arr)
		frame = &sjFrame{isArray: true, arr: arr, slot: slot, phase: sjPhaseValue}
	} else {
		obj := map[string]any{}
		p.place(slot, obj)
		frame = &sjFrame{isArray: false, obj: obj, slot: slot, phase: sjPhaseKey}
	}
	p.stack = append(p.stack, frame)
}

func (p *streamingJSONParser) closeContainer() {
	if len(p.stack) == 0 {
		return
	}
	top := p.stack[len(p.stack)-1]
	p.stack = p.stack[:len(p.stack)-1]
	var finished any
	if top.isArray {
		finished = top.arr
	} else {
		finished = top.obj
	}
	p.place(top.slot, finished)
	p.valueEnded()
}

func (p *streamingJSONParser) valueEnded() {
	if len(p.stack) > 0 {
		p.stack[len(p.stack)-1].phase = sjPhaseComma
	} else if p.hasRoot {
		p.done = true
	}
}

func (p *streamingJSONParser) place(slot sjSlot, val any) {
	switch slot.kind {
	case sjSlotRoot:
		p.root = val
		p.hasRoot = true
	case sjSlotElement:
		if len(p.stack) == 0 {
			return
		}
		top := p.stack[len(p.stack)-1]
		if !top.isArray {
			return
		}
		if slot.index == len(top.arr) {
			top.arr = append(top.arr, val)
		} else if slot.index >= 0 && slot.index < len(top.arr) {
			top.arr[slot.index] = val
		}
	case sjSlotMember:
		if len(p.stack) == 0 {
			return
		}
		top := p.stack[len(p.stack)-1]
		if top.isArray {
			return
		}
		top.obj[slot.key] = val
	}
}

func (p *streamingJSONParser) snapshot() any {
	// Resolve pending scalar if any.
	var pendingVal any
	hasPending := false
	if p.scalar.Len() > 0 && p.scalar.Len() <= 64 && p.scalarSlot.kind != sjSlotNone {
		if v, ok := parsePendingScalarValue(p.scalar.String()); ok {
			pendingVal = v
			hasPending = true
		}
	}

	if len(p.stack) == 0 {
		if hasPending && p.scalarSlot.kind == sjSlotRoot {
			return pendingVal
		}
		return p.root
	}

	var child any
	var childSlot sjSlot
	for depth := len(p.stack) - 1; depth >= 0; depth-- {
		frame := p.stack[depth]
		var copyVal any
		if frame.isArray {
			arrCopy := make([]any, len(frame.arr))
			copy(arrCopy, frame.arr)
			copyVal = arrCopy
		} else {
			objCopy := make(map[string]any, len(frame.obj))
			for k, v := range frame.obj {
				objCopy[k] = v
			}
			copyVal = objCopy
		}
		if depth == len(p.stack)-1 && hasPending {
			copyVal = applySlot(copyVal, p.scalarSlot, pendingVal)
		}
		if childSlot.kind != sjSlotNone {
			copyVal = applySlot(copyVal, childSlot, child)
		}
		child = copyVal
		childSlot = frame.slot
	}

	if childSlot.kind == sjSlotRoot {
		return child
	}
	return p.root
}

func applySlot(container any, slot sjSlot, val any) any {
	switch slot.kind {
	case sjSlotElement:
		if arr, ok := container.([]any); ok {
			if slot.index == len(arr) {
				return append(arr, val)
			}
			if slot.index >= 0 && slot.index < len(arr) {
				arr[slot.index] = val
			}
			return arr
		}
	case sjSlotMember:
		if obj, ok := container.(map[string]any); ok {
			obj[slot.key] = val
			return obj
		}
	}
	return container
}

func isJSONDelimiter(ch rune) bool {
	switch ch {
	case ' ', '\t', '\n', '\r', ',', ':', '{', '}', '[', ']', '"':
		return true
	default:
		return false
	}
}

func parseJSONNumber(tok string) (any, bool) {
	f, err := strconv.ParseFloat(tok, 64)
	if err != nil || math.IsNaN(f) || math.IsInf(f, 0) {
		return nil, false
	}
	return f, true
}

func parseScalarValue(tok string) (any, bool) {
	switch tok {
	case "true":
		return true, true
	case "false":
		return false, true
	case "null":
		return nil, true
	}
	if jsonNumberRe.MatchString(tok) {
		return parseJSONNumber(tok)
	}
	return nil, false
}

func parsePendingScalarValue(tok string) (any, bool) {
	if strings.HasPrefix("true", tok) {
		return true, true
	}
	if strings.HasPrefix("false", tok) {
		return false, true
	}
	if strings.HasPrefix("null", tok) {
		return nil, true
	}
	if jsonNumberRe.MatchString(tok) {
		return parseJSONNumber(tok)
	}
	if m := jsonNumberMantissaRe.FindStringSubmatch(tok); len(m) == 2 {
		return parseJSONNumber(m[1])
	}
	return nil, false
}
