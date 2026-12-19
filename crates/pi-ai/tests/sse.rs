use pi_ai::{ServerSentEvent, SseDecoder};

fn decode(bytes: &[u8], chunk_size: usize) -> Vec<ServerSentEvent> {
    let mut decoder = SseDecoder::new();
    let mut events = Vec::new();
    for chunk in bytes.chunks(chunk_size) {
        events.extend(decoder.push(chunk));
    }
    events.extend(decoder.end());
    events
}

#[test]
fn gives_the_same_events_for_every_chunking_and_line_ending() {
    for separator in ["\n", "\r\n", "\r"] {
        let text = [
            ": keepalive",
            "event: delta",
            r#"data: {"a":"#,
            r#"data:  "é"}"#,
            "",
            "data: tail",
        ]
        .join(separator);
        let bytes = text.as_bytes();
        for chunk_size in 1..=bytes.len() {
            assert_eq!(
                decode(bytes, chunk_size),
                vec![
                    ServerSentEvent {
                        event: Some("delta".to_string()),
                        data: "{\"a\":\n \"é\"}".to_string(),
                        raw: vec![
                            ": keepalive".to_string(),
                            "event: delta".to_string(),
                            r#"data: {"a":"#.to_string(),
                            r#"data:  "é"}"#.to_string(),
                        ],
                    },
                    ServerSentEvent {
                        event: None,
                        data: "tail".to_string(),
                        raw: vec!["data: tail".to_string()],
                    },
                ],
                "separator={separator:?}, chunk_size={chunk_size}"
            );
        }
    }
}

#[test]
fn does_not_end_an_event_at_crlf_split_across_chunks() {
    let mut decoder = SseDecoder::new();
    assert_eq!(decoder.push(b"data: a\r"), Vec::<ServerSentEvent>::new());
    assert_eq!(
        decoder.push(b"\ndata: b\r\n\r\n"),
        vec![ServerSentEvent {
            event: None,
            data: "a\nb".to_string(),
            raw: vec!["data: a".to_string(), "data: b".to_string()],
        }]
    );
}

#[test]
fn does_not_carry_an_empty_event_name_into_next_event() {
    let mut decoder = SseDecoder::new();
    assert_eq!(
        decoder.push(b"event:\n\ndata: x\n\n"),
        vec![ServerSentEvent {
            event: None,
            data: "x".to_string(),
            raw: vec!["data: x".to_string()],
        }]
    );
}

#[test]
fn drops_comment_lines_of_events_without_data() {
    let mut decoder = SseDecoder::new();
    assert_eq!(
        decoder.push(b": ping\n\ndata: x\n\n"),
        vec![ServerSentEvent {
            event: None,
            data: "x".to_string(),
            raw: vec!["data: x".to_string()],
        }]
    );
}
