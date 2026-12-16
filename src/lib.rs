pub mod ad_hoc_dispatch;
pub mod agent;
pub mod analytics;
pub mod api;
pub mod app;
pub mod app_accounts;
pub mod auth;
pub mod background;
pub mod billing;
pub mod bootstrap;
pub mod channels;
pub mod config;
pub mod custom_domains;
pub mod discord;
pub mod domain;
pub(crate) mod duration;
pub mod email;
pub mod error;
pub mod escalation;
pub mod http_client;
pub mod http_outbound;
pub mod i18n;
pub mod intake;
pub mod jobs;
pub mod maintenance_ops;
pub(crate) mod markdown;
pub mod mcp;
pub mod metric_names;
pub mod net;
pub mod notifier;
pub mod oauth;
pub mod observability;
pub mod pagination;
pub mod pipeline;
pub mod public_status;
pub mod quotas;
pub mod request;
pub(crate) mod robots;
pub mod router;
pub mod scheduler;
pub mod security;
#[cfg(test)]
mod site_contract;
pub mod slack;
pub mod storage;
pub mod target_ops;
pub mod targets;
pub mod telegram;
pub mod templates;
pub(crate) mod text;
pub mod web;
pub mod whatsapp;
pub mod worker;

pub use router::{build_app_router, build_app_router_api_only};

/// Declared in the library so both binaries, the tests and the benches run on
/// the allocator the release image does.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;
