//! llmux — multi-account, multi-provider LLM proxy for Claude Code with
//! quota-maximizing scheduling. See `.prd/01-spec.md` and `.prd/02-architecture.md`
//! for the contract this crate implements.

pub mod account_history;
pub mod audio;
pub mod auth;
pub mod auth_cause;
pub mod build_info;
pub mod catalog;
pub mod cli;
pub mod config;
pub mod dashboard;
pub mod dashboard_wire;
pub mod demo;
pub mod event;
pub mod key_usage;
pub mod logging;
pub mod pricing;
pub mod provider;
pub mod proxy;
pub mod routing;
pub mod scheduler;
pub(crate) mod session;
pub mod settings;
pub mod tui;
