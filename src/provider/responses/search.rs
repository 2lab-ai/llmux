//! The provider's own web search, told as Anthropic's `web_search` tool tells it.

use serde_json::{json, Value};

/// Starts the id of every block written here. Anthropic knows nothing of these
/// searches, so [`crate::provider::anthropic::strip_foreign_thinking`] takes
/// them out of a conversation that goes back to Claude.
pub(crate) const SEARCH_ID_PREFIX: &str = "srvtoolu_llmux_";

/// What a `web_search_call` came to. Empty until it ends.
#[derive(Debug, Default)]
pub(super) struct Search {
    pub(super) completed: bool,
    /// A `server_tool_use` and its `web_search_tool_result`. None for a page
    /// that the model opens: it goes on in what a search found.
    pub(super) blocks: Vec<Value>,
}

impl Search {
    pub(super) fn read(item: usize, value: &Value) -> Self {
        let (action, status) = (&value["action"], value["status"].as_str());
        let completed = status == Some("completed");
        let content = match (action["type"].as_str(), status) {
            (Some("search"), Some("completed")) => {
                let pages = action["sources"].as_array().into_iter().flatten();
                pages.filter_map(page).collect()
            }
            // It failed, or the answer ended in the middle of it.
            (Some("search"), _) | (None, Some(_)) => {
                json!({"type": "web_search_tool_result_error", "error_code": "unavailable"})
            }
            _ => {
                return Self {
                    completed,
                    blocks: Vec::new(),
                }
            }
        };
        // Anthropic's ids have letters, digits and `_` only.
        let id = value["id"].as_str().unwrap_or_default();
        let id = id.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
        let id = format!("{SEARCH_ID_PREFIX}{item}_{id}");
        let blocks = vec![
            json!({"type": "server_tool_use", "id": id, "name": "web_search",
                   "input": {"query": query(action)}}),
            json!({"type": "web_search_tool_result", "tool_use_id": id, "content": content}),
        ];
        Self { completed, blocks }
    }
}

fn page(source: &Value) -> Option<Value> {
    // xAI also lists paths without their site.
    let url = source["url"]
        .as_str()
        .filter(|url| url.starts_with("http"))?;
    let title = source["title"].as_str().filter(|title| !title.is_empty());
    Some(
        json!({"type": "web_search_result", "url": url, "title": title.unwrap_or(url),
               "encrypted_content": "", "page_age": null}),
    )
}

/// One query (xAI) or several (OpenAI).
fn query(action: &Value) -> String {
    if let Some(query) = action["query"].as_str().filter(|query| !query.is_empty()) {
        return query.to_owned();
    }
    let several = action["queries"].as_array().into_iter().flatten();
    several
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("; ")
}
