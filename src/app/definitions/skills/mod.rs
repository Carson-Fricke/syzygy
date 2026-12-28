//! App skills supplied when the operator has no saved version.
pub const ARCHITECTURE: &str = "codebase-architecture-review";
pub const DIMENSIONS: [&str; 6] = [
    "interface_clarity",
    "implementation_readability",
    "duplicate_logic",
    "dependency_inversion",
    "interface_segregation",
    "dead_code",
];
pub const BUILTINS: &[(&str, &str)] = &[(
    ARCHITECTURE,
    include_str!("codebase-architecture-review.md"),
)];
