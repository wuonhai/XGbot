package bunny

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"strings"
	"sync"
	"time"

	"github.com/wuonhai/XGbot/internal/arena"
	"github.com/wuonhai/XGbot/internal/simdaccel"
	"github.com/wuonhai/XGbot/internal/store"
)

const (
	MaxRunningWorkers      = 20
	DefaultCoalesceMs      = 2000
	MaxWakeupsPerMinute    = 3
	WakeupWindowMs         = 60_000
	MaxSilentReworkRounds  = 2
	SkillCandidatePromoteN = 3
)

var (
	ErrConflict = errors.New("revision conflict")
	ErrNotFound = errors.New("not found")
	ErrBadInput = errors.New("invalid input")
)

// AssignmentStatus tracks a Bunny worker task lifecycle.
// Only StatusRunning occupies one of the 20 concurrent worker slots.
type AssignmentStatus string

const (
	StatusQueued          AssignmentStatus = "queued"
	StatusRunning         AssignmentStatus = "running"
	StatusWaitingApproval AssignmentStatus = "waiting_approval"
	StatusWaitingAnswer   AssignmentStatus = "waiting_answer"
	StatusVerifying       AssignmentStatus = "verifying"
	StatusClaimPending    AssignmentStatus = "claim_pending"
	StatusCompleted       AssignmentStatus = "completed"
	StatusEscalatedL2     AssignmentStatus = "escalated_l2"
	StatusFailed          AssignmentStatus = "failed"
)

// Space represents an Always-On workspace/project with a 7-section OCC Space Brief.
type Space struct {
	ID            string            `json:"id"`
	Slug          string            `json:"slug"`
	Title         string            `json:"title"`
	BriefMarkdown string            `json:"brief_markdown"`
	Sections      map[string]string `json:"sections"`
	Revision      string            `json:"revision"`
	ArchivedChars int               `json:"archived_chars"`
	CreatedMs     int64             `json:"created_ms"`
	UpdatedMs     int64             `json:"updated_ms"`
}

// Assignment links a Bunny background Worker 1:1 with a Timeline Task card.
type Assignment struct {
	ID             string           `json:"id"`
	SpaceID        string           `json:"space_id"`
	TaskID         string           `json:"task_id,omitempty"`
	SessionID      string           `json:"session_id,omitempty"`
	Title          string           `json:"title"`
	Prompt         string           `json:"prompt"`
	Tier           AcceptanceTier   `json:"tier"`
	Status         AssignmentStatus `json:"status"`
	AttentionLevel string           `json:"attention_level"` // L0 | L1 | L2
	StrictClaim    bool             `json:"strict_claim"`
	ClaimRevision  string           `json:"claim_revision,omitempty"`
	ClaimConfirmed bool             `json:"claim_confirmed"`
	ReworkCount    int              `json:"rework_count"`
	Step1Spec      Step1Spec        `json:"step1_spec,omitempty"`
	LastStep1      *Step1Report     `json:"last_step1,omitempty"`
	LastVerdict    *Step2Verdict    `json:"last_verdict,omitempty"`
	FirstParagraph string           `json:"first_paragraph,omitempty"`
	PyramidL2      string           `json:"pyramid_l2,omitempty"`
	Artifacts      []string         `json:"artifacts,omitempty"`
	CreatedMs      int64            `json:"created_ms"`
	UpdatedMs      int64            `json:"updated_ms"`

	waitLink arena.LinkNode // Intrusive FIFO queue node (zero heap allocs).
	inQueue  bool
}

// OutboxItem is a coalesced L1/L2 attention-gated notification pushed to Timeline/UI.
type OutboxItem struct {
	ID             string `json:"id"`
	SpaceID        string `json:"space_id"`
	AssignmentID   string `json:"assignment_id,omitempty"`
	AttentionLevel string `json:"attention_level"` // L0 | L1 | L2
	Title          string `json:"title"`
	Message        string `json:"message"`
	FirstParagraph string `json:"first_paragraph,omitempty"`
	ClaimRevision  string `json:"claim_revision,omitempty"`
	CreatedMs      int64  `json:"created_ms"`
	Acknowledged   bool   `json:"acknowledged"`
}

// SkillCandidate tracks repeated workflows (>=3 occurrences -> SKILL.md candidate).
type SkillCandidate struct {
	ID          string `json:"id"`
	Fingerprint string `json:"fingerprint"`
	Title       string `json:"title"`
	Template    string `json:"template"`
	Count       int    `json:"count"`
	Promoted    bool   `json:"promoted"`
	FilePath    string `json:"file_path,omitempty"`
	UpdatedMs   int64  `json:"updated_ms"`
}

// InboxEvent is a background worker/schedule event waiting in the 2,000 ms coalesce buffer.
type InboxEvent struct {
	Kind         string `json:"kind"`
	SpaceID      string `json:"space_id,omitempty"`
	AssignmentID string `json:"assignment_id,omitempty"`
	Summary      string `json:"summary"`
	CreatedMs    int64  `json:"created_ms"`
}

// BunnyEvent is published over SSE `/bunny/events` to the single-screen web UI.
type BunnyEvent struct {
	Type      string `json:"type"`
	Payload   any    `json:"payload"`
	Timestamp int64  `json:"timestamp"`
}

