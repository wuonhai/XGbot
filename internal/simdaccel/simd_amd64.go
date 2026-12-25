//go:build amd64

package simdaccel

import (
	"math/bits"
	"simd/archsimd"
)

var (
	hasAVX2 = archsimd.X86.AVX2()

	vecDash = archsimd.BroadcastUint8x32('-')
	vecUnd  = archsimd.BroadcastUint8x32('_')
	vecCapA = archsimd.BroadcastUint8x32('A')
	vecCapB = archsimd.BroadcastUint8x32('B')
	vecLowB = archsimd.BroadcastUint8x32('b')
	vec128  = archsimd.BroadcastUint8x32(0x80)
	vecC0   = archsimd.BroadcastUint8x32(0xC0)
)

// HasAVX2 reports whether Go 1.28 hardware AVX2 SIMD acceleration is active.
func HasAVX2() bool { return hasAVX2 }

// ISAName returns the active SIMD instruction set name for telemetry and benchmarks.
func ISAName() string {
	if hasAVX2 {
		return "go1.28-archsimd-avx2-256bit"
	}
	return "scalar-amd64"
}

func findSecretTrigger(b []byte) int {
	if !hasAVX2 || len(b) < 32 {
		return findSecretTriggerScalar(b)
	}
	i := 0
	end := len(b) - 32
	for ; i <= end; i += 32 {
		v := archsimd.LoadUint8x32(b[i:])
		m := v.Equal(vecDash).
			Or(v.Equal(vecUnd)).
			Or(v.Equal(vecCapA)).
			Or(v.Equal(vecCapB)).
			Or(v.Equal(vecLowB))
		if m.Any() {
			return i + m.TrailingZeros()
		}
	}
	if i < len(b) {
		if idx := findSecretTriggerScalar(b[i:]); idx >= 0 {
			return i + idx
		}
	}
	return -1
}

func isAllASCII(b []byte) bool {
	if !hasAVX2 || len(b) < 32 {
		return isAllASCIIScalar(b)
	}
	i := 0
	end := len(b) - 32
	for ; i <= end; i += 32 {
		v := archsimd.LoadUint8x32(b[i:])
		if v.GreaterEqual(vec128).Any() {
			return false
		}
	}
	if i < len(b) {
		return isAllASCIIScalar(b[i:])
	}
	return true
}

func countUTF8Runes(b []byte) int {
	if !hasAVX2 || len(b) < 32 {
		return countUTF8RunesScalar(b)
	}
	cont := 0
	i := 0
	end := len(b) - 32
	for ; i <= end; i += 32 {
		v := archsimd.LoadUint8x32(b[i:])
		m := v.And(vecC0).Equal(vec128)
		cont += bits.OnesCount32(m.ToBits())
	}
	runes := i - cont
	if i < len(b) {
		runes += countUTF8RunesScalar(b[i:])
	}
	return runes
}

func countNonASCIIBytes(b []byte) int {
	if !hasAVX2 || len(b) < 32 {
		return countNonASCIIBytesScalar(b)
	}
	n := 0
	i := 0
	end := len(b) - 32
	for ; i <= end; i += 32 {
		v := archsimd.LoadUint8x32(b[i:])
		n += bits.OnesCount32(v.GreaterEqual(vec128).ToBits())
	}
	if i < len(b) {
		n += countNonASCIIBytesScalar(b[i:])
	}
	return n
}

func indexByte(b []byte, c byte) int {
	if !hasAVX2 || len(b) < 32 {
		return indexByteScalar(b, c)
	}
	target := archsimd.BroadcastUint8x32(c)
	i := 0
	end := len(b) - 32
	for ; i <= end; i += 32 {
		v := archsimd.LoadUint8x32(b[i:])
		m := v.Equal(target)
		if m.Any() {
			return i + m.TrailingZeros()
		}
	}
	if i < len(b) {
		if idx := indexByteScalar(b[i:], c); idx >= 0 {
			return i + idx
		}
	}
	return -1
}

func lastIndexByte(b []byte, c byte) int {
	if !hasAVX2 || len(b) < 32 {
		return lastIndexByteScalar(b, c)
	}
	target := archsimd.BroadcastUint8x32(c)
	i := len(b)
	for i >= 32 {
		i -= 32
		v := archsimd.LoadUint8x32(b[i:])
		m := v.Equal(target)
		if m.Any() {
			mask := m.ToBits()
			// Highest set bit in the 32-bit lane mask corresponds to the rightmost byte match.
			return i + 31 - bits.LeadingZeros32(mask)
		}
	}
	if i > 0 {
		return lastIndexByteScalar(b[:i], c)
	}
	return -1
}

// indexLiteral implements Wojciech Mula's AVX2 first+last byte SIMD substring search
// using Go 1.28 archsimd.Uint8x32.
func indexLiteral(haystack, needle []byte) int {
	n := len(needle)
	if n == 0 {
		return 0
	}
	if n > len(haystack) {
		return -1
	}
	if n == 1 {
		return indexByte(haystack, needle[0])
	}
	if !hasAVX2 || len(haystack)-n+1 < 32 {
		return indexLiteralScalar(haystack, needle)
	}
	firstVec := archsimd.BroadcastUint8x32(needle[0])
	lastVec := archsimd.BroadcastUint8x32(needle[n-1])
	lastOff := n - 1
	limit := len(haystack) - n + 1
	i := 0
	for ; i+32 <= limit; i += 32 {
		vf := archsimd.LoadUint8x32(haystack[i:])
		vl := archsimd.LoadUint8x32(haystack[i+lastOff:])
		mask := vf.Equal(firstVec).And(vl.Equal(lastVec)).ToBits()
		for mask != 0 {
			bit := bits.TrailingZeros32(mask)
			pos := i + bit
			match := true
			for j := 1; j < lastOff; j++ {
				if haystack[pos+j] != needle[j] {
					match = false
					break
				}
			}
			if match {
				return pos
			}
			mask &= mask - 1
		}
	}
	if i < limit {
		if rel := indexLiteralScalar(haystack[i:], needle); rel >= 0 {
			return i + rel
		}
	}
	return -1
}
