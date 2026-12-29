//! The proxy core (FR1): axum listener, request rewrite + upstream forward,
//! SSE passthrough, optional request logging.

pub mod auto_classifier;
pub mod classify;
pub mod codex_trace;
pub mod forward;
pub(crate) mod gemini_project;
pub(crate) mod genai;
pub mod idle_probe;
pub(crate) mod ingress;
pub mod internal_requests;
pub mod key_view;
pub mod keys;
pub mod logging;
pub mod login;
pub mod plans;
pub mod pool_admin;
pub mod progress;
pub mod raw_io;
pub mod raw_store;
pub mod refresh;
pub mod responses;
pub mod server;
pub mod sse;
pub mod threads;
pub mod uplink;
pub mod usage_archive;
pub mod usage_controls;

#[derive(Debug, thiserror::Error)]
pub enum ProxyError {
    #[error("invalid configuration: {0}")]
    Config(String),
    #[error("failed to bind port {port}: {source}")]
    Bind {
        port: u16,
        #[source]
        source: std::io::Error,
    },
    #[error("upstream error: {0}")]
    Upstream(#[from] reqwest::Error),
    #[error("server io error: {0}")]
    Io(#[from] std::io::Error),
}