// OverviewSnapshot is the read-only summary returned by GET /bunny/overview.
type OverviewSnapshot struct {
	ISA              string           `json:"isa"`
	CoalesceMs       int              `json:"coalesce_ms"`
	Spaces           []Space          `json:"spaces"`
	Assignments      []Assignment     `json:"assignments"`
	Ledger           []LedgerEntry    `json:"ledger"`
	Outbox           []OutboxItem     `json:"outbox"`
	SkillCandidates  []SkillCandidate `json:"skill_candidates"`
	RunningSlots     int              `json:"running_slots"`
	MaxRunningSlots  int              `json:"max_running_slots"`
	WaitingHITLCount int              `json:"waiting_hitl_count"`
	QueuedCount      int              `json:"queued_count"`
	PendingCoalesce  int              `json:"pending_coalesce"`
	CoalescedBatches int              `json:"coalesced_batches"`
	WakeupsLastMin   int              `json:"wakeups_last_min"`
	UserBusy         bool             `json:"user_busy"`
	UserTyping       bool             `json:"user_typing"`
	SteeringPreempts int              `json:"steering_preempts"`
	ContextHealth    ContextHealth    `json:"context_health"`
	ArenaStats       ArenaStats       `json:"arena_stats"`
}

// ArenaStats exposes live generational arena slot counts for telemetry/benchmarking.
type ArenaStats struct {
	SpacesLive      int `json:"spaces_live"`
	AssignmentsLive int `json:"assignments_live"`
	LedgerLive      int `json:"ledger_live"`
	CandidatesLive  int `json:"candidates_live"`
}

// WorkerExecutor is an optional callback wired by the server to run real LLM/agent workers.
type WorkerExecutor func(ctx context.Context, a Assignment, constraints string) (output string, artifacts []string, err error)

// Config configures the single-owner BunnyActor.
type Config struct {
	Cwd        string
	BunnyRoot  string
	CoalesceMs int
	Store      *store.LazyStore
	Executor   WorkerExecutor
}

type actorCmd func()

// Actor is the single-owner Goroutine Actor owning all 4 generational Arenas and
// coalescing timers with zero mutex contention on world state.
type Actor struct {
	cfg    Config
	disk   *DiskStore
	cmdCh  chan actorCmd
	stopCh chan struct{}
	doneCh chan struct{}

	// Owned exclusively by the actor goroutine (no mutex needed!):
	spaces         *arena.Arena[Space]
	spaceByID      map[string]arena.SlotID
	assignments    *arena.Arena[Assignment]
	assignByID     map[string]arena.SlotID
	assignByTaskID map[string]arena.SlotID
	waitQueue      arena.IndexList
	ledger         *arena.Arena[LedgerEntry]
	ledgerByID     map[string]arena.SlotID
	candidates     *arena.Arena[SkillCandidate]
	candByFP       map[string]arena.SlotID

	outbox           []OutboxItem
	pendingInbox     []InboxEvent
	wakeupTimestamps []int64
	coalescedBatches int
	steeringPreempts int
	runningSlots     int
	waitingHITLCount int
	userBusy         bool
	userTyping       bool
	seq              uint64
	lastHealth       ContextHealth

	coalesceTimer  *time.Timer
	coalesceActive bool

	// Non-blocking SSE broadcast hub (guarded by tiny RWMutex only for subscriber list).
	subMu sync.RWMutex
	subs  map[chan BunnyEvent]struct{}
}

// NewActor starts a single-owner Always-On BunnyActor goroutine.
func NewActor(cfg Config) *Actor {
	if cfg.CoalesceMs <= 0 {
		cfg.CoalesceMs = DefaultCoalesceMs
	}
	if cfg.BunnyRoot == "" {
		cfg.BunnyRoot = cfg.Cwd + "/.xgbot/bunny"
	}
	a := &Actor{
		cfg:            cfg,
		disk:           NewDiskStore(cfg.BunnyRoot),
		cmdCh:          make(chan actorCmd, 256),
		stopCh:         make(chan struct{}),
		doneCh:         make(chan struct{}),
		spaces:         arena.New[Space](16),
		spaceByID:      make(map[string]arena.SlotID, 16),
		assignments:    arena.New[Assignment](64),
		assignByID:     make(map[string]arena.SlotID, 64),
		assignByTaskID: make(map[string]arena.SlotID, 64),
		waitQueue:      arena.NewIndexList(),
		ledger:         arena.New[LedgerEntry](64),
		ledgerByID:     make(map[string]arena.SlotID, 64),
		candidates:     arena.New[SkillCandidate](32),
		candByFP:       make(map[string]arena.SlotID, 32),
		subs:           make(map[chan BunnyEvent]struct{}),
		lastHealth:     EvaluateContextHealth(nil, DefaultContextWindow),
	}

	// Seed default workspace Space inside the initial state before launching loop.
	a.initDefaultSpace()

	go a.loop()
	return a
}

func (a *Actor) initDefaultSpace() {
	slug := "default"
	now := time.Now().UnixMilli()
	var md string
	if existing, ok := a.disk.ReadBrief(slug); ok && strings.TrimSpace(existing) != "" {
		md = existing
	} else {
		secs := map[string]string{
			"Goal":           "- Maintain Always-On continuity across Timeline Q&A, background Workers, and Workspace tasks.",
			"Constraints":    "- Pure Go 1.28 RC + AVX2 SIMD + WAL SQLite FTS5\n- Enforce 2-step acceptance & <450-char L2 pyramid notifications",
			"Plan":           "- Track active tasks, compact context early at 60%, extract repeated workflows into SKILL.md candidates.",
			"Active Work":    "- Ready for tasks and background assignments.",
			"Decisions":      "- Single-owner Goroutine Actor + generational slice Arena.",
			"Open Questions": "- None",
			"Context":        "- Initialized automatically by Always-On Bunny.",
		}
		md = RenderBrief("XGbot Workspace", secs)
	}
	sp := Space{
		ID:            "default",
		Slug:          slug,
		Title:         "XGbot Workspace",
		BriefMarkdown: md,
		Sections:      ParseBriefSections(md),
		Revision:      BriefRevision(md),
		CreatedMs:     now,
		UpdatedMs:     now,
	}
	slot := a.spaces.Insert(sp)
	a.spaceByID[sp.ID] = slot
}

