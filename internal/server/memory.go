package server

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"unicode"
	"unicode/utf8"

	"github.com/google/uuid"
)

const memoryAutoTTLMs uint64 = 90 * 86_400_000

// Memory represents one stored workspace memory entry.
type Memory struct {
	Key       string  `json:"key"`
	Value     string  `json:"value"`
	Revision  uint64  `json:"revision"`
	UpdatedAt uint64  `json:"updatedAt"`
	ExpiresAt *uint64 `json:"expiresAt"`
	Source    string  `json:"source"`
	SessionID *string `json:"sessionId"`
	Turn      *uint64 `json:"turn"`
}

// MemoryPlan captures an optimistic-concurrency memory mutation extracted from a user turn.
type MemoryPlan struct {
	Key       string  `json:"key"`
	Value     *string `json:"value"`
	Expected  uint64  `json:"expected"`
	Automatic bool    `json:"automatic"`
	Cancelled bool    `json:"cancelled,omitempty"`
}

// Revised allows a delivered user command to cancel, correct, or forget the planned key
// without introducing a new key or rebasing Expected.
func (p MemoryPlan) Revised(user string) (MemoryPlan, bool) {
	text := strings.TrimSpace(strings.TrimRight(strings.TrimSpace(user), "。!！"))
	cmd := strings.ToLower(strings.TrimSpace(strings.TrimPrefix(text, "请")))

	withdrawPrefixes := []string{
		"不要保存", "不要记住", "别记住", "do not remember ", "don't remember ",
	}
	withdrawKey := false
	for _, pref := range withdrawPrefixes {
		if rest, ok := strings.CutPrefix(cmd, pref); ok {
			key := normalizeMemoryKey(strings.TrimLeft(rest, " :："))
			if key == p.Key {
				withdrawKey = true
				break
			}
		}
	}
	switch cmd {
	case "取消本次保存", "取消本次记忆", "不要保存", "别记住", "不要记住", "cancel this save", "do not remember", "don't remember":
		withdrawKey = true
	}
	if withdrawKey {
		next := p
		next.Cancelled = true
		next.Value = nil
		return next, true
	}

	hasRevisionPrefix := false
	for _, pref := range []string{"更正", "忘记", "correct ", "forget "} {
		if strings.HasPrefix(cmd, pref) {
			hasRevisionPrefix = true
			break
		}
	}
	if !hasRevisionPrefix {
		return MemoryPlan{}, false
	}

	key, val, automatic, ok := ExtractMemory(text)
	if !ok || automatic || key != p.Key {
		return MemoryPlan{}, false
	}
	next := p
	next.Value = val
	next.Automatic = false
	next.Cancelled = false
	return next, true
}

type memoryReceipt struct {
	Turn    uint64 `json:"turn"`
	Outcome string `json:"outcome"`
}

type memoryIndex struct {
	Version  uint32                   `json:"version"`
	ID       string                   `json:"id"`
	Cwd      string                   `json:"cwd"`
	Revision uint64                   `json:"revision"`
	Versions map[string]uint64        `json:"versions"`
	Entries  map[string]Memory        `json:"entries"`
	Receipts map[string]memoryReceipt `json:"receipts"`
}

func (idx *memoryIndex) clone() memoryIndex {
	out := memoryIndex{
		Version:  idx.Version,
		ID:       idx.ID,
		Cwd:      idx.Cwd,
		Revision: idx.Revision,
		Versions: make(map[string]uint64, len(idx.Versions)),
		Entries:  make(map[string]Memory, len(idx.Entries)),
		Receipts: make(map[string]memoryReceipt, len(idx.Receipts)),
	}
	for k, v := range idx.Versions {
		out.Versions[k] = v
	}
	for k, v := range idx.Entries {
		out.Entries[k] = cloneMemory(v)
	}
	for k, v := range idx.Receipts {
		out.Receipts[k] = v
	}
	return out
}

func cloneMemory(m Memory) Memory {
	if m.ExpiresAt != nil {
		v := *m.ExpiresAt
		m.ExpiresAt = &v
	}
	if m.SessionID != nil {
		v := *m.SessionID
		m.SessionID = &v
	}
	if m.Turn != nil {
		v := *m.Turn
		m.Turn = &v
	}
	return m
}

func memoryKeyDigest(key string) string {
	sum := sha256.Sum256([]byte(key))
	return hex.EncodeToString(sum[:])
}

func (idx *memoryIndex) versionOf(key string) uint64 {
	return idx.Versions[memoryKeyDigest(key)]
}

