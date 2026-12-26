//! Built-in pure-Rust AWS service implementations hosted directly inside the
//! Rustack gateway.
//!
//! Each module provides a full 9-dimension lifecycle-closed service router,
//! typed state store, reset hook, and hot-snapshot support.

pub(crate) mod apigateway_v1;
pub(crate) mod appconfig;
pub(crate) mod bedrock;
pub(crate) mod bedrock_agent;
pub(crate) mod cognito;
pub(crate) mod cognito_identity;
pub(crate) mod firehose;
pub(crate) mod fis;
pub(crate) mod pipes;
pub(crate) mod route53;
pub(crate) mod scheduler;
pub(crate) mod xray;