// Close gracefully terminates the single-owner actor goroutine.
func (a *Actor) Close() {
	select {
	case <-a.stopCh:
	default:
		close(a.stopCh)
	}
	<-a.doneCh
}

// Subscribe registers a non-blocking SSE event channel and returns an unsubscribe function.
func (a *Actor) Subscribe() (<-chan BunnyEvent, func()) {
	ch := make(chan BunnyEvent, 32)
	a.subMu.Lock()
	a.subs[ch] = struct{}{}
	a.subMu.Unlock()
	return ch, func() {
		a.subMu.Lock()
		delete(a.subs, ch)
		a.subMu.Unlock()
	}
}

func (a *Actor) publish(evType string, payload any) {
	ev := BunnyEvent{Type: evType, Payload: payload, Timestamp: time.Now().UnixMilli()}
	a.subMu.RLock()
	for ch := range a.subs {
		select {
		case ch <- ev:
		default:
			// Never block the actor on a slow SSE client.
		}
	}
	a.subMu.RUnlock()
}

func (a *Actor) call(fn func()) {
	done := make(chan struct{})
	select {
	case a.cmdCh <- func() {
		fn()
		close(done)
	}:
		<-done
	case <-a.stopCh:
	}
}

func (a *Actor) loop() {
	defer close(a.doneCh)
	// Lazily stopped timer: 0 CPU wakeups while idle!
	a.coalesceTimer = time.NewTimer(time.Hour)
	if !a.coalesceTimer.Stop() {
		select {
		case <-a.coalesceTimer.C:
		default:
		}
	}
	defer a.coalesceTimer.Stop()

	for {
		select {
		case <-a.stopCh:
			return
		case cmd := <-a.cmdCh:
			cmd()
		case <-a.coalesceTimer.C:
			a.coalesceActive = false
			a.flushCoalescedLocked(false)
		}
	}
}

func (a *Actor) nextID(prefix string) string {
	a.seq++
	return fmt.Sprintf("%s-%d-%d", prefix, time.Now().UnixMilli(), a.seq)
}

func (a *Actor) armCoalesceLocked() {
	if a.coalesceActive {
		return
	}
	a.coalesceActive = true
	a.coalesceTimer.Reset(time.Duration(a.cfg.CoalesceMs) * time.Millisecond)
}

func (a *Actor) pruneWakeupsLocked(nowMs int64) {
	cutoff := nowMs - WakeupWindowMs
	dst := a.wakeupTimestamps[:0]
	for _, ts := range a.wakeupTimestamps {
		if ts >= cutoff {
			dst = append(dst, ts)
		}
	}
	a.wakeupTimestamps = dst
}

func (a *Actor) flushCoalescedLocked(force bool) (flushed int, deferred bool) {
	if len(a.pendingInbox) == 0 {
		return 0, false
	}
	now := time.Now().UnixMilli()
	a.pruneWakeupsLocked(now)

	if !force {
		if a.userBusy || a.userTyping {
			a.armCoalesceLocked()
			return 0, true
		}
		if len(a.wakeupTimestamps) >= MaxWakeupsPerMinute {
			a.armCoalesceLocked()
			return 0, true
		}
	}

	batch := a.pendingInbox
	a.pendingInbox = nil
	a.coalescedBatches++
	a.wakeupTimestamps = append(a.wakeupTimestamps, now)

	var lines []string
	for _, ev := range batch {
		lines = append(lines, fmt.Sprintf("[%s] %s", ev.Kind, ev.Summary))
	}
	summary := strings.Join(lines, "；")
	msg := FormatPyramidL2(
		fmt.Sprintf("批处理聚合更新 (%d 条事件)", len(batch)),
		"L1",
		summary,
		nil,
	)
	item := OutboxItem{
		ID:             a.nextID("out"),
		SpaceID:        "default",
		AttentionLevel: "L1",
		Title:          fmt.Sprintf("聚合批处理 (%d)", len(batch)),
		Message:        msg,
		CreatedMs:      now,
	}
	a.outbox = append(a.outbox, item)
	if len(a.outbox) > 100 {
		a.outbox = a.outbox[len(a.outbox)-100:]
	}
	a.publish("outbox_pushed", item)
	return len(batch), false
}

