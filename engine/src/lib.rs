//! SipQL: a small SQL engine for Parquet and Delta Lake that reads as few bytes as it can.
//!
//! A query goes through `sql` (text to plan), `optimize` (plan to better plan) and `exec`
//! (plan to rows). `store` and `parquet` turn byte ranges into columns, and `delta` finds the
//! files of a table. `engine` ties these together, and `wasm` exposes it to a browser.

pub mod delta;
pub mod engine;
pub mod exec;
pub mod expr;
pub mod optimize;
pub mod parquet;
pub mod plan;
pub mod sql;
pub mod store;
pub mod types;
pub mod wasm;