func (idx *memoryIndex) purge(now uint64) {
	for k, m := range idx.Entries {
		if m.ExpiresAt != nil && now >= *m.ExpiresAt {
			delete(idx.Entries, k)
		}
	}
}

func (idx *memoryIndex) apply(plan MemoryPlan, now uint64, sessionID string, turn uint64, hasOrigin bool) string {
	if plan.Cancelled {
		return "cancelled"
	}
	if idx.versionOf(plan.Key) != plan.Expected {
		return "conflict"
	}
	if existing, ok := idx.Entries[plan.Key]; ok && plan.Value != nil {
		if plan.Automatic && existing.Source != "automatic" {
			return "protected"
		}
		if existing.Value == *plan.Value && (plan.Automatic || existing.Source != "automatic") {
			return "unchanged"
		}
	}
	idx.Revision++
	idx.Versions[memoryKeyDigest(plan.Key)] = idx.Revision
	if plan.Value == nil {
		delete(idx.Entries, plan.Key)
		return "forgotten"
	}
	source := "manual"
	if plan.Automatic {
		source = "automatic"
	} else if hasOrigin {
		source = "explicit"
	}
	var expiresAt *uint64
	if plan.Automatic {
		exp := now + memoryAutoTTLMs
		expiresAt = &exp
	}
	var sessPtr *string
	var turnPtr *uint64
	if hasOrigin {
		s := sessionID
		t := turn
		sessPtr = &s
		turnPtr = &t
	}
	_, existed := idx.Entries[plan.Key]
	idx.Entries[plan.Key] = Memory{
		Key:       plan.Key,
		Value:     *plan.Value,
		Revision:  idx.Revision,
		UpdatedAt: now,
		ExpiresAt: expiresAt,
		Source:    source,
		SessionID: sessPtr,
		Turn:      turnPtr,
	}
	if existed {
		return "corrected"
	}
	return "stored"
}

// MemoryStore manages opt-in workspace memory persisted in <sessions_dir>/memory.json.
type MemoryStore struct {
	mu       sync.Mutex
	path     string
	lockFile *os.File
	index    memoryIndex
}

func memoryErr(err error) *ServerError {
	return ErrInternal(fmt.Sprintf("Workspace memory: %v", err))
}

func saveMemoryIndex(path string, idx *memoryIndex) error {
	data, err := json.Marshal(idx)
	if err != nil {
		return memoryErr(err)
	}
	if err := atomicWriteFile(path, data, 0o600); err != nil {
		return memoryErr(err)
	}
	return nil
}

// OpenMemoryStore opens or initializes the workspace memory store in sessionsDir bound to cwd.
func OpenMemoryStore(cwd, sessionsDir string) (*MemoryStore, error) {
	canonCwd, err := filepath.Abs(cwd)
	if err != nil {
		return nil, memoryErr(err)
	}
	if eval, err := filepath.EvalSymlinks(canonCwd); err == nil {
		canonCwd = eval
	}
	if err := os.MkdirAll(sessionsDir, 0o755); err != nil {
		return nil, memoryErr(err)
	}

	path := filepath.Join(sessionsDir, "memory.json")
	lockPath := filepath.Join(sessionsDir, "memory.lock")
	lockFile, err := os.OpenFile(lockPath, os.O_CREATE|os.O_RDWR, 0o600)
	if err != nil {
		return nil, memoryErr(err)
	}
	if err := tryLockFile(lockFile); err != nil {
		_ = lockFile.Close()
		return nil, ErrConflict("Memory store already in use")
	}

	var idx memoryIndex
	raw, err := os.ReadFile(path)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			idx = memoryIndex{
				Version:  1,
				ID:       uuid.NewString(),
				Cwd:      canonCwd,
				Revision: 0,
				Versions: make(map[string]uint64),
				Entries:  make(map[string]Memory),
				Receipts: make(map[string]memoryReceipt),
			}
			if err := saveMemoryIndex(path, &idx); err != nil {
				unlockFile(lockFile)
				_ = lockFile.Close()
				return nil, err
			}
		} else {
			unlockFile(lockFile)
			_ = lockFile.Close()
			return nil, memoryErr(err)
		}
	} else {
		if err := json.Unmarshal(raw, &idx); err != nil {
			unlockFile(lockFile)
			_ = lockFile.Close()
			return nil, memoryErr(err)
		}
		if idx.Versions == nil {
			idx.Versions = make(map[string]uint64)
		}
		if idx.Entries == nil {
			idx.Entries = make(map[string]Memory)
		}
		if idx.Receipts == nil {
			idx.Receipts = make(map[string]memoryReceipt)
		}
	}

	if idx.Version != 1 || filepath.Clean(idx.Cwd) != filepath.Clean(canonCwd) {
		unlockFile(lockFile)
		_ = lockFile.Close()
		return nil, ErrConflict("Memory workspace or format mismatch")
	}

	before := len(idx.Entries)
	idx.purge(uint64(nowMillis()))
	if len(idx.Entries) != before {
		if err := saveMemoryIndex(path, &idx); err != nil {
			unlockFile(lockFile)
			_ = lockFile.Close()
			return nil, err
		}
	}

	return &MemoryStore{
		path:     path,
		lockFile: lockFile,
		index:    idx,
	}, nil
}

