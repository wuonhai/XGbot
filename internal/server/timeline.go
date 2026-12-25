package server

import (
	"context"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"unicode/utf8"

	"github.com/google/uuid"
	"github.com/wuonhai/XGbot/internal/bunny"
	"github.com/wuonhai/XGbot/internal/session"
)

// Timeline is a projection. Only its underlying sessions have messages, runs
// and budgets. Listing cards never opens a journal or loads a task into chat.
type Timeline struct {
	chatHasMessages bool
	ID              string `json:"id"`
	ChatSessionID   string `json:"chatSessionId"`
	Tasks           []Task `json:"tasks"`
}

type Task struct {
	ScheduleID         string     `json:"scheduleId,omitempty"`
	ScheduledAt        int64      `json:"scheduledAt,omitempty"`
	Status             TurnStatus `json:"status,omitempty"`
	Step               int        `json:"step,omitempty"`
	NeedsReview        bool       `json:"needsReview,omitempty"`
	TopicID            string     `json:"topicId,omitempty"`
	ID                 string     `json:"id"`
	TimelineID         string     `json:"timelineId"`
	SessionID          string     `json:"sessionId"`
	Title              string     `json:"title"`
	Created            string     `json:"created"`
	Modified           string     `json:"modified"`
	BunnyAssignmentID  string     `json:"bunnyAssignmentId,omitempty"`
	BunnyTier          string     `json:"bunnyTier,omitempty"`
	BunnyStatus        string     `json:"bunnyStatus,omitempty"`
	BunnyAttention     string     `json:"bunnyAttention,omitempty"`
	BunnyReworkCount   int        `json:"bunnyReworkCount,omitempty"`
	BunnyClaimPending  bool       `json:"bunnyClaimPending,omitempty"`
	BunnyClaimRevision string     `json:"bunnyClaimRevision,omitempty"`
	BunnyPyramidL2     string     `json:"bunnyPyramidL2,omitempty"`
}

// Use only already-open journals. Listing a timeline must not reopen historic
// tasks, claim their file locks, or expose message bodies.
func (a *AppState) taskActivity(task *Task) {
	if a.bunnyActor != nil {
		if as, ok := a.bunnyActor.GetAssignmentByTaskID(task.ID); ok {
			task.BunnyAssignmentID = as.ID
			task.BunnyTier = string(as.Tier)
			task.BunnyStatus = string(as.Status)
			task.BunnyAttention = as.AttentionLevel
			task.BunnyReworkCount = as.ReworkCount
			task.BunnyClaimPending = as.Status == bunny.StatusClaimPending
			task.BunnyClaimRevision = as.ClaimRevision
			task.BunnyPyramidL2 = as.PyramidL2
		}
	}
	a.sessionsMu.RLock()
	s := a.sessions[task.SessionID]
	a.sessionsMu.RUnlock()
	if s == nil {
		return
	}
	j := s.Journal
	j.mu.Lock()
	defer j.mu.Unlock()
	if t := j.h.currentTurn(); t != nil {
		task.Status, task.Step = t.status, len(t.steps)
		if t.status != StatusRunning {
			if st := hStep(t); st != nil && len(st.unresolved()) > 0 {
				task.NeedsReview = true
			}
		}
	}
}

// Session journals lock individual runs. Creating a binding needs a shorter
// directory-wide lock, before the new session has an ID or a journal.
func (a *AppState) lockTimeline() (func(), error) {
	a.timelineMu.Lock()
	dir := a.config.SessionsDir
	if err := os.MkdirAll(dir, 0o755); err != nil {
		a.timelineMu.Unlock()
		return nil, err
	}
	f, err := os.OpenFile(filepath.Join(dir, ".timeline.lock"), os.O_CREATE|os.O_RDWR, 0o600)
	if err != nil {
		a.timelineMu.Unlock()
		return nil, err
	}
	if err := tryLockFile(f); err != nil {
		_ = f.Close()
		a.timelineMu.Unlock()
		return nil, ErrConflict("Timeline busy in another process. Retry the same request.")
	}
	return func() {
		unlockFile(f)
		_ = f.Close()
		a.timelineMu.Unlock()
	}, nil
}

