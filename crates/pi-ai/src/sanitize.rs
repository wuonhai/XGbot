//! Unicode lone surrogate sanitization matching `pi-mono/packages/ai/src/utils/sanitize-unicode.ts`.

fn parse_hex4(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 4 {
        return None;
    }
    let s = std::str::from_utf8(&bytes[..4]).ok()?;
    u16::from_str_radix(s, 16).ok()
}

fn is_high_surrogate(code: u16) -> bool {
    (0xD800..=0xDBFF).contains(&code)
}

fn is_low_surrogate(code: u16) -> bool {
    (0xDC00..=0xDFFF).contains(&code)
}

/// Removes unpaired escaped Unicode surrogate sequences (`\uD800`-`\uDFFF` without a matching pair)
/// while preserving valid surrogate pairs (such as emoji), escaped backslashes, and all valid UTF-8 text.
pub fn sanitize_surrogates(text: &str) -> String {
    if !text.contains("\\u") && !text.contains("\\U") {
        return text.to_string();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'\\' {
            // Count consecutive backslashes to distinguish escaped `\\uD83D` (even) from `\uD83D` (odd)
            let start_slashes = i;
            while i < bytes.len() && bytes[i] == b'\\' {
                i += 1;
            }
            let slash_count = i - start_slashes;
            if slash_count % 2 == 1 && i + 5 <= bytes.len() && bytes[i] == b'u' {
                if let Some(code) = parse_hex4(&bytes[i + 1..i + 5]) {
                    if is_high_surrogate(code) {
                        // Check if immediately followed by a low surrogate escape `\uDC00`..`\uDFFF`
                        let next_pos = i + 5;
                        if next_pos + 6 <= bytes.len()
                            && bytes[next_pos] == b'\\'
                            && bytes[next_pos + 1] == b'u'
                        {
                            if let Some(low) = parse_hex4(&bytes[next_pos + 2..next_pos + 6]) {
                                if is_low_surrogate(low) {
                                    // Preserve preceding backslashes + valid surrogate pair
                                    out.push_str(&text[start_slashes..next_pos + 6]);
                                    i = next_pos + 6;
                                    continue;
                                }
                            }
                        }
                        // Unpaired high surrogate: keep any even prefix backslashes, drop `\uXXXX`
                        out.push_str(&text[start_slashes..i - 1]);
                        i += 5;
                        continue;
                    } else if is_low_surrogate(code) {
                        // Unpaired low surrogate: keep any even prefix backslashes, drop `\uXXXX`
                        out.push_str(&text[start_slashes..i - 1]);
                        i += 5;
                        continue;
                    }
                }
            }
            out.push_str(&text[start_slashes..i]);
            continue;
        }

        let ch = text[i..].chars().next().expect("valid utf8 char");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

/// Removes unpaired UTF-16 surrogate code units from a UTF-16 slice and decodes to valid UTF-8.
pub fn sanitize_utf16_surrogates(units: &[u16]) -> String {
    let mut filtered = Vec::with_capacity(units.len());
    let mut i = 0usize;
    while i < units.len() {
        let code = units[i];
        if is_high_surrogate(code) {
            if let Some(&next) = units.get(i + 1) {
                if is_low_surrogate(next) {
                    filtered.push(code);
                    filtered.push(next);
                    i += 2;
                    continue;
                }
            }
            // Drop unpaired high surrogate
            i += 1;
        } else if is_low_surrogate(code) {
            // Drop unpaired low surrogate
            i += 1;
        } else {
            filtered.push(code);
            i += 1;
        }
    }
    String::from_utf16(&filtered).expect("filtered UTF-16 is valid")
}
