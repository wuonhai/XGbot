//go:build !amd64

package simdaccel

// HasAVX2 reports whether Go 1.28 hardware AVX2 SIMD acceleration is active.
func HasAVX2() bool { return false }

// ISAName returns the active SIMD instruction set name for telemetry and benchmarks.
func ISAName() string { return "scalar-generic" }

func findSecretTrigger(b []byte) int         { return findSecretTriggerScalar(b) }
func isAllASCII(b []byte) bool               { return isAllASCIIScalar(b) }
func countUTF8Runes(b []byte) int            { return countUTF8RunesScalar(b) }
func countNonASCIIBytes(b []byte) int        { return countNonASCIIBytesScalar(b) }
func indexByte(b []byte, c byte) int         { return indexByteScalar(b, c) }
func lastIndexByte(b []byte, c byte) int     { return lastIndexByteScalar(b, c) }
func indexLiteral(haystack, needle []byte) int { return indexLiteralScalar(haystack, needle) }
