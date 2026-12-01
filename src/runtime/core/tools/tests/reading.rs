//! Pages cut from the original token stream join back into the text, and an
//! offset or budget that cannot produce a page says why.

use syzygy_tool_dispatch::{PageError, count_tokens, text_page};

#[test]
fn pages_continue_exactly_and_report_why_they_cannot() {
    let text = "Syzygy pages text on exact token boundaries. ".repeat(40);
    let whole = text_page(&text, 0, 65_536).unwrap();
    assert_eq!(whole.content, text);
    assert_eq!(whole.next, None);
    assert_eq!(whole.total, count_tokens(&text));

    let mut joined = String::new();
    let mut offset = 0;
    loop {
        let page = text_page(&text, offset, 64).unwrap();
        assert!(page.cost <= 64);
        joined.push_str(&page.content);
        match page.next {
            Some(next) => offset = next,
            None => break,
        }
    }
    assert_eq!(joined, text);

    let total = whole.total;
    assert_eq!(
        text_page(&text, total + 1, 64).unwrap_err(),
        PageError::Offset { total }
    );
    assert_eq!(text_page(&text, 0, 0).unwrap_err(), PageError::Character);
    assert!(text_page(&text, 0, usize::MAX).is_ok());
    let crab = "\u{1F980}";
    assert!(count_tokens(crab) > 1);
    assert_eq!(text_page(crab, 1, 64).unwrap_err(), PageError::Split);
}
