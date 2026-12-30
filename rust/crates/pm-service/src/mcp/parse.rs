//! MCP argument decoders, credential checks, and decomposition spec parsers.

mod arguments;
mod children;
mod identity;
mod submission;

pub(super) use arguments::{
    optional_bool, optional_i32, optional_i64, optional_nonempty_str, optional_positive_f64,
    optional_present_str, optional_str, optional_str_list, required_str,
};
pub(super) use children::{
    parse_child_specs, parse_optional_child_specs, parse_refinement_keep_child_id,
};
pub(super) use identity::{
    canonical_member_from_agent, reject_embedded_credentials, resolve_agent_id, validate_task_id,
};
pub use submission::validate_token_usage;
pub(super) use submission::{
    sanitize_compiler_observation, validate_paired_submission, validate_submission_id_str,
    MAX_COMPILER_OBSERVATION_BYTES, MAX_TOKEN_COUNT,
};
