package server

import (
	"encoding/json"
	"errors"
	"net/http"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"time"
	_ "time/tzdata" // Named zones must work on hosts without a zoneinfo installation.

	"github.com/google/uuid"
	"github.com/robfig/cron/v3"
)

// Absolute instants use Unix milliseconds, just like the session journal.
// Recurrence is evaluated in the selected zone, independent of the server TZ.
type scheduleSpec struct {
	TimelineID string `json:"timelineId"`
	Title      string `json:"title"`
	Prompt     string `json:"prompt"`
	Cron       string `json:"cron,omitempty"`
	Timezone   string `json:"timezone"`
	At         int64  `json:"at,omitempty"`
	Misfire    string `json:"misfire"`
}

type scheduledJob struct {
	scheduleSpec
	SkippedAt  int64  `json:"skippedAt,omitempty"`
	ID         string `json:"id"`
	Enabled    bool   `json:"enabled"`
	NextAt     int64  `json:"nextAt"`
	PendingAt  int64  `json:"pendingAt,omitempty"`
	LastAt     int64  `json:"lastAt,omitempty"`
	LastTaskID string `json:"lastTaskId,omitempty"`
}

func (s scheduleSpec) calendar() (cron.Schedule, error) {
	if s.Title == "" || len([]rune(s.Title)) > 200 || s.Prompt == "" || len(s.Prompt) > 65536 {
		return nil, ErrBadRequest("Provide a title (up to 200 characters) and a prompt (up to 64 KiB)")
	}
	if s.Misfire != "latest" && s.Misfire != "skip" {
		return nil, ErrBadRequest("misfire must be latest or skip")
	}
	if _, err := time.LoadLocation(s.Timezone); err != nil || s.Timezone == "" || s.Timezone == "Local" || len(strings.Fields(s.Timezone)) != 1 {
		return nil, ErrBadRequest("Invalid IANA timezone")
	}
	if s.Cron == "" {
		if s.At <= 0 || s.At > 253402300799999 {
			return nil, ErrBadRequest("Provide a valid at time or a five-field cron")
		}
		return nil, nil
	}
	if s.At != 0 || len(strings.Fields(s.Cron)) != 5 || len(s.Cron) > 256 || strings.ContainsAny(s.Cron, "@=") {
		return nil, ErrBadRequest("Provide either at or a five-field cron")
	}
	plan, err := cron.ParseStandard("CRON_TZ=" + s.Timezone + " " + s.Cron)
	if err != nil {
		return nil, ErrBadRequest("Invalid cron expression")
	}
	return plan, nil
}

func (s scheduleSpec) next(now time.Time) (int64, error) {
	plan, err := s.calendar()
	if err != nil {
		return 0, err
	}
	if plan == nil {
		if s.At <= now.UnixMilli() {
			return 0, ErrBadRequest("Choose a future time")
		}
		return s.At, nil
	}
	next := plan.Next(now.UTC())
	if next.IsZero() {
		return 0, ErrBadRequest("No upcoming occurrence for this cron expression")
	}
	return next.UnixMilli(), nil
}

type scheduleFile struct {
	Version int            `json:"version"`
	Jobs    []scheduledJob `json:"schedules"`
}

func (a *AppState) schedulePath() string {
	return a.workspaceFile("schedules")
}

func (a *AppState) workspaceFile(kind string) string {
	cwd := filepath.Clean(a.config.Cwd)
	scope := uuid.NewSHA1(uuid.NameSpaceOID, []byte(cwd))
	return filepath.Join(a.config.SessionsDir, "."+kind+"-"+scope.String()+".json")
}

func (a *AppState) readSchedules() (scheduleFile, error) {
	raw, err := os.ReadFile(a.schedulePath())
	if errors.Is(err, os.ErrNotExist) {
		return scheduleFile{Version: 1, Jobs: []scheduledJob{}}, nil
	}
	var file scheduleFile
	if err != nil || json.Unmarshal(raw, &file) != nil || file.Version != 1 || file.Jobs == nil {
		return scheduleFile{}, ErrInternal("Cannot read schedules. Original file left intact.")
	}
	return file, nil
}

// All mutations, including the dispatcher, take the existing timeline lock.
func (a *AppState) saveSchedules(file scheduleFile) error {
	raw, err := json.Marshal(file)
	if err != nil {
		return err
	}
	return atomicWriteFile(a.schedulePath(), raw, 0600)
}

