use super::{GUTTER, MAX_COLUMN, column_width, markdown_blocks};
use gpui::px;

#[test]
fn status_marks_copy_the_original_emoji_and_preserve_code_and_sequences() {
    let text = "✅ Pass 👩🏽‍💻 • ❌ 🟡 ⚠️ and `✅`";
    let tree = markdown::to_mdast(text, &markdown::ParseOptions::gfm()).unwrap();
    let mut plain = super::inline::Plain::default();
    super::inline::Line::parse(&tree.children().unwrap()[0], 0, &mut plain).unwrap();
    assert_eq!(plain.text, "✓ Pass 👩🏽‍💻 • ✕ ● ⚠ and ✅");
    assert_eq!(
        plain.copy(0..plain.text.len()).unwrap(),
        "✅ Pass 👩🏽‍💻 • ❌ 🟡 ⚠️ and ✅"
    );
    let mark = plain.text.find('●').unwrap();
    assert_eq!(plain.copy(mark..mark + '●'.len_utf8()).unwrap(), "🟡");
}

#[test]
fn chat_column_reflows_continuously_below_the_width_cap() {
    let threshold = MAX_COLUMN + GUTTER * 2.;
    assert_eq!(column_width(threshold + px(100.)), MAX_COLUMN);
    assert_eq!(column_width(threshold), MAX_COLUMN);
    assert_eq!(column_width(threshold - px(1.)), MAX_COLUMN - px(1.));
    assert_eq!(column_width(px(420.)), px(420.) - GUTTER * 2.);
    assert_eq!(column_width(px(200.)), px(156.));
    assert_eq!(column_width(px(0.)), px(0.));
}

#[test]
fn partial_fences_render_while_the_stream_is_open() {
    for mark in ["```", "'''"] {
        let blocks = markdown_blocks(&format!("Start\n\n{mark}text\nfirst\nsecond"));
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[1].text.as_ref(), "```text\nfirst\nsecond");
        let blocks = markdown_blocks(&format!("{mark}text\nhello\n{mark}\n\nDone"));
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[1].text.as_ref(), "Done");
    }
    let source = "```python\n'''text\nunchanged\n'''\n```";
    assert_eq!(markdown_blocks(source)[0].text.as_ref(), source);
}

#[test]
fn markdown_spaces_blocks_without_separating_lists_tables_or_fences() {
    let source = "Intro ✓\n\n## Next\n\nDetails\n\n1. One\n2. Two\n\n\
                  ```rust\nfn f() {\n\n}\n```\n\nA | B\n--- | ---\n1 | 2";
    let blocks = markdown_blocks(source);
    assert_eq!(blocks.len(), 6);
    assert_eq!(blocks[0].gap, px(0.));
    assert!(blocks[1].gap > blocks[2].gap);
    assert!(blocks[2].gap > px(0.));
    assert_eq!(blocks[3].text.trim_end_matches('\n'), "1. One\n2. Two");
    assert_eq!(blocks[4].text.as_ref(), "```rust\nfn f() {\n\n}\n```");
    assert_eq!(blocks[5].text.as_ref(), "A | B\n--- | ---\n1 | 2");
}

#[test]
fn markdown_preserves_code_indentation_and_reference_links() {
    assert_eq!(
        markdown_blocks("Start\n\n    code")[1].text.as_ref(),
        "    code"
    );
    let linked = "See [guide][g].\n\n[g]: https://example.org";
    assert_eq!(markdown_blocks(linked)[0].text.as_ref(), linked);
}

#[test]
fn formatted_first_cell_without_leading_pipe_stays_in_table() {
    let table = "Change | Benefit\n---|---\n`engine/read.rs` | clearer\n**Next** | ✅";
    let source = format!("Start\n\n{table}\n\nNext paragraph.");
    let blocks = markdown_blocks(&source);
    assert_eq!(blocks.len(), 3);
    assert_eq!(blocks[1].text.as_ref(), table);
    assert_eq!(blocks[2].text.as_ref(), "Next paragraph.");
}

#[test]
fn incremental_markdown_matches_whole_document_at_stream_boundaries() {
    let mut doc = super::Markdown::default();
    for source in [
        "Before\n\nA | B\n---|---\n`read.rs` | 🪐\n**More** | Y\n\nEnd",
        "Intro ✓\n\n## Next\n\nDetails\n\n1. One\n2. Two\n\n\
         \x20  body\n\n3. Three\n\n~~~rust\nfn f() {\n\n}\n~~~\n\nA | B\n--- | ---\n1 | 2",
        "Prologue\n\nTitle\n-----\n\n> quoted\n> text\n\n- [x] check\n- [ ] later",
        "See [guide][g].\n\nText.\n\n[g]: https://example.invalid\n\nDone",
        "First\r\n\r\nSecond\r\n\r\n'''text\nmore\n'''\n\nDone",
        "\n\n  indented\n\n    code\n\n    more",
        "A\n\n---\n\n* group\n\n* second\n\n* third\n\nTail",
    ] {
        for (i, _) in source
            .char_indices()
            .chain(std::iter::once((source.len(), ' ')))
        {
            let partial = &source[..i];
            assert_eq!(doc.update(partial), markdown_blocks(partial), "{partial:?}");
        }
    }
    let before = doc.update("First paragraph\n\nSecond paragraph")[0]
        .text
        .clone();
    let after = doc.update("First paragraph\n\nSecond paragraph (continued)");
    assert_eq!(before.as_ptr(), after[0].text.as_ptr());
}
