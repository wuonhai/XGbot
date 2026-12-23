package server

import (
	"encoding/json"
	"errors"
	"net/http"
)

// ErrorKind categorizes ServerError values into HTTP status codes.
type ErrorKind int

const (
	ErrKindInternal ErrorKind = iota
	ErrKindBadRequest
	ErrKindNotFound
	ErrKindConflict
)

// ServerError is the unified HTTP/server error type for XGbot server.
type ServerError struct {
	Kind    ErrorKind
	Message string
	Err     error
}

func (e *ServerError) Error() string {
	if e == nil {
		return ""
	}
	if e.Message != "" {
		return e.Message
	}
	if e.Err != nil {
		return e.Err.Error()
	}
	return "internal server error"
}

func (e *ServerError) Unwrap() error {
	if e == nil {
		return nil
	}
	return e.Err
}

// StatusCode maps the ServerError kind to an HTTP status code.
func (e *ServerError) StatusCode() int {
	if e == nil {
		return http.StatusOK
	}
	switch e.Kind {
	case ErrKindBadRequest:
		return http.StatusBadRequest
	case ErrKindNotFound:
		return http.StatusNotFound
	case ErrKindConflict:
		return http.StatusConflict
	default:
		return http.StatusInternalServerError
	}
}

func ErrBadRequest(msg string) *ServerError {
	return &ServerError{Kind: ErrKindBadRequest, Message: msg}
}

func ErrNotFound(msg string) *ServerError {
	return &ServerError{Kind: ErrKindNotFound, Message: msg}
}

func ErrConflict(msg string) *ServerError {
	return &ServerError{Kind: ErrKindConflict, Message: msg}
}

func ErrInternal(msg string) *ServerError {
	return &ServerError{Kind: ErrKindInternal, Message: msg}
}

func writeJSON(w http.ResponseWriter, status int, payload any) {
	w.Header().Set("Content-Type", "application/json; charset=utf-8")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(payload)
}

func writeError(w http.ResponseWriter, err error) {
	if err == nil {
		return
	}
	var se *ServerError
	if errors.As(err, &se) {
		writeJSON(w, se.StatusCode(), map[string]string{"error": se.Error()})
		return
	}
	writeJSON(w, http.StatusInternalServerError, map[string]string{"error": err.Error()})
}