// Overview returns a full read-only snapshot of Bunny state.
func (a *Actor) Overview() OverviewSnapshot {
	var snap OverviewSnapshot
	a.call(func() {
		now := time.Now().UnixMilli()
		a.pruneWakeupsLocked(now)

		spaces := make([]Space, 0, a.spaces.Len())
		a.spaces.ForEach(func(_ arena.SlotID, sp *Space) bool {
			cp := *sp
			cp.Sections = copyMap(sp.Sections)
			spaces = append(spaces, cp)
			return true
		})

		assigns := make([]Assignment, 0, a.assignments.Len())
		a.assignments.ForEach(func(_ arena.SlotID, as *Assignment) bool {
			assigns = append(assigns, *as)
			return true
		})

		led := make([]LedgerEntry, 0, a.ledger.Len())
		a.ledger.ForEach(func(_ arena.SlotID, e *LedgerEntry) bool {
			led = append(led, *e)
			return true
		})

		cands := make([]SkillCandidate, 0, a.candidates.Len())
		a.candidates.ForEach(func(_ arena.SlotID, c *SkillCandidate) bool {
			cands = append(cands, *c)
			return true
		})

		outbox := make([]OutboxItem, len(a.outbox))
		copy(outbox, a.outbox)

		snap = OverviewSnapshot{
			ISA:              simdaccel.ISAName(),
			CoalesceMs:       a.cfg.CoalesceMs,
			Spaces:           spaces,
			Assignments:      assigns,
			Ledger:           led,
			Outbox:           outbox,
			SkillCandidates:  cands,
			RunningSlots:     a.runningSlots,
			MaxRunningSlots:  MaxRunningWorkers,
			WaitingHITLCount: a.waitingHITLCount,
			QueuedCount:      a.waitQueue.Count,
			PendingCoalesce:  len(a.pendingInbox),
			CoalescedBatches: a.coalescedBatches,
			WakeupsLastMin:   len(a.wakeupTimestamps),
			UserBusy:         a.userBusy,
			UserTyping:       a.userTyping,
			SteeringPreempts: a.steeringPreempts,
			ContextHealth:    a.lastHealth,
			ArenaStats: ArenaStats{
				SpacesLive:      a.spaces.Len(),
				AssignmentsLive: a.assignments.Len(),
				LedgerLive:      a.ledger.Len(),
				CandidatesLive:  a.candidates.Len(),
			},
		}
	})
	return snap
}

// CreateOrGetSpace creates a new Space with a 7-section brief on disk or returns an existing one.
func (a *Actor) CreateOrGetSpace(slug, title, goal string) (Space, error) {
	var out Space
	var retErr error
	a.call(func() {
		s := SanitizeSlug(slug)
		if id, ok := a.spaceByID[s]; ok {
			if existing, ok2 := a.spaces.Get(id); ok2 {
				out = *existing
				out.Sections = copyMap(existing.Sections)
				return
			}
		}
		if strings.TrimSpace(title) == "" {
			title = s
		}
		secs := map[string]string{
			"Goal":           defaultIfEmpty(goal, "- Define clear deliverables for "+title),
			"Constraints":    "- Enforce 2-step acceptance & 70/30 Work-State Ledger",
			"Plan":           "- Break work into verifiable milestones",
			"Active Work":    "- Initialized",
			"Decisions":      "- None yet",
			"Open Questions": "- None",
			"Context":        "- Space created",
		}
		md := RenderBrief(title, secs)
		finalMd, rev, archived, err := a.disk.SaveBrief(s, title, md)
		if err != nil {
			retErr = err
			return
		}
		now := time.Now().UnixMilli()
		sp := Space{
			ID:            s,
			Slug:          s,
			Title:         title,
			BriefMarkdown: finalMd,
			Sections:      ParseBriefSections(finalMd),
			Revision:      rev,
			ArchivedChars: archived,
			CreatedMs:     now,
			UpdatedMs:     now,
		}
		slot := a.spaces.Insert(sp)
		a.spaceByID[sp.ID] = slot
		out = sp
		out.Sections = copyMap(sp.Sections)
		a.publish("brief_updated", out)
	})
	return out, retErr
}

// GetSpaceBrief returns the current Space Brief and its 12-hex OCC revision.
func (a *Actor) GetSpaceBrief(spaceID string) (Space, error) {
	var out Space
	var retErr error
	a.call(func() {
		if strings.TrimSpace(spaceID) == "" {
			spaceID = "default"
		}
		slot, ok := a.spaceByID[SanitizeSlug(spaceID)]
		if !ok {
			retErr = ErrNotFound
			return
		}
		sp, ok := a.spaces.Get(slot)
		if !ok {
			retErr = ErrNotFound
			return
		}
		out = *sp
		out.Sections = copyMap(sp.Sections)
	})
	return out, retErr
}

// UpdateSpaceBrief updates a Space Brief with strict 12-hex SHA-256 OCC checking (returns ErrConflict on mismatch).
func (a *Actor) UpdateSpaceBrief(spaceID, expectedRevision, markdown string, sections map[string]string) (Space, error) {
	var out Space
	var retErr error
	a.call(func() {
		if strings.TrimSpace(spaceID) == "" {
			spaceID = "default"
		}
		slot, ok := a.spaceByID[SanitizeSlug(spaceID)]
		if !ok {
			retErr = ErrNotFound
			return
		}
		sp, ok := a.spaces.Get(slot)
		if !ok {
			retErr = ErrNotFound
			return
		}
		if expectedRevision != "" && expectedRevision != sp.Revision {
			retErr = fmt.Errorf("%w: expected revision %s, current is %s", ErrConflict, expectedRevision, sp.Revision)
			return
		}
		nextMd := markdown
		if strings.TrimSpace(nextMd) == "" && len(sections) > 0 {
			merged := copyMap(sp.Sections)
			for k, v := range sections {
				merged[k] = v
			}
			nextMd = RenderBrief(sp.Title, merged)
		}
		if strings.TrimSpace(nextMd) == "" {
			retErr = ErrBadInput
			return
		}
		finalMd, rev, archived, err := a.disk.SaveBrief(sp.Slug, sp.Title, nextMd)
		if err != nil {
			retErr = err
			return
		}
		sp.BriefMarkdown = finalMd
		sp.Sections = ParseBriefSections(finalMd)
		sp.Revision = rev
		sp.ArchivedChars += archived
		sp.UpdatedMs = time.Now().UnixMilli()
		out = *sp
		out.Sections = copyMap(sp.Sections)
		a.publish("brief_updated", out)
	})
	return out, retErr
}

