//! greenci runs GitHub Actions workflows on the machine it is started on.

pub mod action;
pub mod backend;
pub mod cachesvc;
pub mod env;
pub mod expr;
pub mod filter;
pub mod glob;
pub mod mcp;
pub mod ops;
pub mod proc;
pub mod report;
pub mod runner;
pub mod store;
pub mod util;
pub mod workflow;
