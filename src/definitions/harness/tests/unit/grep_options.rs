use super::grep_options;
use syzygy_local_tools::search::{GrepOptions, OutputMode};
#[test]
fn grep_options_take_claude_codes_argument_names() {
    let options: GrepOptions = grep_options(
        serde_json::json!({
            "pattern": "p", "path": "src", "glob": "*.rs", "output_mode": "content",
            "-B": 1, "-A": 2, "-C": 3, "context": 4, "-n": false, "-i": true, "-o": true,
            "type": "rust", "head_limit": 5, "offset": 6, "multiline": true,
        })
        .as_object()
        .unwrap()
        .clone(),
    )
    .unwrap();
    assert_eq!(options.output_mode, OutputMode::Content);
    assert_eq!(
        (
            options.before,
            options.after,
            options.context_lines,
            options.context
        ),
        (Some(1), Some(2), Some(3), Some(4))
    );
    assert_eq!(options.line_numbers, Some(false));
    assert!(options.case_insensitive && options.only_matching && options.multiline);
    assert_eq!(options.file_type.as_deref(), Some("rust"));
    assert_eq!((options.head_limit, options.offset), (Some(5), Some(6)));
    let defaults: GrepOptions = grep_options(
        serde_json::json!({"pattern": "p"})
            .as_object()
            .unwrap()
            .clone(),
    )
    .unwrap();
    assert_eq!(defaults.output_mode, OutputMode::FilesWithMatches);
}