func (a *AppState) readTimeline() (Timeline, error) {
	list, err := a.ListSessions()
	if err != nil {
		return Timeline{}, err
	}
	view := Timeline{Tasks: []Task{}}
	seen := make(map[string]bool)
	for _, s := range list {
		if s.TimelineID == "" || filepath.Clean(s.Cwd) != filepath.Clean(a.config.Cwd) {
			continue
		}
		if view.ID != "" && view.ID != s.TimelineID {
			return Timeline{}, ErrConflict("Multiple timelines in the same workspace")
		}
		view.ID = s.TimelineID
		if s.TaskID == "" {
			if view.ChatSessionID != "" {
				return Timeline{}, ErrConflict("Duplicate timeline chat")
			}
			view.ChatSessionID = s.ID
			view.chatHasMessages = s.MessageCount > 0
			continue
		}
		if seen[s.TaskID] {
			return Timeline{}, ErrConflict("Duplicate task binding")
		}
		seen[s.TaskID] = true
		view.Tasks = append(view.Tasks, Task{
			ScheduleID: s.ScheduleID, ScheduledAt: s.ScheduledAt,
			ID: s.TaskID, TimelineID: s.TimelineID, SessionID: s.ID, TopicID: s.TopicID,
			Title: s.Name, Created: s.Created, Modified: s.Modified,
		})
	}
	if view.ID != "" && view.ChatSessionID == "" {
		return Timeline{}, ErrConflict("Missing timeline chat")
	}
	return view, nil
}

func (a *AppState) newTimelineSession(title string, binding session.TimelineBinding, brief *TaskBrief) (*ManagedSession, error) {
	ui := true
	return a.createSession(CreateSessionRequest{
		Name: title, EnableUI: &ui, PermissionMode: string(PermissionDefault), brief: brief,
	}, binding)
}

func (v Timeline) task(id string) (Task, bool) {
	for _, task := range v.Tasks {
		if task.ID == id {
			return task, true
		}
	}
	return Task{}, false
}

func (a *AppState) timeline(ensure bool) (Timeline, bool, error) {
	unlock, err := a.lockTimeline()
	if err != nil {
		return Timeline{}, false, err
	}
	defer unlock()
	view, err := a.readTimeline()
	if err != nil || view.ID != "" {
		return view, false, err
	}
	if !ensure {
		return Timeline{}, false, ErrNotFound("Initialize the timeline with PUT /timeline")
	}
	view.ID = uuid.NewString()
	chat, err := a.newTimelineSession("聊天", session.TimelineBinding{TimelineID: view.ID}, nil)
	if err != nil {
		return Timeline{}, false, err
	}
	view.ChatSessionID = chat.Session.SessionID()
	return view, true, nil
}