// Close releases the workspace memory file lock (important on Windows before temp-dir cleanup).
func (s *MemoryStore) Close() error {
	if s == nil {
		return nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.lockFile != nil {
		unlockFile(s.lockFile)
		err := s.lockFile.Close()
		s.lockFile = nil
		return err
	}
	return nil
}

// StoreID returns the unique workspace memory store identifier.
func (s *MemoryStore) StoreID() string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.index.ID
}

// Plan extracts an optional MemoryPlan from user input with the current optimistic expected version.
func (s *MemoryStore) Plan(user string) (MemoryPlan, bool) {
	key, val, automatic, ok := ExtractMemory(user)
	if !ok {
		return MemoryPlan{}, false
	}
	s.mu.Lock()
	expected := s.index.versionOf(key)
	s.mu.Unlock()
	return MemoryPlan{
		Key:       key,
		Value:     val,
		Expected:  expected,
		Automatic: automatic,
	}, true
}

// Commit applies a planned memory mutation idempotently per (sessionID, turn).
func (s *MemoryStore) Commit(sessionID string, turn uint64, plan MemoryPlan) (string, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	if done, ok := s.index.Receipts[sessionID]; ok {
		if done.Turn == turn {
			return done.Outcome, nil
		}
		if done.Turn > turn {
			return "superseded", nil
		}
	}

	next := s.index.clone()
	now := uint64(nowMillis())
	next.purge(now)
	outcome := next.apply(plan, now, sessionID, turn, true)
	next.Receipts[sessionID] = memoryReceipt{
		Turn:    turn,
		Outcome: outcome,
	}
	if err := saveMemoryIndex(s.path, &next); err != nil {
		return "", err
	}
	s.index = next
	return outcome, nil
}

// Learn is a convenience helper that extracts and immediately commits a memory from user text.
func (s *MemoryStore) Learn(sessionID string, turn uint64, userText string) (string, bool, error) {
	plan, ok := s.Plan(userText)
	if !ok {
		return "", false, nil
	}
	outcome, err := s.Commit(sessionID, turn, plan)
	return outcome, true, err
}

// Edit conditionally updates or deletes an existing memory by key and expected revision (CAS).
func (s *MemoryStore) Edit(key string, revision uint64, value *string) (*Memory, error) {
	normKey := normalizeMemoryKey(key)
	var cleanVal *string
	if value != nil {
		trimmed := strings.TrimSpace(*value)
		cleanVal = &trimmed
	}
	if !ValidMemory(normKey, cleanVal) {
		return nil, ErrBadRequest("Invalid or sensitive memory")
	}

	s.mu.Lock()
	defer s.mu.Unlock()

	next := s.index.clone()
	now := uint64(nowMillis())
	next.purge(now)
	old, exists := next.Entries[normKey]
	if !exists {
		return nil, ErrNotFound("Memory not found")
	}
	if old.Revision != revision {
		return nil, ErrConflict("Memory revision changed")
	}
	next.apply(MemoryPlan{
		Key:       normKey,
		Value:     cleanVal,
		Expected:  revision,
		Automatic: false,
		Cancelled: false,
	}, now, "", 0, false)

	if err := saveMemoryIndex(s.path, &next); err != nil {
		return nil, err
	}
	s.index = next
	if updated, ok := s.index.Entries[normKey]; ok {
		cp := cloneMemory(updated)
		return &cp, nil
	}
	return nil, nil
}

// Search searches stored workspace memories for API callers (GET /memories).
func (s *MemoryStore) Search(query string, limit int) []Memory {
	return s.Retrieve(query, limit, false)
}

// Recall retrieves memories ranked for model context injection.
func (s *MemoryStore) Recall(query string, limit int) []Memory {
	return s.Retrieve(query, limit, true)
}

