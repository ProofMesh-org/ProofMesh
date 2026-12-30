use super::{
    check_child_statement_attributes, check_multi_file_fragment, check_scoped_fragment,
    contains_placeholder_token, expand_skeleton, visible_lean_source,
};

// Keep the original mcp::skeleton::tests names in libtest.
include!("expansion.rs");
include!("scopes.rs");
include!("lexing.rs");
include!("multi_file.rs");
