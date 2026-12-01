//! Server-sent events decode across arbitrary chunk boundaries, and a stream
//! that ends mid-event, carries invalid UTF-8 or grows without bound fails.

use syzygy_provider_projection::{FrameError, SseDecoder};

/// Decode a whole body delivered in `chunks`, as a client reading to the end
/// of a response does.
fn decode<'a>(chunks: impl IntoIterator<Item = &'a [u8]>) -> Result<Vec<String>, FrameError> {
    let mut decoder = SseDecoder::default();
    let mut events = Vec::new();
    for chunk in chunks {
        decoder.push(chunk)?;
        while let Some(event) = decoder.next_event(false)? {
            events.push(event);
        }
    }
    while let Some(event) = decoder.next_event(true)? {
        events.push(event);
    }
    decoder.finish()?;
    assert!(decoder.is_complete(), "the stream ended inside an event");
    Ok(events)
}

#[test]
fn events_decode_across_split_characters_comments_and_line_endings() {
    let body = ": keepalive\r\ndata: 🧠\r\ndata: second\r\n\r\ndata: [DONE]\r\r".as_bytes();
    let bytewise = decode(body.chunks(1)).unwrap();
    assert_eq!(bytewise, ["🧠\nsecond", "[DONE]"]);
    assert_eq!(decode([body]).unwrap(), bytewise);
}

#[test]
fn a_stream_ending_mid_event_is_incomplete() {
    let mut decoder = SseDecoder::default();
    decoder.push(b"data: partial").unwrap();
    assert_eq!(decoder.next_event(true).unwrap(), None);
    assert!(!decoder.is_complete());
}

#[test]
fn invalid_or_truncated_utf8_and_unbounded_events_fail() {
    assert_eq!(
        decode([&b"data: \xff\n\n"[..]]),
        Err(FrameError::InvalidUtf8)
    );
    assert_eq!(decode([&b"data: \xf0"[..]]), Err(FrameError::InvalidUtf8));
    let oversized = [b"data: ".as_slice(), &vec![b'x'; 1024 * 1024 + 1]].concat();
    assert!(matches!(
        decode([oversized.as_slice()]),
        Err(FrameError::LineTooLarge | FrameError::EventTooLarge)
    ));
}