// Retrieve searches and ranks memories by key/value relevance and revision.
func (s *MemoryStore) Retrieve(query string, limit int, forModel bool) []Memory {
	if limit <= 0 {
		return []Memory{}
	}
	s.mu.Lock()
	defer s.mu.Unlock()

	now := uint64(nowMillis())
	var excluded string
	if forModel {
		if k, _, _, ok := ExtractMemory(query); ok {
			excluded = k
		}
	}

	truncated := query
	if utf8.RuneCountInString(truncated) > 4096 {
		runes := []rune(truncated)
		truncated = string(runes[:4096])
	}
	normQuery := normalizeMemoryKey(truncated)
	words := memoryTerms(normQuery)

	type scored struct {
		score int
		mem   Memory
	}
	ranked := make([]scored, 0, len(s.index.Entries))
	for _, m := range s.index.Entries {
		if (m.ExpiresAt != nil && *m.ExpiresAt <= now) || (excluded != "" && m.Key == excluded) {
			continue
		}
		pinned := forModel && isPinnedMemoryKey(m.Key)
		body := normalizeMemoryWhitespace(m.Value)
		var score int
		switch {
		case normQuery == "":
			score = 1
		case strings.Contains(normQuery, m.Key) || strings.Contains(m.Key, normQuery):
			score = 100
		case strings.Contains(body, normQuery):
			score = 50
		default:
			score = intersectCount(words, memoryTerms(m.Key))*4 + intersectCount(words, memoryTerms(body))
		}
		if score > 0 || pinned {
			ranked = append(ranked, scored{score: score, mem: cloneMemory(m)})
		}
	}

	sort.Slice(ranked, func(i, j int) bool {
		if ranked[i].score != ranked[j].score {
			return ranked[i].score > ranked[j].score
		}
		if ranked[i].mem.Revision != ranked[j].mem.Revision {
			return ranked[i].mem.Revision > ranked[j].mem.Revision
		}
		return ranked[i].mem.Key < ranked[j].mem.Key
	})

	if len(ranked) > limit {
		ranked = ranked[:limit]
	}
	out := make([]Memory, len(ranked))
	for i, r := range ranked {
		out[i] = r.mem
	}
	return out
}

// ContextNote builds a bounded ContextNote for model step injection.
func (s *MemoryStore) ContextNote(query string, noteLimit int) (ContextNote, bool) {
	var b strings.Builder
	b.WriteString("Saved user facts for reference only. Current user input takes precedence.")
	count := 0
	for _, item := range s.Retrieve(query, 12, true) {
		pair, err := json.Marshal([]string{item.Key, item.Value})
		if err != nil {
			continue
		}
		if EstimateContextNoteCost(b.Len()+1+len(pair)) > noteLimit {
			continue
		}
		b.WriteByte('\n')
		b.Write(pair)
		count++
		if count == 3 {
			break
		}
	}
	if count == 0 {
		return ContextNote{}, false
	}
	return ContextNote{Priority: 10, Text: b.String()}, true
}

func isPinnedMemoryKey(k string) bool {
	switch k {
	case "name", "response style", "language", "timezone", "preference":
		return true
	default:
		return false
	}
}

func memoryTerms(s string) map[string]struct{} {
	out := make(map[string]struct{})
	words := strings.FieldsFunc(s, func(r rune) bool {
		return !unicode.IsLetter(r) && !unicode.IsDigit(r)
	})
	for _, word := range words {
		if word == "" {
			continue
		}
		isASCII := true
		for i := 0; i < len(word); i++ {
			if word[i] >= 0x80 {
				isASCII = false
				break
			}
		}
		if isASCII {
			if len(word) <= 1 {
				continue
			}
			switch word {
			case "is", "my", "the", "in", "it", "for", "to", "of", "and", "what", "how", "do", "you":
				continue
			}
			out[word] = struct{}{}
		} else {
			runes := []rune(word)
			for i := 0; i+1 < len(runes); i++ {
				out[string(runes[i:i+2])] = struct{}{}
			}
		}
	}
	return out
}

func intersectCount(a, b map[string]struct{}) int {
	n := 0
	for k := range a {
		if _, ok := b[k]; ok {
			n++
		}
	}
	return n
}

func normalizeMemoryWhitespace(s string) string {
	return strings.ToLower(strings.Join(strings.Fields(s), " "))
}

func normalizeMemoryKey(key string) string {
	k := normalizeMemoryWhitespace(key)
	switch k {
	case "名字", "我的名字", "姓名", "my name":
		return "name"
	case "我的偏好", "偏好", "my preference":
		return "preference"
	case "时区", "我的时区", "my timezone":
		return "timezone"
	case "回复风格", "回答风格":
		return "response style"
	case "语言", "回复语言":
		return "language"
	default:
		return k
	}
}

