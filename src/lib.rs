// Embedded SurrealDB startup futures exceed the default query depth on Rust 1.95.
#![recursion_limit = "256"]

pub mod cli;
pub mod commands;
pub mod config;
pub mod daemon;
pub mod database;
pub mod embedding;
pub mod extractor;
pub mod indexer;
pub mod install;
pub mod llm;
pub mod mcp;
pub mod model;
pub mod progress;
pub mod runtime;
pub mod search;
pub mod tags;
pub mod text;
