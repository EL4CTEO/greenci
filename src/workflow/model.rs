use std::fmt;
use std::path::PathBuf;

use indexmap::IndexMap;
use serde_json::Value;

/// A problem in a workflow file, pointing at the line that caused it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub file: PathBuf,
    /// 1-based; 0 when the problem is not tied to a line.
    pub line: usize,
    pub message: String,
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let file = self.file.to_string_lossy().replace('\\', "/");
        if self.line > 0 {
            write!(f, "{file}:{}: {}", self.line, self.message)
        } else {
            write!(f, "{file}: {}", self.message)
        }
    }
}

impl std::error::Error for Diagnostic {}

/// Fields that may hold `${{ }}` stay as raw [`Value`]s and strings here;
/// they are evaluated when the job that owns them runs, because that is
/// when their contexts exist.
#[derive(Debug, Clone, Default)]
pub struct Workflow {
    pub path: PathBuf,
    pub name: Option<String>,
    /// Event name to its configuration (`null` when it has none).
    pub events: IndexMap<String, Value>,
    pub env: Value,
    pub defaults: Defaults,
    pub jobs: IndexMap<String, Job>,
}

impl Workflow {
    /// The name shown in listings: `name:` or the file name.
    pub fn display_name(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.file_name())
    }

    pub fn file_name(&self) -> String {
        self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }

    /// Jobs in an order where every job comes after the ones it needs.
    /// Jobs caught in a cycle are left out; [`super::check`] reports them.
    pub fn job_order(&self) -> Vec<&str> {
        let mut order: Vec<&str> = Vec::with_capacity(self.jobs.len());
        loop {
            let before = order.len();
            for (id, job) in &self.jobs {
                if !order.contains(&id.as_str()) && job.needs.iter().all(|n| order.contains(&n.as_str())) {
                    order.push(id);
                }
            }
            if order.len() == before {
                return order;
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Defaults {
    pub shell: Option<String>,
    pub working_directory: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Job {
    pub id: String,
    pub line: usize,
    pub name: Option<String>,
    pub needs: Vec<String>,
    pub runs_on: Value,
    pub condition: Option<String>,
    pub env: Value,
    pub defaults: Defaults,
    pub steps: Vec<Step>,
    pub strategy: Option<Strategy>,
    pub outputs: IndexMap<String, String>,
    pub continue_on_error: Value,
    pub timeout_minutes: Value,
    pub container: Value,
    pub services: Value,
    /// Set when the job calls a reusable workflow instead of running steps.
    pub uses: Option<String>,
    pub with: Value,
    pub secrets: Value,
}

#[derive(Debug, Clone, Default)]
pub struct Strategy {
    pub matrix: Value,
    pub fail_fast: Value,
    pub max_parallel: Value,
}

#[derive(Debug, Clone, Default)]
pub struct Step {
    pub line: usize,
    pub id: Option<String>,
    pub name: Option<String>,
    pub condition: Option<String>,
    pub uses: Option<String>,
    pub run: Option<String>,
    pub shell: Option<String>,
    pub with: Value,
    pub env: Value,
    pub continue_on_error: Value,
    pub timeout_minutes: Value,
    pub working_directory: Option<String>,
}

impl Step {
    /// What GitHub shows when a step has no `name:`.
    pub fn default_name(&self) -> String {
        if let Some(name) = &self.name {
            return name.clone();
        }
        if let Some(uses) = &self.uses {
            return format!("Run {uses}");
        }
        let first_line = self.run.as_deref().unwrap_or("").lines().next().unwrap_or("").trim();
        format!("Run {first_line}")
    }
}