// AddLedgerEntry inserts an entry into the 70/30 Work-State Ledger Arena and refreshes worker-constraints.md.
func (a *Actor) AddLedgerEntry(spaceID string, kind LedgerKind, content string) (LedgerEntry, string, error) {
	var out LedgerEntry
	var constraints string
	var retErr error
	a.call(func() {
		content = strings.TrimSpace(content)
		if content == "" {
			retErr = ErrBadInput
			return
		}
		if spaceID == "" {
			spaceID = "default"
		}
		if kind == "" {
			kind = LedgerConstraint
		}
		entry := LedgerEntry{
			ID:        a.nextID("led"),
			SpaceID:   SanitizeSlug(spaceID),
			Kind:      kind,
			Content:   content,
			Active:    true,
			CreatedMs: time.Now().UnixMilli(),
		}
		slot := a.ledger.Insert(entry)
		a.ledgerByID[entry.ID] = slot
		out = entry

		var entries []LedgerEntry
		a.ledger.ForEach(func(_ arena.SlotID, e *LedgerEntry) bool {
			if e.SpaceID == entry.SpaceID && e.Active {
				entries = append(entries, *e)
			}
			return true
		})
		constraints = FormatWorkerConstraints(entries, 500)
		_ = a.disk.SaveWorkerConstraints(entry.SpaceID, constraints)
		a.publish("ledger_updated", map[string]any{"entry": out, "constraints": constraints})
	})
	return out, constraints, retErr
}

// WorkerConstraints returns the <= 500-token 70/30 formatted constraints for a space.
func (a *Actor) WorkerConstraints(spaceID string) string {
	var constraints string
	a.call(func() {
		slug := SanitizeSlug(defaultIfEmpty(spaceID, "default"))
		var entries []LedgerEntry
		a.ledger.ForEach(func(_ arena.SlotID, e *LedgerEntry) bool {
			if e.SpaceID == slug && e.Active {
				entries = append(entries, *e)
			}
			return true
		})
		constraints = FormatWorkerConstraints(entries, 500)
	})
	return constraints
}

// EnqueueInbox pushes a background event into the 2,000 ms batch-coalescing buffer.
func (a *Actor) EnqueueInbox(ev InboxEvent) (pending int, wakeups int) {
	a.call(func() {
		if ev.CreatedMs == 0 {
			ev.CreatedMs = time.Now().UnixMilli()
		}
		if ev.Kind == "" {
			ev.Kind = "worker_update"
		}
		a.pendingInbox = append(a.pendingInbox, ev)
		a.armCoalesceLocked()
		pending = len(a.pendingInbox)
		a.pruneWakeupsLocked(time.Now().UnixMilli())
		wakeups = len(a.wakeupTimestamps)
	})
	return pending, wakeups
}

// FlushCoalesce immediately triggers a coalesced batch flush (used by UI button or tests).
func (a *Actor) FlushCoalesce(force bool) (flushed int, deferred bool) {
	a.call(func() {
		flushed, deferred = a.flushCoalescedLocked(force)
	})
	return flushed, deferred
}

// SetUserPresence updates busy/typing flags; steering=true preempts pending coalesced events immediately.
func (a *Actor) SetUserPresence(busy, typing, steering bool) {
	a.call(func() {
		a.userBusy = busy
		a.userTyping = typing
		if steering {
			a.steeringPreempts++
			if len(a.pendingInbox) > 0 {
				a.pendingInbox = nil // Absorbed into user steering turn
			}
		}
		if !busy && !typing && len(a.pendingInbox) > 0 {
			a.armCoalesceLocked()
		}
	})
}

// SubmitAssignment creates a new Bunny Assignment (linked 1:1 with Timeline TaskID if supplied),
// enforces max-20 active Running admission via the intrusive FIFO wait queue, and records
// repeated-workflow fingerprints for SKILL.md candidate promotion.
type SubmitAssignmentRequest struct {
	SpaceID     string    `json:"space_id,omitempty"`
	TaskID      string    `json:"task_id,omitempty"`
	SessionID   string    `json:"session_id,omitempty"`
	Title       string    `json:"title"`
	Prompt      string    `json:"prompt"`
	StrictClaim bool      `json:"strict_claim,omitempty"`
	Step1Spec   Step1Spec `json:"step1_spec,omitempty"`
	AutoExecute bool      `json:"auto_execute,omitempty"`
}

