//! Workload regression suite: application-shaped schemas and queries run
//! through Cypher, checked against references computed in plain Rust, at
//! sizes that cross the incidence-matrix fragment bands. Every connection
//! ends with a clean integrity report (see `support::Checked`).
//!
//! The `*_large` tests cross the 65,536-id bands too; run them with
//! `cargo test --release --test workloads -- --ignored`.

// The shared helpers live one directory up; `#[path]` points `mod` at them.
#[path = "../support/mod.rs"]
mod support;

mod common;
mod hierarchy;
mod orders;
mod reports;
mod upsert;
