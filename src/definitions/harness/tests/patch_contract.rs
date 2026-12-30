use syzygy_harness::codex::edit as patch;
#[test]
fn the_tool_is_offered_as_codex_offers_it() {
    assert_eq!(patch::NAME, "apply_patch");
    assert_eq!(
        patch::FREEFORM_DESCRIPTION,
        "The `apply_patch` tool can be used to edit files. This is a FREEFORM tool, so do not wrap the patch in JSON."
    );
    assert!(patch::GRAMMAR.starts_with("start: begin_patch hunk+ end_patch\n"));
    assert!(patch::GRAMMAR.ends_with("%import common.LF\n"));
    assert_eq!(
        syzygy_harness::patch_output::DECLINED,
        "patch rejected by user"
    );
}
