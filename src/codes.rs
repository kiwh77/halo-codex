//! Stable plugin error codes. Every code returned by halo-codex is declared here
//! exactly once so callers, docs and diagnostics share one vocabulary.

// Account / login
pub const LOGIN_REQUIRED: &str = "codex_login_required";
// Request boundary (rejected before any upstream I/O)
pub const STATELESS_HISTORY_REQUIRED: &str = "codex_stateless_history_required";
pub const RESOURCE_LIMIT: &str = "plugin_resource_limit";
// Upstream transport
pub const HTTP_ERROR: &str = "codex_http_error";
pub const HTTP_CLOSED: &str = "codex_http_closed";
pub const WS_CLOSED: &str = "codex_ws_closed";
pub const UPSTREAM_EVENT_ERROR: &str = "codex_ws_error";
// Stream protocol
pub const INVALID_EVENT: &str = "codex_invalid_event";
pub const TOOL_SEQUENCE: &str = "codex_tool_sequence";
pub const PARTIAL_STREAM: &str = "codex_partial_stream";
pub const INCOMPLETE: &str = "codex_incomplete";
pub const STREAM_DEADLINE: &str = "codex_stream_deadline";
// Images
pub const IMAGE_ERROR: &str = "codex_image_error";
pub const IMAGE_UNCERTAIN: &str = "image_output_uncertain";

pub const CATEGORIES: [&str; 6] = [
    "auth",
    "request",
    "transport",
    "protocol",
    "resource",
    "image",
];

pub const ALL: [&str; 14] = [
    LOGIN_REQUIRED,
    STATELESS_HISTORY_REQUIRED,
    RESOURCE_LIMIT,
    HTTP_ERROR,
    HTTP_CLOSED,
    WS_CLOSED,
    UPSTREAM_EVENT_ERROR,
    INVALID_EVENT,
    TOOL_SEQUENCE,
    INCOMPLETE,
    PARTIAL_STREAM,
    STREAM_DEADLINE,
    IMAGE_ERROR,
    IMAGE_UNCERTAIN,
];

/// Category of a plugin code; upstream codes passed through verbatim map to `"upstream"`.
pub fn category(code: &str) -> &'static str {
    match code {
        LOGIN_REQUIRED => "auth",
        STATELESS_HISTORY_REQUIRED => "request",
        RESOURCE_LIMIT | STREAM_DEADLINE => "resource",
        HTTP_ERROR | HTTP_CLOSED | WS_CLOSED | UPSTREAM_EVENT_ERROR | PARTIAL_STREAM => "transport",
        INVALID_EVENT | TOOL_SEQUENCE | INCOMPLETE => "protocol",
        IMAGE_ERROR | IMAGE_UNCERTAIN => "image",
        _ => "upstream",
    }
}

/// Code table for admin action `errors.codes`.
pub fn table() -> agent2api_wasm_sdk::Value {
    agent2api_wasm_sdk::json!({
        "categories": CATEGORIES,
        "codes": ALL
            .iter()
            .map(|code| agent2api_wasm_sdk::json!({ "code": code, "category": category(code) }))
            .collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_code_is_unique_and_categorized() {
        let mut seen = std::collections::BTreeSet::new();
        for code in ALL {
            assert!(seen.insert(code), "duplicate code {code}");
            assert!(CATEGORIES.contains(&category(code)), "uncategorized {code}");
        }
        assert_eq!(category("rate_limit_exceeded"), "upstream");
    }
}