func (a *AppState) createTask(ctx context.Context, timelineID, title, key, topicID string, extract bool) (Task, bool, error) {
	title = strings.TrimSpace(strings.NewReplacer("\r", " ", "\n", " ").Replace(title))
	if title == "" || timelineID == "" {
		return Task{}, false, ErrBadRequest("timelineId and title are required")
	}
	if utf8.RuneCountInString(title) > 200 {
		return Task{}, false, ErrBadRequest("title must be at most 200 characters")
	}
	binding := session.TimelineBinding{TimelineID: timelineID}
	if key != "" {
		// Name-based UUIDs scope retries to this timeline without another registry.
		binding.TaskID = uuid.NewSHA1(uuid.NameSpaceOID, []byte(timelineID+"\x00"+key)).String()
	} else {
		binding.TaskID = uuid.NewString()
	}
	// Extraction can call a provider. Check retries before it, then validate
	// the binding again while holding the workspace lock for creation.
	if extract {
		view, _, err := a.timeline(false)
		if err != nil {
			return Task{}, false, err
		}
		if view.ID != timelineID {
			return Task{}, false, ErrNotFound("Timeline not found")
		}
		if _, exists := view.task(binding.TaskID); !exists && view.chatHasMessages {
			chat, err := a.GetOrOpenSession(view.ChatSessionID)
			if err != nil {
				return Task{}, false, err
			}
			if _, err = chat.extractCompletedChat(ctx); err != nil {
				return Task{}, false, err
			}
		}
	}
	unlock, err := a.lockTimeline()
	if err != nil {
		return Task{}, false, err
	}
	defer unlock()
	view, err := a.readTimeline()
	if err != nil {
		return Task{}, false, err
	}
	if view.ID != timelineID {
		return Task{}, false, ErrNotFound("Timeline not found")
	}
	if task, ok := view.task(binding.TaskID); ok {
		if task.Title != title || (topicID != "" && task.TopicID != topicID) {
			return Task{}, false, ErrConflict("Idempotency-Key already used for a different task")
		}
		return task, false, nil
	}
	var brief *TaskBrief
	if view.chatHasMessages || topicID != "" {
		chat, err := a.GetOrOpenSession(view.ChatSessionID)
		if err != nil {
			return Task{}, false, err
		}
		topics := chat.topicView(chat.Session.SessionManager().GetBranch())
		if extract && len(topics.pending) > 0 {
			return Task{}, false, ErrConflict("More chat excerpts need indexing. Retry with the same Idempotency-Key.")
		}
		t := topics.match(title, "")
		if topicID != "" {
			t = topics.byID[topicID]
			if t == nil {
				return Task{}, false, ErrNotFound("Topic not found on this timeline")
			}
		}
		if t != nil {
			binding.TopicID = t.ID
			brief = t.brief(view.ChatSessionID, title)
		}
	}
	m, err := a.newTimelineSession(title, binding, brief)
	if err != nil {
		return Task{}, false, err
	}
	h := m.Session.SessionManager().Header()
	task := Task{
		ID: h.TaskID, TimelineID: h.TimelineID, SessionID: h.ID, TopicID: h.TopicID,
		Title: title, Created: h.Timestamp, Modified: h.Timestamp,
	}
	if a.bunnyActor != nil {
		if as, _, bErr := a.bunnyActor.SubmitAssignment(bunny.SubmitAssignmentRequest{
			SpaceID:   "default",
			TaskID:    task.ID,
			SessionID: task.SessionID,
			Title:     title,
			Prompt:    title,
		}); bErr == nil {
			task.BunnyAssignmentID = as.ID
			task.BunnyTier = string(as.Tier)
			task.BunnyStatus = string(as.Status)
			task.BunnyAttention = as.AttentionLevel
		}
	}
	return task, true, nil
}

func registerTimelineRoutes(mux *http.ServeMux, state *AppState) {
	handleTimeline := func(w http.ResponseWriter, r *http.Request) {
		view, created, err := state.timeline(r.Method == http.MethodPut)
		if err != nil {
			writeError(w, err)
			return
		}
		for i := range view.Tasks {
			state.taskActivity(&view.Tasks[i])
		}
		if id := r.PathValue("id"); id != "" {
			if task, ok := view.task(id); ok {
				if strings.HasSuffix(r.URL.Path, "/brief") {
					s, err := state.GetOrOpenSession(task.SessionID)
					if err != nil {
						writeError(w, err)
						return
					}
					if brief := s.Journal.Settings().Brief; brief != nil {
						writeJSON(w, http.StatusOK, brief)
					} else {
						writeError(w, ErrNotFound("Task has no topic brief"))
					}
					return
				}
				writeJSON(w, http.StatusOK, task)
			} else {
				writeError(w, ErrNotFound("Task not found"))
			}
			return
		}
		if created {
			writeJSON(w, http.StatusCreated, view)
		} else {
			writeJSON(w, http.StatusOK, view)
		}
	}
	mux.HandleFunc("GET /timeline", handleTimeline)
	mux.HandleFunc("PUT /timeline", handleTimeline)
	mux.HandleFunc("GET /tasks/{id}", handleTimeline)
	mux.HandleFunc("GET /tasks/{id}/brief", handleTimeline)
	mux.HandleFunc("POST /tasks", func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			TimelineID    string `json:"timelineId"`
			TopicID       string `json:"topicId"`
			Title         string `json:"title"`
			ExtractTopics bool   `json:"extractTopics,omitempty"`
		}
		if err := decodeStrictJSON(r.Body, &req); err != nil {
			writeError(w, err)
			return
		}
		key, err := parseIdempotencyKey(r)
		if err != nil {
			writeError(w, err)
			return
		}
		task, created, err := state.createTask(r.Context(), req.TimelineID, req.Title, key, req.TopicID, req.ExtractTopics)
		if err != nil {
			writeError(w, err)
		} else if created {
			writeJSON(w, http.StatusCreated, task)
		} else {
			writeJSON(w, http.StatusOK, task)
		}
	})
}