func (a *Actor) SubmitAssignment(req SubmitAssignmentRequest) (Assignment, *SkillCandidate, error) {
	var out Assignment
	var promoted *SkillCandidate
	var retErr error
	var shouldExec bool
	var constraints string

	a.call(func() {
		title := strings.TrimSpace(req.Title)
		if title == "" {
			title = strings.TrimSpace(req.Prompt)
		}
		if title == "" {
			retErr = ErrBadInput
			return
		}
		spaceID := SanitizeSlug(defaultIfEmpty(req.SpaceID, "default"))
		tier := AutoTier(title, req.Prompt, req.Step1Spec, req.StrictClaim)
		strict := req.StrictClaim || tier == TierHeavy
		now := time.Now().UnixMilli()

		as := Assignment{
			ID:             a.nextID("asg"),
			SpaceID:        spaceID,
			TaskID:         req.TaskID,
			SessionID:      req.SessionID,
			Title:          title,
			Prompt:         req.Prompt,
			Tier:           tier,
			AttentionLevel: "L0",
			StrictClaim:    strict,
			Step1Spec:      req.Step1Spec,
			CreatedMs:      now,
			UpdatedMs:      now,
			waitLink:       arena.LinkNode{Prev: arena.NullIndex, Next: arena.NullIndex},
		}

		if a.runningSlots < MaxRunningWorkers {
			as.Status = StatusRunning
			a.runningSlots++
			shouldExec = req.AutoExecute && a.cfg.Executor != nil
		} else {
			as.Status = StatusQueued
			as.inQueue = true
		}

		slot := a.assignments.Insert(as)
		a.assignByID[as.ID] = slot
		if as.TaskID != "" {
			a.assignByTaskID[as.TaskID] = slot
		}
		if as.Status == StatusQueued {
			a.waitQueue.PushBack(slot.Index, a.waitNodeOf)
		}

		promoted = a.recordWorkflowFingerprintLocked(title, req.Prompt, now)

		if shouldExec {
			var entries []LedgerEntry
			a.ledger.ForEach(func(_ arena.SlotID, e *LedgerEntry) bool {
				if e.SpaceID == spaceID && e.Active {
					entries = append(entries, *e)
				}
				return true
			})
			constraints = FormatWorkerConstraints(entries, 500)
		}

		out = as
		a.publish("assignment_updated", out)
	})

	if retErr == nil && shouldExec {
		go a.runWorkerAsync(out, constraints)
	}
	return out, promoted, retErr
}

func (a *Actor) waitNodeOf(idx uint32) *arena.LinkNode {
	// Safe inside actor goroutine: only queued slots in arena are linked in waitQueue.
	var node *arena.LinkNode
	a.assignments.ForEach(func(id arena.SlotID, v *Assignment) bool {
		if id.Index == idx {
			node = &v.waitLink
			return false
		}
		return true
	})
	return node
}

func (a *Actor) promoteNextQueuedLocked() {
	for a.runningSlots < MaxRunningWorkers && !a.waitQueue.Empty() {
		idx, ok := a.waitQueue.PopFront(a.waitNodeOf)
		if !ok {
			break
		}
		a.assignments.ForEach(func(id arena.SlotID, v *Assignment) bool {
			if id.Index == idx {
				v.inQueue = false
				if v.Status == StatusQueued {
					v.Status = StatusRunning
					v.UpdatedMs = time.Now().UnixMilli()
					a.runningSlots++
					a.publish("assignment_updated", *v)
				}
				return false
			}
			return true
		})
	}
}

// TransitionAssignment moves a Running assignment to WaitingApproval / WaitingAnswer (RELEASING
// its active worker slot immediately and promoting the next FIFO queued worker!) or resumes it.
func (a *Actor) TransitionAssignment(id string, nextStatus AssignmentStatus) (Assignment, error) {
	var out Assignment
	var retErr error
	a.call(func() {
		slot, ok := a.assignByID[id]
		if !ok {
			retErr = ErrNotFound
			return
		}
		as, ok := a.assignments.Get(slot)
		if !ok {
			retErr = ErrNotFound
			return
		}
		prev := as.Status
		if prev == nextStatus {
			out = *as
			return
		}
		if prev == StatusRunning {
			if a.runningSlots > 0 {
				a.runningSlots--
			}
		}
		if prev == StatusWaitingApproval || prev == StatusWaitingAnswer {
			if a.waitingHITLCount > 0 {
				a.waitingHITLCount--
			}
		}
		if as.inQueue {
			a.waitQueue.Unlink(slot.Index, a.waitNodeOf)
			as.inQueue = false
		}

		switch nextStatus {
		case StatusWaitingApproval, StatusWaitingAnswer:
			as.Status = nextStatus
			as.AttentionLevel = "L2"
			a.waitingHITLCount++
			a.promoteNextQueuedLocked()
		case StatusRunning:
			if a.runningSlots < MaxRunningWorkers {
				as.Status = StatusRunning
				a.runningSlots++
			} else {
				as.Status = StatusQueued
				as.inQueue = true
				a.waitQueue.PushBack(slot.Index, a.waitNodeOf)
			}
		default:
			as.Status = nextStatus
			a.promoteNextQueuedLocked()
		}
		as.UpdatedMs = time.Now().UnixMilli()
		out = *as
		a.publish("assignment_updated", out)
	})
	return out, retErr
}

// DeliverAssignment runs Bunny's 2-step acceptance verifier on a Worker delivery:
//   - FAIL + rework < 2 => L0 silent rework (0 user interruption!)
//   - FAIL + rework >= 2 => L2 <450-char pyramid escalation
//   - PASS => L2 <450-char pyramid report + <=300-token first-paragraph slice;
//     if strict_claim, enters StatusClaimPending with revision lock until ClaimVerdict confirms!
type DeliverRequest struct {
	Output       string   `json:"output"`
	VerifierText string   `json:"verifier_text,omitempty"`
	Artifacts    []string `json:"artifacts,omitempty"`
}

