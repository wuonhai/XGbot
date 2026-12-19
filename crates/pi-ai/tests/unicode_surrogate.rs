use pi_ai::{sanitize_surrogates, sanitize_utf16_surrogates};

#[test]
fn preserves_valid_emoji_and_multilingual_text() {
    let text = "Test with emoji 🙈 and other characters:\n\
- Monkey emoji: 🙈\n\
- Thumbs up: 👍\n\
- Heart: ❤️\n\
- Thinking face: 🤔\n\
- Rocket: 🚀\n\
- Mixed text: Mario Zechner wann? Wo? Bin grad äußersr eventuninformiert 🙈\n\
- Japanese: こんにちは\n\
- Chinese: 你好\n\
- Mathematical symbols: ∑∫∂√\n\
- Special quotes: \"curly\" 'quotes'";

    assert_eq!(sanitize_surrogates(text), text);
}

#[test]
fn strips_unpaired_utf16_high_and_low_surrogates_while_keeping_valid_pairs() {
    // "Hello " + 🙈 (0xD83D, 0xDE48) + " " + lone high (0xD83D) + " " + lone low (0xDE00) + " World"
    let mut units: Vec<u16> = "Hello ".encode_utf16().collect();
    units.push(0xD83D);
    units.push(0xDE48);
    units.extend(" ".encode_utf16());
    units.push(0xD83D); // lone high
    units.extend(" ".encode_utf16());
    units.push(0xDE00); // lone low
    units.extend(" World".encode_utf16());

    assert_eq!(sanitize_utf16_surrogates(&units), "Hello 🙈   World");
}

#[test]
fn strips_trailing_high_and_leading_low_utf16_surrogates() {
    let mut units = vec![0xDC00u16];
    units.extend("abc".encode_utf16());
    units.push(0xD800);
    assert_eq!(sanitize_utf16_surrogates(&units), "abc");
}

#[test]
fn strips_unpaired_escaped_surrogates_and_preserves_valid_escaped_pairs() {
    // Unpaired high surrogate escape removed
    assert_eq!(sanitize_surrogates(r"Text \uD83D here"), "Text  here");
    // Unpaired low surrogate escape removed
    assert_eq!(sanitize_surrogates(r"Text \uDE48 here"), "Text  here");
    // Valid paired surrogate escapes preserved
    assert_eq!(
        sanitize_surrogates(r"Hello \uD83D\uDE48 World"),
        r"Hello \uD83D\uDE48 World"
    );
    // Double-escaped backslash before \uD83D is literal text, not an escape
    assert_eq!(sanitize_surrogates(r"Literal \\uD83D"), r"Literal \\uD83D");
}
