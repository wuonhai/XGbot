package ai

import (
	"bytes"
	"io"
	"strings"
)

// ParseSSE incrementally parses Server-Sent Events from r, handling arbitrary chunk boundaries,
// LF/CRLF/CR line endings, comments, multi-line data fields, and arbitrarily long lines without
// hitting bufio.Scanner token limits.
func ParseSSE(r io.Reader, onEvent func(event, data string) error) error {
	if r == nil {
		return nil
	}
	var (
		buf           = make([]byte, 8192)
		pendingLine   bytes.Buffer
		skipLeadingLF bool
		firstLine     = true

		eventName string
		dataLines []string
	)

	flush := func() error {
		if eventName == "" && len(dataLines) == 0 {
			return nil
		}
		ev := eventName
		data := strings.Join(dataLines, "\n")
		eventName = ""
		dataLines = dataLines[:0]
		if onEvent != nil {
			return onEvent(ev, data)
		}
		return nil
	}

	processLine := func(line string) error {
		if firstLine {
			firstLine = false
			line = strings.TrimPrefix(line, "\xef\xbb\xbf")
		}
		if line == "" {
			return flush()
		}
		if strings.HasPrefix(line, ":") {
			return nil
		}
		var field, value string
		if idx := strings.IndexByte(line, ':'); idx >= 0 {
			field = line[:idx]
			value = line[idx+1:]
			if strings.HasPrefix(value, " ") {
				value = value[1:]
			}
		} else {
			field = line
			value = ""
		}
		switch field {
		case "event":
			eventName = value
		case "data":
			dataLines = append(dataLines, value)
		}
		return nil
	}

	for {
		n, readErr := r.Read(buf)
		if n > 0 {
			chunk := buf[:n]
			start := 0
			if skipLeadingLF {
				skipLeadingLF = false
				if chunk[0] == '\n' {
					start = 1
				}
			}
			for i := start; i < len(chunk); {
				b := chunk[i]
				if b != '\r' && b != '\n' {
					i++
					continue
				}
				pendingLine.Write(chunk[start:i])
				line := pendingLine.String()
				pendingLine.Reset()
				if err := processLine(line); err != nil {
					return err
				}
				if b == '\r' {
					if i+1 == len(chunk) {
						skipLeadingLF = true
					} else if chunk[i+1] == '\n' {
						i++
					}
				}
				i++
				start = i
			}
			if start < len(chunk) {
				pendingLine.Write(chunk[start:])
			}
		}

		if readErr != nil {
			if readErr == io.EOF {
				if pendingLine.Len() > 0 {
					line := pendingLine.String()
					pendingLine.Reset()
					if err := processLine(line); err != nil {
						return err
					}
				}
				return flush()
			}
			return readErr
		}
	}
}