func (a *Actor) DeliverAssignment(id string, req DeliverRequest) (Assignment, *OutboxItem, error) {
	var out Assignment
	var pushed *OutboxItem
	var retErr error

	a.call(func() {
		slot, ok := a.assignByID[id]
		if !ok {
			retErr = ErrNotFound
			return
		}
		as, ok := a.assignments.Get(slot)
		if !ok {
			retErr = ErrNotFound
			return
		}

		step1 := RunStep1Checks(a.cfg.Cwd, req.Output, as.Step1Spec)
		verdict := RunStep2Verify(step1, req.VerifierText)
		as.LastStep1 = &step1
		as.LastVerdict = &verdict
		as.Artifacts = req.Artifacts
		now := time.Now().UnixMilli()

		if verdict.Verdict == "PASS" {
			if as.Status == StatusRunning && a.runningSlots > 0 {
				a.runningSlots--
				a.promoteNextQueuedLocked()
			}
			as.FirstParagraph = FirstParagraphSlice(req.Output, 300)
			as.PyramidL2 = FormatPyramidL2(as.Title, "PASS", as.FirstParagraph, req.Artifacts)
			as.AttentionLevel = "L2"

			if as.StrictClaim {
				as.Status = StatusClaimPending
				as.ClaimRevision = BriefRevision(fmt.Sprintf("%s|%d|%s", as.ID, now, req.Output))
			} else {
				as.Status = StatusCompleted
				as.ClaimConfirmed = true
			}
			item := OutboxItem{
				ID:             a.nextID("out"),
				SpaceID:        as.SpaceID,
				AssignmentID:   as.ID,
				AttentionLevel: "L2",
				Title:          as.Title,
				Message:        as.PyramidL2,
				FirstParagraph: as.FirstParagraph,
				ClaimRevision:  as.ClaimRevision,
				CreatedMs:      now,
			}
			a.outbox = append(a.outbox, item)
			pushed = &item
			a.publish("outbox_pushed", item)
		} else {
			if as.ReworkCount < MaxSilentReworkRounds {
				// L0 silent rework — do NOT interrupt user!
				as.ReworkCount++
				as.AttentionLevel = "L0"
				as.Status = StatusRunning
			} else {
				// Max rework cap reached -> L2 escalation
				if as.Status == StatusRunning && a.runningSlots > 0 {
					a.runningSlots--
					a.promoteNextQueuedLocked()
				}
				as.Status = StatusEscalatedL2
				as.AttentionLevel = "L2"
				as.PyramidL2 = FormatPyramidL2(
					as.Title,
					"ESCALATE",
					fmt.Sprintf("经过 %d 轮静默返工仍未通过验收：%s (%s)", as.ReworkCount, verdict.Reason, strings.Join(verdict.Missing, ", ")),
					req.Artifacts,
				)
				item := OutboxItem{
					ID:             a.nextID("out"),
					SpaceID:        as.SpaceID,
					AssignmentID:   as.ID,
					AttentionLevel: "L2",
					Title:          as.Title + " · 需要人工介入",
					Message:        as.PyramidL2,
					CreatedMs:      now,
				}
				a.outbox = append(a.outbox, item)
				pushed = &item
				a.publish("outbox_pushed", item)
			}
		}

		as.UpdatedMs = now
		out = *as
		a.publish("assignment_updated", out)
	})
	return out, pushed, retErr
}

// ClaimVerdict confirms or rejects a strict_claim assignment using its exact ClaimRevision lock.
func (a *Actor) ClaimVerdict(id, expectedRevision string, approve bool) (Assignment, error) {
	var out Assignment
	var retErr error
	a.call(func() {
		slot, ok := a.assignByID[id]
		if !ok {
			retErr = ErrNotFound
			return
		}
		as, ok := a.assignments.Get(slot)
		if !ok {
			retErr = ErrNotFound
			return
		}
		if as.Status != StatusClaimPending {
			retErr = fmt.Errorf("%w: assignment is in status %s, not claim_pending", ErrConflict, as.Status)
			return
		}
		if expectedRevision == "" || expectedRevision != as.ClaimRevision {
			retErr = fmt.Errorf("%w: stale claim_revision %q (expected %q)", ErrConflict, expectedRevision, as.ClaimRevision)
			return
		}
		if approve {
			as.Status = StatusCompleted
			as.ClaimConfirmed = true
		} else {
			as.Status = StatusEscalatedL2
			as.ClaimConfirmed = false
		}
		as.UpdatedMs = time.Now().UnixMilli()
		out = *as
		a.publish("assignment_updated", out)
	})
	return out, retErr
}

// GetAssignmentByTaskID returns the Bunny Assignment linked 1:1 with a Timeline Task ID.
func (a *Actor) GetAssignmentByTaskID(taskID string) (Assignment, bool) {
	var out Assignment
	var found bool
	a.call(func() {
		if slot, ok := a.assignByTaskID[taskID]; ok {
			if as, ok2 := a.assignments.Get(slot); ok2 {
				out = *as
				found = true
			}
		}
	})
	return out, found
}

