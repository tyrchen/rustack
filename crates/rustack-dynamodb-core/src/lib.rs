//! DynamoDB core business logic for Rustack.
#![allow(missing_docs, clippy::doc_markdown, clippy::module_name_repetitions)]

pub mod capacity;
pub mod config;
mod coordination;
pub mod error;
pub mod expression;
pub mod handler;
pub mod index;
pub mod partiql;
mod partition;
pub mod provider;
pub mod snapshot;
pub mod state;
pub mod storage;
pub mod stream;
pub mod ttl;
