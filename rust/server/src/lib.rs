//! The bloodbox server: an HTTP API that records sandboxes and runs their microVMs.

pub mod api;
mod clean_up;
pub mod cli;
pub mod config;
pub mod docker;
pub mod fake;
pub mod firecracker;
mod http;
pub mod live;
pub mod orchestrator;
pub mod outbound;
pub mod preview;
pub mod public_url;
pub mod sandboxes;
mod saving;
mod shell;
pub mod store;
mod terminal;
pub mod web;
