mod support;
use runtime::engine::configuration::{Capability, Declaration};
use serde_json::json;

#[test]
fn generic_tools_advertise_and_perform_unversioned_writes() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("existing.txt");
    std::fs::write(&file, "before").unwrap();
    let registry = support::registries(dir.path());
    let mut ctx = support::context();
    for (name, args, expected, property) in [
        (
            "write_file",
            json!({"file_path":file,"content":"one one"}),
            "one one",
            "content",
        ),
        (
            "edit_file",
            json!({"file_path":file,"old_string":"one","new_string":"two","replace_all":true}),
            "two two",
            "replace_all",
        ),
    ] {
        let tool = registry.system[&Capability::WriteFiles]
            .iter()
            .find(|tool| tool.declaration.name() == name)
            .unwrap();
        let Declaration::Function {
            description,
            schema,
            ..
        } = &tool.declaration
        else {
            panic!()
        };
        assert!(!description.contains("Read"));
        assert!(schema["properties"].get(property).is_some());
        assert_eq!(schema["additionalProperties"], false);
        ctx.tool = name.into();
        let result = tool.handler.call(&ctx, args.as_object().unwrap()).unwrap();
        assert!(result.ok, "{:?}", result.failure);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), expected);
        assert_eq!(result.effects.len(), 1);
    }
}

#[test]
fn an_approval_race_returns_reread_guidance_and_preserves_the_concurrent_edit() {
    use syzygy_local_tools::Approval;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("existing.txt");
    std::fs::write(&file, "before").unwrap();
    let mut setup = support::claude_setup(dir.path(), dir.path());
    setup.approve = std::sync::Arc::new(|action: Approval<'_>| {
        let Approval::Edit { path, .. } = action else {
            panic!()
        };
        std::fs::write(path, "concurrent")?;
        Ok(true)
    });
    let args = json!({"file_path":file,"old_string":"before","new_string":"after"});
    let outcome = syzygy_harness::claude_code::edit(&setup, args.as_object().unwrap());
    assert!(outcome.failure.unwrap().message.contains("Read it again"));
    assert_eq!(std::fs::read_to_string(file).unwrap(), "concurrent");
}
