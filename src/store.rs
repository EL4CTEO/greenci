//! What a run leaves on disk: a record of every job and step, the log of
//! each step, and the snapshots that let a job resume from a step.
//!
//! Everything lives under [`util::data_dir`], never inside the repository.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::util::{self, Os};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Conclusion {
    Success,
    Failure,
    Cancelled,
    Skipped,
}

impl Conclusion {
    pub const fn as_str(self) -> &'static str {
        match self {
            Conclusion::Success => "success",
            Conclusion::Failure => "failure",
            Conclusion::Cancelled => "cancelled",
            Conclusion::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobResult {
    Success,
    Failure,
    Cancelled,
    Skipped,
    /// The job needs an OS or a tool this machine cannot provide. It did
    /// not run, and greenci says so instead of pretending.
    Unsupported,
}

impl JobResult {
    pub const fn as_str(self) -> &'static str {
        match self {
            JobResult::Success => "success",
            JobResult::Failure => "failure",
            JobResult::Cancelled => "cancelled",
            JobResult::Skipped => "skipped",
            JobResult::Unsupported => "unsupported",
        }
    }

    /// The value of `needs.<job>.result`. GitHub has no "unsupported".
    pub const fn needs_result(self) -> &'static str {
        match self {
            JobResult::Unsupported => "skipped",
            other => other.as_str(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
    Running,
    Success,
    Failure,
    Cancelled,
    /// No job could run here, so there is nothing to call a success.
    Nothing,
}

impl RunStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            RunStatus::Running => "running",
            RunStatus::Success => "success",
            RunStatus::Failure => "failure",
            RunStatus::Cancelled => "cancelled",
            RunStatus::Nothing => "nothing",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepKind {
    Run,
    Uses,
    Post,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Annotation {
    /// `error`, `warning` or `notice`.
    pub level: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepRecord {
    /// Position in the job, counting from 0. Post steps continue the count.
    pub index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    pub kind: StepKind,
    /// Line of the step in the workflow file; 0 for post steps.
    pub line: usize,
    /// Result before `continue-on-error`; `None` while it runs.
    pub outcome: Option<Conclusion>,
    pub conclusion: Option<Conclusion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    /// Log file, relative to the job directory.
    pub log: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub annotations: Vec<Annotation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRecord {
    /// Unique in the run: the job id, plus `.N` for matrix jobs.
    pub key: String,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub matrix: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_file: Option<String>,
    /// Position in the matrix, from 0, and the matrix size.
    pub index: usize,
    pub total: usize,
    /// Directory number of the job inside the run.
    pub number: usize,
    pub backend: String,
    pub os: Option<Os>,
    pub result: Option<JobResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default)]
    pub outputs: IndexMap<String, String>,
    pub started_at: u64,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
    #[serde(default)]
    pub steps: Vec<StepRecord>,
}

impl JobRecord {
    pub fn first_failed_step(&self) -> Option<&StepRecord> {
        self.steps.iter().find(|s| {
            matches!(s.outcome, Some(Conclusion::Failure | Conclusion::Cancelled)) || s.outcome.is_none()
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub id: String,
    pub repo: PathBuf,
    /// Workflow file, relative to the repository.
    pub workflow: String,
    pub workflow_name: String,
    pub event: String,
    #[serde(default)]
    pub event_payload: Value,
    #[serde(default)]
    pub inputs: Map<String, Value>,
    pub attempt: u32,
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub status: RunStatus,
    /// The command-line choices that shaped the run, replayed by `rerun`.
    #[serde(default)]
    pub options: Value,
    pub jobs: Vec<JobRecord>,
}

impl RunRecord {
    pub fn job(&self, key: &str) -> Option<&JobRecord> {
        self.jobs.iter().find(|j| j.key == key)
    }

    /// Jobs matching what a person typed: a key (`test.2`), a job id
    /// (`test`, every matrix leg) or a display name.
    pub fn select_jobs(&self, selector: &str) -> Vec<&JobRecord> {
        self.jobs.iter().filter(|j| j.key == selector || j.id == selector || j.name == selector).collect()
    }
}

/// Everything a job needs to pick up again at a given step.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Snapshot {
    /// The step this state is ready to run.
    pub next_step: usize,
    pub env: IndexMap<String, String>,
    pub path: Vec<String>,
    pub steps: Map<String, Value>,
    pub failed: bool,
    #[serde(default)]
    pub posts: Vec<Value>,
    #[serde(default)]
    pub checkouts: Vec<Value>,
    /// Hash of the steps before `next_step`; a resume is only valid when
    /// they have not changed.
    #[serde(default)]
    pub fingerprint: String,
}

#[derive(Debug, Clone)]
pub struct Store {
    pub home: PathBuf,
    pub repo: PathBuf,
    pub repo_key: String,
}

impl Store {
    pub fn new(repo: &Path) -> Self {
        Self::at(util::data_dir(), repo)
    }

    pub fn at(home: PathBuf, repo: &Path) -> Self {
        let canonical = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
        let name =
            canonical.file_name().map_or_else(|| "repo".to_string(), |n| n.to_string_lossy().into_owned());
        let repo_key = format!("{}-{}", util::slug(&name), util::short_hash(&canonical.to_string_lossy()));
        Self { home, repo: repo.to_path_buf(), repo_key }
    }

    pub fn runs_dir(&self) -> PathBuf {
        self.home.join("runs").join(&self.repo_key)
    }

    pub fn run_dir(&self, run: &str) -> PathBuf {
        self.runs_dir().join(run)
    }

    pub fn job_dir(&self, run: &str, number: usize) -> PathBuf {
        self.run_dir(run).join("jobs").join(number.to_string())
    }

    pub fn artifacts_dir(&self, run: &str) -> PathBuf {
        self.run_dir(run).join("artifacts")
    }

    /// Short on purpose: workspaces hold deep trees and Windows paths have
    /// a length limit.
    pub fn work_dir(&self, run: &str, number: usize) -> PathBuf {
        self.home.join("w").join(run).join(number.to_string())
    }

    pub fn actions_dir(&self) -> PathBuf {
        self.home.join("actions")
    }

    pub fn tools_dir(&self, os: Os) -> PathBuf {
        self.home.join("tools").join(os.label())
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.home.join("cache").join(&self.repo_key)
    }

    pub fn save(&self, record: &RunRecord) -> Result<()> {
        let path = self.run_dir(&record.id).join("run.json");
        let json = serde_json::to_vec_pretty(record)?;
        util::write_atomic(&path, &json).with_context(|| format!("writing {}", path.display()))
    }

    pub fn load(&self, run: &str) -> Result<RunRecord> {
        let path = self.run_dir(run).join("run.json");
        let text =
            fs::read_to_string(&path).with_context(|| format!("no run '{run}' for this repository"))?;
        serde_json::from_str(&text).with_context(|| format!("{} is damaged", path.display()))
    }

    /// Run ids, oldest first.
    pub fn list(&self) -> Vec<String> {
        let mut ids: Vec<String> = fs::read_dir(self.runs_dir())
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|e| e.path().join("run.json").is_file())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        ids.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
        ids
    }

    /// The run a command means: the one named, or the latest.
    pub fn resolve(&self, run: Option<&str>) -> Result<RunRecord> {
        match run {
            Some(id) => self.load(id),
            None => match self.list().last() {
                Some(id) => self.load(id),
                None => bail!("no runs yet for this repository; start one with 'greenci run'"),
            },
        }
    }

    pub fn save_snapshot(&self, run: &str, number: usize, snapshot: &Snapshot) -> Result<()> {
        let path = self.job_dir(run, number).join("state").join(format!("{}.json", snapshot.next_step));
        util::write_atomic(&path, &serde_json::to_vec(snapshot)?)?;
        Ok(())
    }

    pub fn load_snapshot(&self, run: &str, number: usize, next_step: usize) -> Option<Snapshot> {
        let path = self.job_dir(run, number).join("state").join(format!("{next_step}.json"));
        serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
    }

    /// Deletes all but the newest `keep` runs, with their workspaces and
    /// containers. Returns the ids removed.
    pub fn prune(&self, keep: usize) -> Vec<String> {
        let ids = self.list();
        let remove = ids.len().saturating_sub(keep);
        let removed: Vec<String> = ids.into_iter().take(remove).collect();
        for id in &removed {
            self.remove_run(id);
        }
        removed
    }

    pub fn remove_run(&self, id: &str) {
        crate::backend::remove_run(&container_prefix(id));
        let _ = util::remove_tree(&self.home.join("w").join(id));
        let _ = util::remove_tree(&self.run_dir(id));
    }
}

/// Containers of a run all start with this.
pub fn container_prefix(run: &str) -> String {
    format!("greenci-{run}-")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str) -> RunRecord {
        RunRecord {
            id: id.to_string(),
            repo: PathBuf::from("."),
            workflow: ".github/workflows/ci.yml".into(),
            workflow_name: "CI".into(),
            event: "push".into(),
            event_payload: Value::Null,
            inputs: Map::new(),
            attempt: 1,
            started_at: 1,
            finished_at: None,
            status: RunStatus::Running,
            options: Value::Null,
            jobs: Vec::new(),
        }
    }

    #[test]
    fn save_load_list_prune() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::at(home.path().to_path_buf(), Path::new("."));
        assert!(store.resolve(None).is_err());
        for id in ["a1", "a2", "b10", "z9"] {
            store.save(&record(id)).unwrap();
        }
        assert_eq!(store.list(), ["a1", "a2", "z9", "b10"]);
        assert_eq!(store.resolve(None).unwrap().id, "b10");
        assert_eq!(store.resolve(Some("a2")).unwrap().id, "a2");
        assert!(store.resolve(Some("nope")).is_err());
        assert_eq!(store.prune(1), ["a1", "a2", "z9"]);
        assert_eq!(store.list(), ["b10"]);
    }

    #[test]
    fn snapshots() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::at(home.path().to_path_buf(), Path::new("."));
        let snapshot = Snapshot { next_step: 3, failed: true, ..Snapshot::default() };
        store.save_snapshot("r", 1, &snapshot).unwrap();
        assert!(store.load_snapshot("r", 1, 3).unwrap().failed);
        assert!(store.load_snapshot("r", 1, 4).is_none());
    }
}