// EvaluateAndCompact evaluates context health against the 60% soft / 95% hard lines
// and optionally executes 6-share (58%/42%) rebuild using the space's 70/30 Work-State Ledger.
func (a *Actor) EvaluateAndCompact(spaceID string, messages []CompactionMessage, contextWindow int, execute bool) (ContextHealth, *CompactionResult) {
	var health ContextHealth
	var result *CompactionResult
	a.call(func() {
		health = EvaluateContextHealth(messages, contextWindow)
		a.lastHealth = health
		if execute {
			slug := SanitizeSlug(defaultIfEmpty(spaceID, "default"))
			var entries []LedgerEntry
			a.ledger.ForEach(func(_ arena.SlotID, e *LedgerEntry) bool {
				if e.SpaceID == slug && e.Active {
					entries = append(entries, *e)
				}
				return true
			})
			res := Compact6Share(messages, entries, contextWindow)
			result = &res
			a.publish("compaction_triggered", res)
		}
	})
	return health, result
}

// SideLaneBTW answers a `/btw` side-question using Space Brief + 70/30 Ledger + WAL FTS5
// rare-word precheck WITHOUT mutating any session transcript or polluting main context.
type BTWResponse struct {
	Question        string                  `json:"question"`
	Answer          string                  `json:"answer"`
	SpaceID         string                  `json:"space_id"`
	ZeroPollution   bool                    `json:"zero_pollution"`
	RareWordHits    []store.RareWordPointer `json:"rare_word_hits"`
	ActiveLedgerCnt int                     `json:"active_ledger_count"`
	LatencyMs       float64                 `json:"latency_ms"`
}

func (a *Actor) SideLaneBTW(spaceID, question string) BTWResponse {
	start := time.Now()
	q := strings.TrimSpace(strings.TrimPrefix(strings.TrimSpace(question), "/btw"))
	slug := SanitizeSlug(defaultIfEmpty(spaceID, "default"))

	var briefGoal, constraints string
	var ledgerCount int
	a.call(func() {
		if slot, ok := a.spaceByID[slug]; ok {
			if sp, ok2 := a.spaces.Get(slot); ok2 {
				briefGoal = sp.Sections["Goal"]
			}
		}
		var entries []LedgerEntry
		a.ledger.ForEach(func(_ arena.SlotID, e *LedgerEntry) bool {
			if e.SpaceID == slug && e.Active {
				entries = append(entries, *e)
			}
			return true
		})
		ledgerCount = len(entries)
		constraints = FormatWorkerConstraints(entries, 300)
	})

	var rareHits []store.RareWordPointer
	if a.cfg.Store != nil {
		if st, err := a.cfg.Store.Get(); err == nil {
			if ptrs, err := st.PrecheckRareWords(q, nil, 0); err == nil {
				rareHits = ptrs
			}
		}
	}
	if rareHits == nil {
		rareHits = []store.RareWordPointer{}
	}

	var b strings.Builder
	b.WriteString("【/btw 零污染侧通道】\n")
	if briefGoal != "" {
		b.WriteString("当前空间目标：")
		b.WriteString(strings.ReplaceAll(strings.TrimSpace(briefGoal), "\n", " "))
		b.WriteByte('\n')
	}
	if len(rareHits) > 0 {
		b.WriteString("命中历史稀缺词召回：\n")
		for _, h := range rareHits {
			b.WriteString("- ")
			b.WriteString(h.Label)
			b.WriteByte('\n')
		}
	} else {
		b.WriteString("已基于 70/30 工作态账本与空间简报即时回应（未写入主对话上下文）：\n")
		b.WriteString(strings.TrimSpace(constraints))
	}

	resp := BTWResponse{
		Question:        q,
		Answer:          b.String(),
		SpaceID:         slug,
		ZeroPollution:   true,
		RareWordHits:    rareHits,
		ActiveLedgerCnt: ledgerCount,
		LatencyMs:       float64(time.Since(start).Microseconds()) / 1000.0,
	}
	a.publish("btw_answered", resp)
	return resp
}

func (a *Actor) recordWorkflowFingerprintLocked(title, prompt string, nowMs int64) *SkillCandidate {
	norm := strings.ToLower(strings.TrimSpace(title))
	if norm == "" {
		return nil
	}
	sum := sha256.Sum256([]byte(norm))
	fp := hex.EncodeToString(sum[:])[:12]

	if slot, ok := a.candByFP[fp]; ok {
		if c, ok2 := a.candidates.Get(slot); ok2 {
			c.Count++
			c.UpdatedMs = nowMs
			if c.Count >= SkillCandidatePromoteN && !c.Promoted {
				c.Promoted = true
				if p, err := a.disk.SaveSkillCandidate(fp, c.Title, c.Template, c.Count); err == nil {
					c.FilePath = p
				}
			}
			cp := *c
			return &cp
		}
	}
	c := SkillCandidate{
		ID:          a.nextID("wf"),
		Fingerprint: fp,
		Title:       title,
		Template:    defaultIfEmpty(prompt, title),
		Count:       1,
		UpdatedMs:   nowMs,
	}
	slot := a.candidates.Insert(c)
	a.candByFP[fp] = slot
	return &c
}

func (a *Actor) runWorkerAsync(as Assignment, constraints string) {
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()
	out, artifacts, err := a.cfg.Executor(ctx, as, constraints)
	if err != nil {
		_, _, _ = a.DeliverAssignment(as.ID, DeliverRequest{
			Output: "Worker execution error: " + err.Error(),
		})
		return
	}
	_, _, _ = a.DeliverAssignment(as.ID, DeliverRequest{
		Output:    out,
		Artifacts: artifacts,
	})
}

func copyMap(m map[string]string) map[string]string {
	out := make(map[string]string, len(m))
	for k, v := range m {
		out[k] = v
	}
	return out
}

func defaultIfEmpty(s, fallback string) string {
	if strings.TrimSpace(s) == "" {
		return fallback
	}
	return s
}
