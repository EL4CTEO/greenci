//! Running a workflow: [`schedule`] decides which jobs run and when,
//! [`job`] runs the steps of one job.

mod builtin;
pub mod commands;
pub mod context;
mod job;
mod mask;
mod schedule;
pub mod shell;

use std::sync::Arc;

use anyhow::Result;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use context::RepoInfo;
pub use job::Placement;
pub use job::{StepEnvironment, step_environment};
pub use schedule::{execute, place, typed_inputs};

use crate::proc::Cancel;
use crate::report::Reporter;
use crate::store::{RunRecord, Store};
use crate::workflow::Workflow;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendMode {
    /// Jobs for this OS run on the host, Linux jobs in Docker when it is
    /// there, and the rest is reported as not runnable.
    #[default]
    Auto,
    /// Everything runs on this machine, whatever `runs-on` says.
    Host,
    /// Linux jobs always run in containers, even on a Linux host.
    Docker,
    /// On Windows, Linux jobs run in WSL even when Docker is there.
    Wsl,
}

/// The choices that shape a run. They are stored with the run (secrets
/// excepted) so `rerun` repeats them.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunOptions {
    pub event: String,
    /// Jobs to run, with the jobs they need. Empty means all.
    #[serde(default)]
    pub jobs: Vec<String>,
    #[serde(default)]
    pub backend: BackendMode,
    /// `runs-on` label to container image.
    #[serde(default)]
    pub platforms: IndexMap<String, String>,
    #[serde(skip)]
    pub secrets: IndexMap<String, String>,
    #[serde(default)]
    pub vars: IndexMap<String, String>,
    #[serde(default)]
    pub env: IndexMap<String, String>,
    #[serde(default)]
    pub inputs: Map<String, Value>,
    #[serde(default)]
    pub event_payload: Option<Value>,
    #[serde(default)]
    pub git_ref: Option<String>,
    #[serde(default)]
    pub actor: Option<String>,
    /// Jobs running at once.
    #[serde(default)]
    pub parallel: usize,
    #[serde(default)]
    pub offline: bool,
    /// Show `::debug::` lines and set `runner.debug`.
    #[serde(default)]
    pub debug: bool,
    /// Finished runs to keep for this repository.
    #[serde(default)]
    pub keep: usize,
    /// Check out `HEAD` only, without the uncommitted changes.
    #[serde(default)]
    pub committed: bool,
}

/// How to continue an earlier run instead of starting a new one.
#[derive(Debug, Clone)]
pub struct Resume {
    pub record: RunRecord,
    /// Re-run only this job (key, id or name). `None`: every job that did
    /// not succeed.
    pub job: Option<String>,
    /// Step to restart from (id, name or 1-based number). `None`: the
    /// first step that failed.
    pub from: Option<String>,
}

pub struct Plan {
    pub repo: RepoInfo,
    pub workflow: Workflow,
    pub options: RunOptions,
    pub store: Store,
    pub resume: Option<Resume>,
}

/// Runs a plan to the end and returns its record, which is also on disk.
pub fn run(plan: Plan, reporter: Arc<dyn Reporter>, cancel: Cancel) -> Result<RunRecord> {
    execute(plan, reporter, cancel)
}
