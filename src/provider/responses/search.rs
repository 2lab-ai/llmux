//! The provider's own web search, told as Anthropic's `web_search` tool tells it.

use serde_json::{json, Value};

/// Starts the id of every block written here. Anthropic knows nothing of these
/// searches, so [`crate::provider::anthropic::strip_foreign_thinking`] takes
/// them out of a conversation that goes back to Claude.
pub(crate) const SEARCH_ID_PREFIX: &str = "srvtoolu_llmux_";

#[derive(Debug)]
pub(super) struct Search {
    /// The output item it came as, and the event that ended it.
    pub(super) item: usize,
    pub(super) received: u64,
    /// It can also fail, or the answer ends in the middle of it.
    pub(super) completed: bool,
    /// A `server_tool_use` and its `web_search_tool_result`.
    pub(super) blocks: [Value; 2],
    /// The position of the block it was written in front of.
    pub(super) before: Option<usize>,
}

impl Search {
    /// `None` for `open_page` and `find_in_page`: they go on in a page that a
    /// search found.
    pub(super) fn read(item: usize, received: u64, value: &Value) -> Option<Self> {
        let (action, status) = (&value["action"], value["status"].as_str());
        let completed = status == Some("completed");
        // A call can end before it has an action.
        let search = match action["type"].as_str() {
            Some(kind) => kind == "search",
            None => status.is_some() && !completed,
        };
        if value["type"] != "web_search_call" || !search {
            return None;
        }
        // Anthropic's ids have letters, digits and `_` only.
        let id = value["id"].as_str().unwrap_or_default();
        let id = id.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
        let id = format!("{SEARCH_ID_PREFIX}{item}_{id}");
        let pages = action["sources"].as_array().into_iter().flatten();
        let content = if completed {
            pages.filter_map(page).collect()
        } else {
            json!({"type": "web_search_tool_result_error", "error_code": "unavailable"})
        };
        Some(Self {
            item,
            received,
            completed,
            blocks: [
                json!({"type": "server_tool_use", "id": id, "name": "web_search",
                       "input": {"query": query(action)}}),
                json!({"type": "web_search_tool_result", "tool_use_id": id, "content": content}),
            ],
            before: None,
        })
    }
}

fn page(source: &Value) -> Option<Value> {
    let url = source["url"].as_str()?;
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
