package tools

import "slices"

// These fields point to scalars or a TruncationResult containing only values.
func copyDetail[T any](src *T) *T {
	if src == nil {
		return nil
	}
	v := *src
	return &v
}

func (d ReadToolDetails) CloneToolData() any {
	d.Truncation = copyDetail(d.Truncation)
	return d
}

func (d ShellToolDetails) CloneToolData() any {
	d.Truncation = copyDetail(d.Truncation)
	return d
}

func (d EditDiff) CloneToolData() any {
	d.FirstChangedLine = copyDetail(d.FirstChangedLine)
	return d
}

func (d LsToolDetails) CloneToolData() any {
	d.Truncation = copyDetail(d.Truncation)
	d.EntryLimitReached = copyDetail(d.EntryLimitReached)
	return d
}

func (d FindToolDetails) CloneToolData() any {
	d.Truncation = copyDetail(d.Truncation)
	d.ResultLimitReached = copyDetail(d.ResultLimitReached)
	return d
}

func (d GrepToolDetails) CloneToolData() any {
	d.Truncation = copyDetail(d.Truncation)
	d.MatchLimitReached = copyDetail(d.MatchLimitReached)
	d.LinesTruncated = copyDetail(d.LinesTruncated)
	return d
}

// WebSearchSources holds the source rows in web_search result details.
type WebSearchSources []WebSearchSource
type transcriptHits []transcriptHit

func (s WebSearchSources) CloneToolData() any { return slices.Clone(s) }
func (h transcriptHits) CloneToolData() any   { return slices.Clone(h) }
