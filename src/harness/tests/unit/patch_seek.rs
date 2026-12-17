// Ported from the tests of openai/codex `codex-rs/apply-patch/src/seek_sequence.rs`
// at `rust-v0.179.0` (def35dc), Apache License 2.0, with tests of the
// end-of-file and punctuation passes added.

use super::seek_sequence;

fn to_vec(strings: &[&str]) -> Vec<String> {
    strings.iter().map(ToString::to_string).collect()
}

#[test]
fn test_exact_match_finds_sequence() {
    let lines = to_vec(&["foo", "bar", "baz"]);
    let pattern = to_vec(&["bar", "baz"]);
    assert_eq!(
        seek_sequence(&lines, &pattern, /*start*/ 0, /*eof*/ false,),
        Some(1)
    );
}

#[test]
fn test_rstrip_match_ignores_trailing_whitespace() {
    let lines = to_vec(&["foo   ", "bar\t\t"]);
    // The pattern leaves out the trailing whitespace.
    let pattern = to_vec(&["foo", "bar"]);
    assert_eq!(
        seek_sequence(&lines, &pattern, /*start*/ 0, /*eof*/ false,),
        Some(0)
    );
}

#[test]
fn test_trim_match_ignores_leading_and_trailing_whitespace() {
    let lines = to_vec(&["    foo   ", "   bar\t"]);
    // The pattern leaves out the extra whitespace.
    let pattern = to_vec(&["foo", "bar"]);
    assert_eq!(
        seek_sequence(&lines, &pattern, /*start*/ 0, /*eof*/ false,),
        Some(0)
    );
}

#[test]
fn test_pattern_longer_than_input_returns_none() {
    let lines = to_vec(&["just one line"]);
    let pattern = to_vec(&["too", "many", "lines"]);
    // It must not panic, and finds nothing.
    assert_eq!(
        seek_sequence(&lines, &pattern, /*start*/ 0, /*eof*/ false,),
        None
    );
}

#[test]
fn an_end_of_file_pattern_matches_at_the_end_first() {
    let lines = to_vec(&["x", "end", "x", "end"]);
    let pattern = to_vec(&["x", "end"]);
    assert_eq!(seek_sequence(&lines, &pattern, 0, false), Some(0));
    assert_eq!(seek_sequence(&lines, &pattern, 0, true), Some(2));
}

#[test]
fn typographic_punctuation_matches_its_ascii_form() {
    let lines = to_vec(&["a \u{2013} b \u{201C}q\u{201D}\u{00A0}c"]);
    let pattern = to_vec(&["a - b \"q\" c"]);
    assert_eq!(seek_sequence(&lines, &pattern, 0, false), Some(0));
}

#[test]
fn an_empty_pattern_matches_where_the_search_starts() {
    let lines = to_vec(&["a", "b"]);
    assert_eq!(seek_sequence(&lines, &[], 1, false), Some(1));
}