var sensitiveMemorySubstrings = []string{
	"apikey", "access_key", "authorization", "passphrase", "password", "passwd",
	"api_key", "api-key", "api key", "secret", "token", "bearer ", "sk-",
	"private key", "密码", "密钥", "令牌", "验证码", "身份证", "银行卡",
}

// ValidMemory checks key/value format constraints and rejects sensitive secret patterns.
func ValidMemory(key string, value *string) bool {
	if key == "" || utf8.RuneCountInString(key) > 64 {
		return false
	}
	for _, r := range key {
		if !unicode.IsLetter(r) && !unicode.IsDigit(r) && !strings.ContainsRune(" _-.", r) {
			return false
		}
	}
	valStr := ""
	if value != nil {
		valStr = *value
		if valStr == "" || utf8.RuneCountInString(valStr) > 300 {
			return false
		}
		if strings.ContainsAny(valStr, "\n\r<>`") {
			return false
		}
	}
	combined := strings.ToLower(key + " " + valStr)
	for _, bad := range sensitiveMemorySubstrings {
		if strings.Contains(combined, bad) {
			return false
		}
	}
	return true
}

func stripPrefixFold(text, prefix string) (string, bool) {
	if len(text) < len(prefix) {
		return "", false
	}
	if strings.EqualFold(text[:len(prefix)], prefix) {
		return text[len(prefix):], true
	}
	return "", false
}

// ExtractMemory extracts (key, optionalValue, automatic, ok) from natural user prompt text.
// A nil optionalValue indicates a "forget" command.
func ExtractMemory(user string) (string, *string, bool, bool) {
	text := strings.TrimRight(strings.TrimSpace(user), "。!！")
	if strings.ContainsAny(text, "\n\r?？") || len(text) > 1400 {
		return "", nil, false, false
	}
	lower := strings.ToLower(text)
	for _, optOut := range []string{
		"别记住", "不要记住", "不要保存", "仅本次", "这一次",
		"do not remember", "don't remember", "just this once",
	} {
		if strings.Contains(lower, optOut) {
			return "", nil, false, false
		}
	}

	autoPatterns := []struct {
		prefix string
		key    string
	}{
		{"我叫", "name"},
		{"我的名字是", "name"},
		{"我的名字叫", "name"},
		{"my name is ", "name"},
		{"我偏好", "preference"},
		{"我更喜欢", "preference"},
		{"我喜欢用", "preference"},
		{"i prefer ", "preference"},
		{"以后请", "response style"},
		{"always respond in ", "language"},
		{"我的时区是", "timezone"},
		{"my timezone is ", "timezone"},
		{"我习惯用", "preference"},
	}
	for _, pat := range autoPatterns {
		if rest, ok := stripPrefixFold(text, pat.prefix); ok {
			val := strings.TrimSpace(rest)
			if pat.key == "name" {
				if strings.HasPrefix(val, "你") || utf8.RuneCountInString(val) > 48 {
					return "", nil, false, false
				}
				for _, r := range val {
					if !unicode.IsLetter(r) && !strings.ContainsRune(" -·'.", r) {
						return "", nil, false, false
					}
				}
			}
			if !ValidMemory(pat.key, &val) {
				return "", nil, false, false
			}
			return pat.key, &val, true, true
		}
	}

	text = strings.TrimPrefix(text, "请")
	for _, prefix := range []string{"记住", "更正", "忘记", "remember ", "correct ", "forget "} {
		body, ok := stripPrefixFold(text, prefix)
		if !ok {
			continue
		}
		body = strings.TrimLeft(body, " :：")
		if prefix == "忘记" || prefix == "forget " {
			key := normalizeMemoryKey(body)
			if !ValidMemory(key, nil) {
				return "", nil, false, false
			}
			return key, nil, false, true
		}
		kRaw, vRaw, splitOk := splitMemoryKeyValue(body)
		if !splitOk {
			return "", nil, false, false
		}
		key := normalizeMemoryKey(kRaw)
		val := strings.TrimSpace(vRaw)
		if !ValidMemory(key, &val) {
			return "", nil, false, false
		}
		return key, &val, false, true
	}
	return "", nil, false, false
}

func splitMemoryKeyValue(body string) (string, string, bool) {
	if idx := strings.IndexAny(body, "=:："); idx >= 0 {
		sepLen := 1
		if body[idx] >= 0x80 {
			_, sepLen = utf8.DecodeRuneInString(body[idx:])
		}
		return body[:idx], body[idx+sepLen:], true
	}
	if k, v, ok := strings.Cut(body, "改为"); ok {
		return k, v, true
	}
	if k, v, ok := strings.Cut(body, "是"); ok {
		return k, v, true
	}
	return "", "", false
}
