//! Library surface for the dataforseo-proxy binary and its tests.
//!
//! Modules follow plan §6.1 one file per module, so later beads own their
//! files without reshuffling imports.

pub mod backup;
pub mod config;
pub mod http;
pub mod ledger;
pub mod money;
pub mod reconcile;
pub mod request;
pub mod store;
pub mod upstream;