func registerScheduleRoutes(mux *http.ServeMux, a *AppState) {
	mux.HandleFunc("GET /schedules", func(w http.ResponseWriter, r *http.Request) {
		file, err := a.readSchedules()
		if err != nil {
			writeError(w, err)
			return
		}
		writeJSON(w, 200, file)
	})
	edit := func(w http.ResponseWriter, r *http.Request) {
		var spec scheduleSpec
		var toggle struct {
			Enabled *bool `json:"enabled"`
		}
		key, err := parseIdempotencyKey(r)
		if err == nil {
			switch r.Method {
			case "POST", "PUT":
				err = decodeStrictJSON(r.Body, &spec)
				spec.Title = strings.TrimSpace(spec.Title)
				spec.Prompt = strings.TrimSpace(spec.Prompt)
				spec.Cron = strings.TrimSpace(spec.Cron)
				if spec.Timezone == "" {
					spec.Timezone = "UTC"
				}
				if spec.Misfire == "" {
					spec.Misfire = "latest"
				}
			case "PATCH":
				err = decodeStrictJSON(r.Body, &toggle)
				if err == nil && toggle.Enabled == nil {
					err = ErrBadRequest("enabled is required")
				}
			}
		}
		if err != nil {
			writeError(w, err)
			return
		}
		job, status, err := a.editSchedule(r.Method, r.PathValue("id"), key, spec, toggle.Enabled)
		if err != nil {
			writeError(w, err)
			return
		}
		writeJSON(w, status, job)
	}
	mux.HandleFunc("POST /schedules", edit)
	mux.HandleFunc("PUT /schedules/{id}", edit)
	mux.HandleFunc("PATCH /schedules/{id}", edit)
	mux.HandleFunc("DELETE /schedules/{id}", edit)
}

func (a *AppState) editSchedule(method, id, key string, spec scheduleSpec, enabled *bool) (scheduledJob, int, error) {
	var job scheduledJob
	unlock, err := a.lockTimeline()
	if err != nil {
		return job, 0, err
	}
	defer unlock()
	file, err := a.readSchedules()
	if err != nil {
		return job, 0, err
	}
	if method == "POST" || method == "PUT" {
		view, err := a.readTimeline()
		if err != nil {
			return job, 0, err
		}
		if spec.TimelineID == "" || view.ID != spec.TimelineID {
			return job, 0, ErrNotFound("Timeline not found")
		}
	}
	if method == "POST" {
		id = uuid.NewString()
		if key != "" {
			id = uuid.NewSHA1(uuid.NameSpaceOID, []byte("schedule\x00"+spec.TimelineID+"\x00"+key)).String()
		}
	}
	idx := slices.IndexFunc(file.Jobs, func(s scheduledJob) bool { return s.ID == id })
	status := 200
	if idx >= 0 {
		job = file.Jobs[idx]
		if method == "POST" {
			if job.scheduleSpec != spec {
				return job, 0, ErrConflict("Idempotency-Key already used for another schedule")
			}
			return job, 200, nil
		}
		if job.PendingAt != 0 {
			return job, 0, ErrConflict("Occurrence is being dispatched")
		}
	} else if method != "POST" {
		return job, 0, ErrNotFound("Schedule not found")
	}
	switch method {
	case "DELETE":
		file.Jobs = slices.Delete(file.Jobs, idx, idx+1)
		return job, 200, a.saveSchedules(file)
	case "POST":
		job.ID = id
		job.Enabled = true
		status = 201
	case "PATCH":
		if job.Enabled == *enabled {
			return job, 200, nil
		}
		job.Enabled = *enabled
		spec = job.scheduleSpec
	}
	// A text or policy edit must not consume an overdue occurrence. Only
	// rescheduling or explicitly resuming a paused job moves its clock.
	if method == "PUT" && job.NextAt > 0 && job.At == spec.At && job.Cron == spec.Cron && job.Timezone == spec.Timezone {
		_, err = spec.calendar()
	} else if method != "PATCH" || job.Enabled {
		job.NextAt, err = spec.next(time.Now())
	}
	if err != nil {
		return job, 0, err
	}
	job.scheduleSpec = spec
	if idx < 0 {
		file.Jobs = append(file.Jobs, job)
	} else {
		file.Jobs[idx] = job
	}
	return job, status, a.saveSchedules(file)
}
