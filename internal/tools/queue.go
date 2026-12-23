package tools

import (
	"path/filepath"
	"sync"
)

type queueEntry struct {
	id   uint64
	done chan struct{}
}

// FileMutationQueue serializes concurrent writes/edits targeting the same canonical path
// in FIFO request order while allowing mutations on distinct files to execute concurrently.
type FileMutationQueue struct {
	mu     sync.Mutex
	nextID uint64
	tails  map[string]queueEntry
}

// NewFileMutationQueue creates a new empty FileMutationQueue.
func NewFileMutationQueue() *FileMutationQueue {
	return &FileMutationQueue{
		nextID: 1,
		tails:  make(map[string]queueEntry),
	}
}

func resolveMutationKey(filePath string) string {
	if eval, err := filepath.EvalSymlinks(filePath); err == nil {
		return ComparisonKey(eval)
	}
	return ComparisonKey(filePath)
}

// WithQueue serializes fn against all other mutations targeting filePath.
func (q *FileMutationQueue) WithQueue(filePath string, fn func() error) error {
	return q.WithQueues([]string{filePath}, fn)
}

// WithQueues serializes fn across multiple candidate paths in FIFO order without deadlocking.
func (q *FileMutationQueue) WithQueues(filePaths []string, fn func() error) error {
	q.mu.Lock()
	if q.tails == nil {
		q.tails = make(map[string]queueEntry)
		q.nextID = 1
	}

	seen := make(map[string]struct{}, len(filePaths))
	keys := make([]string, 0, len(filePaths))
	for _, p := range filePaths {
		k := resolveMutationKey(p)
		if _, dup := seen[k]; !dup {
			seen[k] = struct{}{}
			keys = append(keys, k)
		}
	}

	waitFor := make([]chan struct{}, 0, len(keys))
	for _, k := range keys {
		if existing, ok := q.tails[k]; ok {
			waitFor = append(waitFor, existing.done)
		}
	}

	id := q.nextID
	q.nextID++
	done := make(chan struct{})
	for _, k := range keys {
		q.tails[k] = queueEntry{id: id, done: done}
	}
	q.mu.Unlock()

	defer func() {
		close(done)
		q.mu.Lock()
		for _, k := range keys {
			if cur, ok := q.tails[k]; ok && cur.id == id {
				delete(q.tails, k)
			}
		}
		q.mu.Unlock()
	}()

	for _, prev := range waitFor {
		<-prev
	}
	return fn()
}

var defaultMutationQueue = NewFileMutationQueue()

// DefaultFileMutationQueue returns the shared process-wide FileMutationQueue.
func DefaultFileMutationQueue() *FileMutationQueue {
	return defaultMutationQueue
}

// WithFileMutationQueue serializes a mutation on filePath using the shared queue.
func WithFileMutationQueue(filePath string, fn func() error) error {
	return defaultMutationQueue.WithQueue(filePath, fn)
}

// WithFileMutationQueues serializes a mutation across multiple candidate paths using the shared queue.
func WithFileMutationQueues(filePaths []string, fn func() error) error {
	return defaultMutationQueue.WithQueues(filePaths, fn)
}
