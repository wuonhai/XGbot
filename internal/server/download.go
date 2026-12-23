package server

import (
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"
)

var allowedDownloadExtensions = map[string]string{
	".csv":  "text/csv; charset=utf-8",
	".tsv":  "text/tab-separated-values; charset=utf-8",
	".xlsx": "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
	".xls":  "application/vnd.ms-excel",
	".json": "application/json; charset=utf-8",
	".md":   "text/markdown; charset=utf-8",
	".txt":  "text/plain; charset=utf-8",
	".pdf":  "application/pdf",
	".docx": "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
	".zip":  "application/zip",
	".xml":  "application/xml; charset=utf-8",
	".html": "text/html; charset=utf-8",
}

func resolveSafeDownloadFile(cwd, rawPath string) (string, string, error) {
	rel := strings.TrimSpace(rawPath)
	if rel == "" {
		return "", "", ErrBadRequest("Missing 'path' query parameter")
	}
	if strings.ContainsRune(rel, 0) {
		return "", "", ErrBadRequest("Invalid file path")
	}
	cleaned := filepath.Clean(filepath.FromSlash(rel))
	if filepath.IsAbs(cleaned) || cleaned == "." || cleaned == ".." || strings.HasPrefix(cleaned, ".."+string(filepath.Separator)) {
		return "", "", ErrBadRequest("Path must be relative to workspace")
	}

	// Reject hidden dot-directories/files (.env, .git, .xgbot, .ssh, etc.) and secret names.
	for _, seg := range strings.Split(filepath.ToSlash(cleaned), "/") {
		lower := strings.ToLower(seg)
		if seg == "" || seg == "." || seg == ".." || strings.HasPrefix(seg, ".") {
			return "", "", ErrBadRequest("Hidden or sensitive path cannot be downloaded")
		}
		if lower == "config.toml" || lower == "credentials.json" || strings.HasPrefix(lower, "secrets.") {
			return "", "", ErrBadRequest("Sensitive file cannot be downloaded")
		}
	}

	ext := strings.ToLower(filepath.Ext(cleaned))
	mimeType, ok := allowedDownloadExtensions[ext]
	if !ok {
		return "", "", ErrBadRequest(fmt.Sprintf("File type '%s' is not allowed for download", ext))
	}

	absCWD, err := filepath.Abs(cwd)
	if err != nil {
		return "", "", ErrInternal("Failed to resolve workspace root")
	}
	realCWD, err := filepath.EvalSymlinks(absCWD)
	if err != nil {
		realCWD = absCWD
	}

	candidate := filepath.Join(realCWD, cleaned)
	realTarget, err := filepath.EvalSymlinks(candidate)
	if err != nil {
		if os.IsNotExist(err) {
			return "", "", ErrNotFound("File not found")
		}
		return "", "", ErrBadRequest("Unable to access target file")
	}

	relCheck, err := filepath.Rel(realCWD, realTarget)
	if err != nil || relCheck == ".." || strings.HasPrefix(relCheck, ".."+string(filepath.Separator)) {
		return "", "", ErrBadRequest("Path escapes workspace root")
	}

	info, err := os.Stat(realTarget)
	if err != nil {
		if os.IsNotExist(err) {
			return "", "", ErrNotFound("File not found")
		}
		return "", "", ErrInternal("Failed to inspect file")
	}
	if info.IsDir() {
		return "", "", ErrBadRequest("Cannot download a directory")
	}
	if info.Size() > 50*1024*1024 {
		return "", "", ErrBadRequest("File exceeds 50 MB download limit")
	}
	return realTarget, mimeType, nil
}

func handleDownloadWorkspaceFile(state *AppState, w http.ResponseWriter, r *http.Request) {
	rawPath := r.URL.Query().Get("path")
	fullPath, mimeType, err := resolveSafeDownloadFile(state.Config().Cwd, rawPath)
	if err != nil {
		writeError(w, err)
		return
	}

	f, err := os.Open(fullPath)
	if err != nil {
		writeError(w, ErrNotFound("File not found"))
		return
	}
	defer f.Close()

	base := filepath.Base(fullPath)
	encoded := url.PathEscape(base)
	asciiFallback := strings.Map(func(r rune) rune {
		if r >= 0x20 && r <= 0x7e && r != '"' && r != '\\' && r != ';' {
			return r
		}
		return '_'
	}, base)

	w.Header().Set("Content-Type", mimeType)
	w.Header().Set("Content-Disposition", fmt.Sprintf(`attachment; filename="%s"; filename*=UTF-8''%s`, asciiFallback, encoded))
	w.Header().Set("X-Content-Type-Options", "nosniff")
	w.Header().Set("Cache-Control", "no-store")
	w.WriteHeader(http.StatusOK)
	_, _ = io.Copy(w, f)
}
