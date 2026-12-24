//! What a recorded request says about its conversation: the client's
//! `metadata.user_id` and the tokens of the answer. Metadata only: the bodies
//! are parsed for these fields and dropped.

/// Extract the request body's `metadata.user_id`, if present.
/// A body that is not JSON, or names none, yields `None`.
pub fn user_id_from_request_body(body: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()?
        .get("metadata")?
        .get("user_id")?
        .as_str()
        .map(str::to_string)
}

/// Extract `(input_tokens, output_tokens)` from a persisted response body.
///
/// The non-streaming Anthropic Messages JSON carries a top-level `usage` object
/// (`src/proxy/sse.rs` reads the same shape for the live path). A missing field
/// counts as 0 so a partial/streamed body still folds without error; a non-JSON
/// body yields `(0, 0)`. Metadata only — the body text itself is never retained.
pub(crate) fn tokens_from_response_body(body: &str) -> (u64, u64) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return (0, 0);
    };
    let Some(usage) = value.get("usage") else {
        return (0, 0);
    };
    let input = usage.get("input_tokens").and_then(|v| v.as_u64());
    let output = usage.get("output_tokens").and_then(|v| v.as_u64());
    (input.unwrap_or(0), output.unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_id_extracted_from_metadata_in_request_body() {
        let body = r#"{"model":"claude","metadata":{"user_id":"u-abc"}}"#;
        assert_eq!(user_id_from_request_body(body).as_deref(), Some("u-abc"));
    }

    #[test]
    fn missing_or_non_json_user_id_is_none() {
        assert_eq!(user_id_from_request_body(r#"{"model":"claude"}"#), None);
        assert_eq!(
            user_id_from_request_body(r#"{"metadata":{"other":"x"}}"#),
            None
        );
        assert_eq!(user_id_from_request_body("not json at all {"), None);
        // Non-string user_id is rejected (not coerced).
        assert_eq!(
            user_id_from_request_body(r#"{"metadata":{"user_id":42}}"#),
            None
        );
    }

    #[test]
    fn tokens_parsed_from_response_usage_with_missing_treated_as_zero() {
        assert_eq!(
            tokens_from_response_body(r#"{"usage":{"input_tokens":10,"output_tokens":3}}"#),
            (10, 3)
        );
        // Missing output → 0, not an error.
        assert_eq!(
            tokens_from_response_body(r#"{"usage":{"input_tokens":7}}"#),
            (7, 0)
        );
        // No usage / non-JSON → (0, 0).
        assert_eq!(tokens_from_response_body(r#"{"id":"x"}"#), (0, 0));
        assert_eq!(tokens_from_response_body("garbage"), (0, 0));
    }
}
