//! App skills supplied when the operator has no saved version.
pub const ARCHITECTURE: &str = "codebase-architecture-review";
pub const BUILTINS: &[(&str, &str)] = &[(
    ARCHITECTURE,
    include_str!("codebase-architecture-review.md"),
)];
