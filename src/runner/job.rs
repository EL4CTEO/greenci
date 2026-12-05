//! One job, from an empty workspace to its result.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::RunOptions;
use super::commands;
use super::context::RepoInfo;
use super::mask::Masker;
use super::shell;
use crate::action::{self, ActionRef, Metadata, Runs};
use crate::backend::{self, Backend, Docker, DockerSpec, Exec, Host, ServiceSpec};
use crate::cachesvc::{self, CacheService};
use crate::env::EnvMap;
use crate::expr::{self, Contexts, Status};
use crate::proc::{self, Cancel, Exit};
use crate::report::{Event, Reporter};
use crate::store::{
    Annotation, Conclusion, JobRecord, JobResult, RunRecord, Snapshot, StepKind, StepRecord, Store,
    container_prefix,
};
use crate::util::{self, Os};
use crate::workflow::{Job, Step, Workflow};

/// What every job of a run shares.
pub(crate) struct Shared {
    pub store: Store,
    pub run_id: String,
    pub repo: RepoInfo,
    pub workflow: Workflow,
    pub workflow_file: Option<String>,
    pub options: RunOptions,
    pub reporter: Arc<dyn Reporter>,
    pub record: Arc<Mutex<RunRecord>>,
    pub cancel: Cancel,
    pub github: Map<String, Value>,
    pub event_payload: Value,
    /// The local cache service, for actions that cache through GitHub's.
    pub cache: Option<Arc<OnceLock<Option<CacheService>>>>,
}

impl Shared {
    pub fn update_job(&self, key: &str, change: impl FnOnce(&mut JobRecord)) {
        let mut record = self.record.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = record.jobs.iter_mut().find(|j| j.key == key) {
            change(job);
        }
        let _ = self.store.save(&record);
    }

    fn container_cache(&self) -> Option<&CacheService> {
        self.cache
            .as_ref()?
            .get_or_init(|| {
                let dir = self.store.cache_dir().join("service");
                let bridge = if cfg!(target_os = "linux") { backend::bridge_gateway() } else { None };
                cachesvc::sweep(&dir);
                cachesvc::start(dir, bridge).ok()
            })
            .as_ref()
    }
}

/// Where a job runs, decided from `runs-on` and what this machine has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placement {
    Host,
    Docker {
        image: String,
    },
    /// A WSL distribution, for Linux jobs on Windows without Docker.
    Wsl {
        distro: String,
    },
    Unsupported(String),
}

impl Placement {
    pub fn describe(&self) -> String {
        match self {
            Placement::Host => "host".to_string(),
            Placement::Docker { image } => format!("docker {image}"),
            Placement::Wsl { distro } => format!("wsl {distro}"),
            Placement::Unsupported(reason) => reason.clone(),
        }
    }
}

pub(crate) struct JobSpec {
    pub key: String,
    pub number: usize,
    pub job: Job,
    pub name: String,
    pub matrix: Map<String, Value>,
    pub strategy: Value,
    pub needs: Value,
    pub placement: Placement,
    /// Continue an earlier attempt from this step instead of starting over.
    pub resume_from: Option<usize>,
    pub cancel: Cancel,
}

pub(crate) struct JobOutcome {
    pub result: JobResult,
    pub outputs: IndexMap<String, String>,
    /// `continue-on-error` on the job: a failure that does not fail the run.
    pub tolerated: bool,
}

struct Dirs {
    /// Record directory of the job: logs and snapshots.
    job: PathBuf,
    work: PathBuf,
    workspace: PathBuf,
    temp: PathBuf,
    commands: PathBuf,
    tools: PathBuf,
    actions: PathBuf,
}

/// The log of the step that is running.
struct StepIo {
    index: usize,
    file: Option<BufWriter<File>>,
    annotations: Vec<Annotation>,
}

/// The `steps` and `inputs` a list of steps sees. The job has one; every
/// composite action gets its own.
struct Scope {
    steps: Map<String, Value>,
    inputs: Option<Value>,
    /// Environment inherited from the step that called the action.
    env: IndexMap<String, String>,
    action_path: Option<PathBuf>,
    failed: bool,
    top: bool,
}

impl Scope {
    fn top() -> Self {
        Self {
            steps: Map::new(),
            inputs: None,
            env: IndexMap::new(),
            action_path: None,
            failed: false,
            top: true,
        }
    }
}

struct StepResult {
    outcome: Conclusion,
    conclusion: Conclusion,
    outputs: Map<String, Value>,
    exit_code: Option<i32>,
}

/// What a process, or anything standing in for one, produced.
pub(super) struct Completed {
    pub exit: Exit,
    pub outputs: Map<String, Value>,
    pub state: IndexMap<String, String>,
}

impl Completed {
    pub fn ok(outputs: Map<String, Value>) -> Self {
        Self { exit: Exit::Code(0), outputs, state: IndexMap::new() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) enum PostKind {
    Node { dir: PathBuf, script: String },
    CacheSave { key: String, paths: Vec<String> },
}

/// Work an action left for the end of the job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PostAction {
    pub name: String,
    pub kind: PostKind,
    /// The step's `with:`, unevaluated: inputs may hold secrets, and
    /// those are never written to disk.
    pub with: Value,
    pub state: IndexMap<String, String>,
    pub condition: Option<String>,
    #[serde(skip)]
    pub env: Option<IndexMap<String, String>>,
}

/// A checkout the job made, so a re-run can bring the files up to date.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Checkout {
    pub path: String,
    pub git_ref: Option<String>,
    pub depth: u32,
}

enum Target {
    /// Run inside the job's backend.
    Backend { argv: Vec<String>, raw_tail: Option<String>, cwd: PathBuf },
    /// `docker run` an image with the workspace mounted, as Docker
    /// actions expect.
    Image { image: String, entrypoint: Option<String>, args: Vec<String> },
}

pub(super) struct JobRunner {
    pub(super) shared: Arc<Shared>,
    pub(super) spec: JobSpec,
    pub(super) backend: Box<dyn Backend>,
    dirs: Dirs,
    pub(super) ctx: Contexts,
    /// Workflow and job `env:`, plus everything written to `GITHUB_ENV`.
    global_env: IndexMap<String, String>,
    /// `GITHUB_PATH` entries, most recent first.
    path: Vec<String>,
    fixed_env: Vec<(String, String)>,
    masker: Masker,
    failed: bool,
    cancelled: bool,
    pub(super) posts: Vec<PostAction>,
    pub(super) checkouts: Vec<Checkout>,
    next_index: usize,
    deadline: Option<Instant>,
    io: StepIo,
    file_counter: usize,
    /// Set when the job runs on the host but its services run in Docker.
    host_services: Vec<ServiceSpec>,
    network: Option<String>,
    /// What each step's process left running; stopped when the job ends.
    groups: Vec<proc::Group>,
    tracking_id: String,
}

fn string_of(value: &Value, key: &str) -> String {
    value.get(key).map(expr::to_display).unwrap_or_default()
}

fn to_object(map: &IndexMap<String, String>) -> Value {
    Value::Object(map.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect())
}

/// Evaluates a `timeout-minutes` or `continue-on-error` style field.
fn eval_field(value: &Value, ctx: &Contexts) -> Result<Value> {
    Ok(match value {
        Value::String(text) => expr::eval_template(text, ctx)?,
        other => other.clone(),
    })
}

fn minutes(value: &Value) -> Option<Duration> {
    let n = match value {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse().ok()?,
        _ => return None,
    };
    (n > 0.0).then(|| Duration::from_secs_f64(n * 60.0))
}

impl JobRunner {
    pub(super) fn new(shared: Arc<Shared>, spec: JobSpec) -> Result<Self> {
        let store = &shared.store;
        let work = store.work_dir(&shared.run_id, spec.number);
        if spec.resume_from.is_none() {
            util::remove_tree(&work).ok();
        }
        let os = match spec.placement {
            Placement::Docker { .. } | Placement::Wsl { .. } => Os::Linux,
            _ => Os::host(),
        };
        let dirs = Dirs {
            job: store.job_dir(&shared.run_id, spec.number),
            workspace: work.join(&shared.repo.name),
            temp: work.join("_temp"),
            commands: work.join("_temp").join("_runner_file_commands"),
            tools: store.tools_dir(os),
            actions: store.actions_dir(),
            work,
        };
        for dir in [&dirs.job, &dirs.workspace, &dirs.commands, &dirs.tools, &dirs.actions] {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        fs::create_dir_all(dirs.job.join("steps"))?;

        let prefix = format!("{}{}", container_prefix(&shared.run_id), spec.number);
        let services = service_specs(&spec.job.services, &shared, &spec)?;
        let mut job_context = json!({"status": "success"});
        let mut host_services = Vec::new();
        let mut network = None;
        let backend: Box<dyn Backend> = match &spec.placement {
            Placement::Host => {
                if !services.is_empty() {
                    let (net, started) = backend::start_services(&prefix, &services, true)?;
                    job_context["services"] = services_context(&started, &net);
                    network = Some(net);
                    host_services = services;
                }
                Box::new(Host::new())
            }
            Placement::Docker { image } => {
                let container = container_spec(&spec.job.container, &shared, &spec)?;
                let docker = Docker::start(DockerSpec {
                    name: prefix.clone(),
                    image: image.clone(),
                    mounts: vec![
                        (dirs.work.clone(), "/__w".to_string()),
                        (dirs.actions.clone(), "/__a".to_string()),
                        (dirs.tools.clone(), "/opt/hostedtoolcache".to_string()),
                    ],
                    workdir: format!("/__w/{}", shared.repo.name),
                    env: container.env,
                    ports: container.ports,
                    volumes: container.volumes,
                    options: container.options,
                    services,
                })?;
                job_context["container"] = json!({"id": docker.id, "network": docker.network});
                if let Some(net) = &docker.network {
                    job_context["services"] = services_context(&docker.services, net);
                    network = Some(net.clone());
                }
                Box::new(docker)
            }
            Placement::Wsl { distro } => {
                if !services.is_empty() {
                    bail!("service containers need Docker");
                }
                Box::new(backend::Wsl::start(distro, &dirs.temp.join("_wsl"))?)
            }
            Placement::Unsupported(reason) => bail!("{reason}"),
        };

        let event_file = dirs.temp.join("event.json");
        fs::write(&event_file, serde_json::to_vec_pretty(&shared.event_payload)?)?;

        let mut github = shared.github.clone();
        github.insert("job".into(), json!(spec.job.id));
        github.insert("workspace".into(), json!(backend.guest_path(&dirs.workspace)));
        github.insert("event_path".into(), json!(backend.guest_path(&event_file)));
        let runner = json!({
            "os": backend.os().runner_name(),
            "arch": backend.arch(),
            "name": "greenci",
            "environment": "self-hosted",
            "temp": backend.guest_path(&dirs.temp),
            "tool_cache": backend.guest_path(&dirs.tools),
            "debug": if shared.options.debug { "1" } else { "" },
        });

        let mut masker = Masker::default();
        for value in shared.options.secrets.values() {
            masker.add(value);
        }

        let g = |key: &str| github.get(key).map(expr::to_display).unwrap_or_default();
        let mut fixed_env: Vec<(String, String)> = [
            ("CI", "true".to_string()),
            ("GITHUB_ACTIONS", "true".to_string()),
            ("GREENCI", "true".to_string()),
            ("GITHUB_WORKFLOW", g("workflow")),
            ("GITHUB_WORKFLOW_REF", g("workflow_ref")),
            ("GITHUB_RUN_ID", g("run_id")),
            ("GITHUB_RUN_NUMBER", g("run_number")),
            ("GITHUB_RUN_ATTEMPT", g("run_attempt")),
            ("GITHUB_RETENTION_DAYS", g("retention_days")),
            ("GITHUB_JOB", g("job")),
            ("GITHUB_ACTOR", g("actor")),
            ("GITHUB_TRIGGERING_ACTOR", g("triggering_actor")),
            ("GITHUB_REPOSITORY", g("repository")),
            ("GITHUB_REPOSITORY_OWNER", g("repository_owner")),
            ("GITHUB_EVENT_NAME", g("event_name")),
            ("GITHUB_EVENT_PATH", g("event_path")),
            ("GITHUB_WORKSPACE", g("workspace")),
            ("GITHUB_SHA", g("sha")),
            ("GITHUB_REF", g("ref")),
            ("GITHUB_REF_NAME", g("ref_name")),
            ("GITHUB_REF_TYPE", g("ref_type")),
            ("GITHUB_REF_PROTECTED", g("ref_protected")),
            ("GITHUB_HEAD_REF", g("head_ref")),
            ("GITHUB_BASE_REF", g("base_ref")),
            ("GITHUB_SERVER_URL", g("server_url")),
            ("GITHUB_API_URL", g("api_url")),
            ("GITHUB_GRAPHQL_URL", g("graphql_url")),
            ("RUNNER_OS", string_of(&runner, "os")),
            ("RUNNER_ARCH", string_of(&runner, "arch")),
            ("RUNNER_NAME", string_of(&runner, "name")),
            ("RUNNER_ENVIRONMENT", string_of(&runner, "environment")),
            ("RUNNER_TEMP", string_of(&runner, "temp")),
            ("RUNNER_TOOL_CACHE", string_of(&runner, "tool_cache")),
            ("AGENT_TOOLSDIRECTORY", string_of(&runner, "tool_cache")),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        if shared.options.debug {
            fixed_env.push(("RUNNER_DEBUG".to_string(), "1".to_string()));
        }
        fixed_env.push((proc::TRACKING_VARIABLE.to_string(), format!("{prefix}-p{}", std::process::id())));
        // Some cache actions clean up files after saving. Only expose the
        // service in containers, where that cleanup has an isolated home.
        if matches!(spec.placement, Placement::Docker { .. })
            && let Some(cache) = shared.container_cache()
            && let Some(url) = cache.container_url()
        {
            fixed_env.push(("ACTIONS_CACHE_URL".to_string(), url));
            fixed_env.push(("ACTIONS_RUNTIME_TOKEN".to_string(), cache.token.clone()));
            masker.add(&cache.token);
        }

        let mut secrets = shared.options.secrets.clone();
        secrets.entry("GITHUB_TOKEN".to_string()).or_insert_with(|| g("token"));
        let mut ctx = Contexts { workspace: Some(dirs.workspace.clone()), ..Contexts::default() };
        ctx.set("github", Value::Object(github));
        ctx.set("runner", runner);
        ctx.set("matrix", Value::Object(spec.matrix.clone()));
        ctx.set("strategy", spec.strategy.clone());
        ctx.set("needs", spec.needs.clone());
        ctx.set("inputs", Value::Object(shared.options.inputs.clone()));
        ctx.set("vars", to_object(&shared.options.vars));
        ctx.set("secrets", to_object(&secrets));
        ctx.set("job", job_context);
        ctx.set("steps", json!({}));
        ctx.set("env", json!({}));

        let mut runner = Self {
            deadline: None,
            dirs,
            ctx,
            global_env: shared.options.env.clone(),
            path: Vec::new(),
            fixed_env,
            masker,
            failed: false,
            cancelled: false,
            posts: Vec::new(),
            checkouts: Vec::new(),
            next_index: 0,
            io: StepIo { index: 0, file: None, annotations: Vec::new() },
            file_counter: 0,
            host_services,
            network,
            groups: Vec::new(),
            // The process id makes it unique on this machine even if two
            // greenci processes ever drew the same run id.
            tracking_id: format!("{prefix}-p{}", std::process::id()),
            backend,
            shared,
            spec,
        };
        let workflow_env = runner.shared.workflow.env.clone();
        let job_env = runner.spec.job.env.clone();
        for source in [&workflow_env, &job_env] {
            runner.ctx.set("env", to_object(&runner.global_env));
            for (name, value) in runner.eval_env(source)? {
                runner.global_env.insert(name, value);
            }
        }
        runner.ctx.set("env", to_object(&runner.global_env));
        let timeout = eval_field(&runner.spec.job.timeout_minutes, &runner.ctx)?;
        runner.deadline = minutes(&timeout).map(|d| Instant::now() + d);
        Ok(runner)
    }

    // ---- small accessors used by the built-in actions -------------------

    pub(super) fn workspace(&self) -> &Path {
        &self.dirs.workspace
    }

    pub(super) fn store(&self) -> &Store {
        &self.shared.store
    }

    pub(super) fn repo(&self) -> &RepoInfo {
        &self.shared.repo
    }

    pub(super) fn on_host(&self) -> bool {
        self.spec.placement == Placement::Host
    }

    /// Writes a line to the step's log and to the reporter.
    pub(super) fn log(&mut self, text: &str) {
        let masked = self.masker.mask(text);
        if let Some(file) = &mut self.io.file {
            let _ = writeln!(file, "{masked}");
        }
        self.shared.reporter.emit(Event::Log {
            job: self.spec.key.clone(),
            index: self.io.index,
            line: masked,
        });
    }

    fn annotate(&mut self, level: &str, message: &str) {
        let annotation = Annotation {
            level: level.to_string(),
            message: self.masker.mask(message),
            file: None,
            line: None,
        };
        if let Some(file) = &mut self.io.file {
            let _ = writeln!(file, "{level}: {}", annotation.message);
        }
        self.io.annotations.push(annotation.clone());
        self.shared.reporter.emit(Event::Annotation {
            job: self.spec.key.clone(),
            index: self.io.index,
            annotation,
        });
    }

    // ---- evaluation -------------------------------------------------------

    fn eval_env(&self, source: &Value) -> Result<Vec<(String, String)>> {
        let evaluated = match source {
            Value::Null => return Ok(Vec::new()),
            Value::String(text) => expr::eval_template(text, &self.ctx)?,
            other => other.clone(),
        };
        let Value::Object(map) = evaluated else { bail!("'env' must be a mapping") };
        let mut out = Vec::with_capacity(map.len());
        for (name, value) in map {
            let value = match value {
                Value::String(text) => expr::eval_string(&text, &self.ctx)?,
                other => expr::to_display(&other),
            };
            out.push((name, value));
        }
        Ok(out)
    }

    fn status(&self, scope: &Scope) -> Status {
        if self.cancelled || self.spec.cancel.is_cancelled() {
            Status::Cancelled
        } else if scope.failed {
            Status::Failure
        } else {
            Status::Success
        }
    }

    /// Points the contexts at a scope: its `steps`, its `inputs`, its
    /// action directory.
    fn bind(&mut self, scope: &Scope) {
        self.ctx.set("steps", Value::Object(scope.steps.clone()));
        if let Some(inputs) = &scope.inputs {
            self.ctx.set("inputs", inputs.clone());
        } else {
            self.ctx.set("inputs", Value::Object(self.shared.options.inputs.clone()));
        }
        let action_path = scope.action_path.as_ref().map(|p| self.backend.guest_path(p)).unwrap_or_default();
        if let Some(Value::Object(github)) = self.ctx.roots.get_mut("github") {
            github.insert("action_path".into(), json!(action_path));
        }
        self.ctx.status = self.status(scope);
        if let Some(Value::Object(job)) = self.ctx.roots.get_mut("job") {
            let status = match self.ctx.status {
                Status::Success => "success",
                Status::Failure => "failure",
                Status::Cancelled => "cancelled",
            };
            job.insert("status".into(), json!(status));
        }
    }

    // ---- running a list of steps -----------------------------------------

    pub(super) fn run(mut self) -> JobOutcome {
        let steps = self.spec.job.steps.clone();
        let mut scope = Scope::top();
        let mut start = 0;
        if let Some(from) = self.spec.resume_from {
            match self.restore(from, &steps) {
                Ok(restored) => {
                    scope.steps = restored;
                    scope.failed = self.failed;
                    start = from;
                }
                Err(reason) => {
                    self.shared.reporter.emit(Event::Note {
                        job: Some(self.spec.key.clone()),
                        message: format!("starting the job from its first step: {reason}"),
                    });
                }
            }
            if start > 0
                && let Err(error) = self.refresh_checkouts()
            {
                self.shared.reporter.emit(Event::Note {
                    job: Some(self.spec.key.clone()),
                    message: format!("could not bring the workspace up to date: {error:#}"),
                });
            }
        }
        let key = self.spec.key.clone();
        self.shared.update_job(&key, |job| job.steps.truncate(start));
        self.next_index = start;

        self.run_steps(&steps, &mut scope, start);
        self.next_index = self.next_index.max(steps.len());
        self.run_posts(&mut scope);

        self.bind(&scope);
        let mut outputs = IndexMap::new();
        for (name, template) in &self.spec.job.outputs {
            match expr::eval_string(template, &self.ctx) {
                Ok(value) => {
                    outputs.insert(name.clone(), value);
                }
                Err(error) => self.shared.reporter.emit(Event::Note {
                    job: Some(key.clone()),
                    message: format!("output '{name}': {error}"),
                }),
            }
        }
        let result = if self.cancelled || self.spec.cancel.is_cancelled() {
            JobResult::Cancelled
        } else if self.failed {
            JobResult::Failure
        } else {
            JobResult::Success
        };
        let tolerated = eval_field(&self.spec.job.continue_on_error, &self.ctx)
            .map(|v| expr::is_truthy(&v))
            .unwrap_or(false);
        // Stop whatever the steps left running, as GitHub's runner does.
        for group in self.groups.drain(..) {
            group.finish();
        }
        if self.spec.placement == Placement::Host {
            proc::kill_tracked(&self.tracking_id);
        }
        self.backend.kill_stragglers(&self.tracking_id);
        let keep = result != JobResult::Success;
        self.backend.finish(keep);
        if !self.host_services.is_empty() {
            let prefix = format!("{}{}", container_prefix(&self.shared.run_id), self.spec.number);
            backend::stop_services(&prefix, &self.host_services);
        }
        JobOutcome { result, outputs, tolerated }
    }

    fn run_steps(&mut self, steps: &[Step], scope: &mut Scope, start: usize) {
        for (position, step) in steps.iter().enumerate().skip(start) {
            self.bind(scope);
            let name = step
                .name
                .as_deref()
                .and_then(|n| expr::eval_string(n, &self.ctx).ok())
                .unwrap_or_else(|| step.default_name());
            let started = Instant::now();
            let index = if scope.top {
                let kind = if step.run.is_some() { StepKind::Run } else { StepKind::Uses };
                Some(self.begin_step(&name, kind, step.id.clone(), step.line))
            } else {
                self.log(&format!("> {name}"));
                None
            };

            let result = self.run_step(step, scope);

            if let Some(id) = &step.id {
                scope.steps.insert(
                    id.clone(),
                    json!({
                        "outputs": result.outputs,
                        "outcome": result.outcome.as_str(),
                        "conclusion": result.conclusion.as_str(),
                    }),
                );
            }
            match result.conclusion {
                Conclusion::Failure => {
                    scope.failed = true;
                    if scope.top {
                        self.failed = true;
                    }
                }
                Conclusion::Cancelled => self.cancelled = true,
                _ => {}
            }
            if let Some(index) = index {
                self.end_step(index, &name, started, &result);
                self.save_snapshot(position + 1, steps, scope);
            }
        }
    }

    fn begin_step(&mut self, name: &str, kind: StepKind, id: Option<String>, line: usize) -> usize {
        let index = self.next_index;
        self.next_index += 1;
        let log = format!("steps/{index}.log");
        self.io = StepIo {
            index,
            file: File::create(self.dirs.job.join(&log)).ok().map(BufWriter::new),
            annotations: Vec::new(),
        };
        let record = StepRecord {
            index,
            id,
            name: name.to_string(),
            kind,
            line,
            outcome: None,
            conclusion: None,
            exit_code: None,
            duration_ms: 0,
            log,
            annotations: Vec::new(),
        };
        self.shared.update_job(&self.spec.key, |job| {
            job.steps.truncate(index);
            job.steps.push(record);
        });
        self.shared.reporter.emit(Event::StepStarted {
            job: self.spec.key.clone(),
            index,
            name: name.to_string(),
        });
        index
    }

    fn end_step(&mut self, index: usize, name: &str, started: Instant, result: &StepResult) {
        if let Some(file) = &mut self.io.file {
            let _ = file.flush();
        }
        self.io.file = None;
        let duration_ms = started.elapsed().as_millis() as u64;
        let annotations = std::mem::take(&mut self.io.annotations);
        self.shared.update_job(&self.spec.key, |job| {
            if let Some(step) = job.steps.iter_mut().find(|s| s.index == index) {
                step.outcome = Some(result.outcome);
                step.conclusion = Some(result.conclusion);
                step.exit_code = result.exit_code;
                step.duration_ms = duration_ms;
                step.annotations = annotations;
            }
        });
        self.shared.reporter.emit(Event::StepFinished {
            job: self.spec.key.clone(),
            index,
            name: name.to_string(),
            conclusion: result.conclusion,
            outcome: result.outcome,
            exit_code: result.exit_code,
            duration_ms,
        });
    }

    fn run_step(&mut self, step: &Step, scope: &mut Scope) -> StepResult {
        let skipped =
            |conclusion| StepResult { outcome: conclusion, conclusion, outputs: Map::new(), exit_code: None };

        // `env:` first: the condition may read it.
        let mut env = scope.env.clone();
        let mut merged = self.global_env.clone();
        merged.extend(env.clone());
        self.ctx.set("env", to_object(&merged));
        match self.eval_env(&step.env) {
            Ok(pairs) => {
                for (name, value) in pairs {
                    merged.insert(name.clone(), value.clone());
                    env.insert(name, value);
                }
            }
            Err(error) => {
                self.annotate("error", &format!("in 'env': {error}"));
                return skipped(Conclusion::Failure);
            }
        }
        self.ctx.set("env", to_object(&merged));

        match expr::eval_condition(step.condition.as_deref().unwrap_or("success()"), &self.ctx) {
            Ok(true) => {}
            Ok(false) => return skipped(Conclusion::Skipped),
            Err(error) => {
                self.annotate("error", &format!("in 'if': {error}"));
                return skipped(Conclusion::Failure);
            }
        }
        if self.spec.cancel.is_cancelled() {
            return skipped(Conclusion::Cancelled);
        }

        let timeout = eval_field(&step.timeout_minutes, &self.ctx).ok().as_ref().and_then(minutes);
        let deadline = match (timeout.map(|d| Instant::now() + d), self.deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };

        let executed = if step.run.is_some() {
            self.run_script(step, scope, &env, deadline)
        } else {
            self.run_action(step, scope, &env, deadline)
        };
        let (outcome, outputs, exit_code) = match executed {
            Ok(done) => {
                let outcome = match done.exit {
                    Exit::Code(0) => Conclusion::Success,
                    Exit::Cancelled => Conclusion::Cancelled,
                    Exit::TimedOut => {
                        self.annotate("error", "the step ran out of time (timeout-minutes)");
                        Conclusion::Failure
                    }
                    Exit::Code(_) | Exit::Killed => Conclusion::Failure,
                };
                (outcome, done.outputs, done.exit.code())
            }
            Err(error) => {
                self.annotate("error", &format!("{error:#}"));
                (Conclusion::Failure, Map::new(), None)
            }
        };
        let tolerated =
            eval_field(&step.continue_on_error, &self.ctx).map(|v| expr::is_truthy(&v)).unwrap_or(false);
        let conclusion =
            if outcome == Conclusion::Failure && tolerated { Conclusion::Success } else { outcome };
        StepResult { outcome, conclusion, outputs, exit_code }
    }

    // ---- run: -------------------------------------------------------------

    fn probe_env(&self) -> EnvMap {
        let mut env = self.backend.base_env().clone();
        env.prepend_path(&self.path);
        env
    }

    fn run_script(
        &mut self,
        step: &Step,
        scope: &Scope,
        env: &IndexMap<String, String>,
        deadline: Option<Instant>,
    ) -> Result<Completed> {
        let script = expr::eval_string(step.run.as_deref().unwrap_or_default(), &self.ctx)
            .map_err(|e| anyhow!("in 'run': {e}"))?;
        // Composite actions must name their shell; jobs fall back to defaults.
        let defaults = if scope.top {
            (
                self.spec.job.defaults.shell.clone().or_else(|| self.shared.workflow.defaults.shell.clone()),
                self.spec
                    .job
                    .defaults
                    .working_directory
                    .clone()
                    .or_else(|| self.shared.workflow.defaults.working_directory.clone()),
            )
        } else {
            (None, None)
        };
        let shell_name = match step.shell.as_deref().or(defaults.0.as_deref()) {
            Some(name) => Some(expr::eval_string(name, &self.ctx)?),
            None => None,
        };
        let os = self.backend.os();
        let probe = self.probe_env();
        let spec = shell::resolve(shell_name.as_deref(), os, &|name| self.backend.find_program(name, &probe))
            .map_err(|e| anyhow!(e))?;

        let cwd = match step.working_directory.as_deref().or(defaults.1.as_deref()) {
            Some(dir) => self.dirs.workspace.join(expr::eval_string(dir, &self.ctx)?),
            None => self.dirs.workspace.clone(),
        };
        if !cwd.is_dir() {
            bail!(
                "working directory '{}' does not exist",
                cwd.strip_prefix(&self.dirs.workspace).unwrap_or(&cwd).display()
            );
        }

        self.file_counter += 1;
        let file =
            self.dirs.temp.join(format!("step-{}-{}{}", self.io.index, self.file_counter, spec.extension));
        let mut body = Vec::new();
        if spec.bom {
            body.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
        }
        body.extend_from_slice(spec.wrap(&script).as_bytes());
        fs::write(&file, body)?;
        if let Some(log) = &mut self.io.file {
            for line in script.lines() {
                let _ = writeln!(log, "$ {}", self.masker.mask(line));
            }
        }

        let script_path = spec.script_path(&self.backend.guest_path(&file), os);
        let argv = spec.argv.iter().map(|a| a.replace("{0}", &script_path)).collect();
        let raw_tail = spec.raw_tail.as_ref().map(|t| t.replace("{0}", &script_path));
        self.invoke(Target::Backend { argv, raw_tail, cwd }, env, deadline)
    }

    // ---- processes ----------------------------------------------------------

    fn invoke(
        &mut self,
        target: Target,
        env: &IndexMap<String, String>,
        deadline: Option<Instant>,
    ) -> Result<Completed> {
        self.file_counter += 1;
        let tag = format!("{}_{}", self.io.index, self.file_counter);
        let files: Vec<(&str, PathBuf)> =
            ["GITHUB_ENV", "GITHUB_PATH", "GITHUB_OUTPUT", "GITHUB_STATE", "GITHUB_STEP_SUMMARY"]
                .into_iter()
                .map(|name| (name, self.dirs.commands.join(format!("{}_{tag}", name.to_lowercase()))))
                .collect();
        for (_, path) in &files {
            fs::write(path, b"")?;
        }

        let in_image = matches!(target, Target::Image { .. });
        let mut full = if in_image { EnvMap::new(Os::Linux) } else { self.backend.base_env().clone() };
        for (name, value) in &self.fixed_env {
            full.set(name, value);
        }
        let action_path = string_of(self.ctx.get("github").unwrap_or(&Value::Null), "action_path");
        if !action_path.is_empty() {
            full.set("GITHUB_ACTION_PATH", &action_path);
        }
        full.set("GITHUB_ACTION", &format!("__run_{}", self.io.index));
        for (name, value) in self.global_env.iter().chain(env) {
            full.set(name, value);
        }

        let command = match target {
            Target::Backend { argv, raw_tail, cwd } => {
                for (name, path) in &files {
                    full.set(name, &self.backend.guest_path(path));
                }
                full.prepend_path(&self.path);
                self.backend.command(&Exec { argv, raw_tail, env: full, cwd, interactive: false })
            }
            Target::Image { image, entrypoint, args } => {
                let Some(program) = backend::docker_program().filter(|_| backend::docker_available()) else {
                    bail!("this step runs a container image and needs Docker, which is not available");
                };
                for (name, path) in &files {
                    let file = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    full.set(name, &format!("/github/file_commands/{file}"));
                }
                full.set("GITHUB_WORKSPACE", "/github/workspace");
                full.set("GITHUB_EVENT_PATH", "/github/workflow/event.json");
                full.set("HOME", "/github/home");
                let mut command = Command::new(program);
                command.args(["run", "--rm", "--workdir", "/github/workspace"]);
                let home = self.dirs.temp.join("_github_home");
                fs::create_dir_all(&home)?;
                for (host, guest) in [
                    (&self.dirs.workspace, "/github/workspace"),
                    (&self.dirs.commands, "/github/file_commands"),
                    (&self.dirs.temp, "/github/workflow"),
                    (&home, "/github/home"),
                ] {
                    command.arg("-v").arg(format!("{}:{guest}", host.display()));
                }
                if let Some(network) = &self.network {
                    command.args(["--network", network]);
                }
                for (name, value) in full.iter() {
                    if !name.is_empty() && !name.contains('=') {
                        command.arg("-e").arg(name);
                        command.env(name, value);
                    }
                }
                if let Some(entrypoint) = entrypoint {
                    command.args(["--entrypoint", &entrypoint]);
                }
                command.arg(image).args(args);
                command
            }
        };

        let cancel = self.spec.cancel.clone();
        let mut sink = Sink {
            io: &mut self.io,
            masker: &mut self.masker,
            reporter: self.shared.reporter.as_ref(),
            job: &self.spec.key,
            debug: self.shared.options.debug,
            outputs: Map::new(),
            state: IndexMap::new(),
            stopped: None,
        };
        let (exit, group) = proc::run(command, deadline, &cancel, &mut |line| sink.line(line))
            .context("could not start the step's process")?;
        self.groups.push(group);
        let Sink { mut outputs, mut state, .. } = sink;

        let read = |name: &str| {
            files
                .iter()
                .find(|(n, _)| *n == name)
                .and_then(|(_, path)| fs::read_to_string(path).ok())
                .unwrap_or_default()
        };
        let parse = |name: &str| commands::parse_env_file(&read(name)).map_err(|e| anyhow!("{name}: {e}"));
        for (name, value) in parse("GITHUB_ENV")? {
            self.global_env.insert(name, value);
        }
        for dir in commands::parse_path_file(&read("GITHUB_PATH")) {
            self.path.retain(|existing| existing != &dir);
            self.path.insert(0, dir);
        }
        for (name, value) in parse("GITHUB_OUTPUT")? {
            outputs.insert(name, Value::String(value));
        }
        for (name, value) in parse("GITHUB_STATE")? {
            state.insert(name, value);
        }
        let summary = read("GITHUB_STEP_SUMMARY");
        if !summary.is_empty() {
            let mut file =
                fs::OpenOptions::new().create(true).append(true).open(self.dirs.job.join("summary.md"))?;
            file.write_all(summary.as_bytes())?;
        }
        for (_, path) in &files {
            let _ = fs::remove_file(path);
        }
        Ok(Completed { exit, outputs, state })
    }

    // ---- uses: --------------------------------------------------------------

    fn eval_with(&self, with: &Value) -> Result<IndexMap<String, String>> {
        let mut inputs = IndexMap::new();
        if let Value::Object(map) = with {
            for (name, value) in map {
                let value = match value {
                    Value::String(text) => {
                        expr::eval_string(text, &self.ctx).map_err(|e| anyhow!("in 'with.{name}': {e}"))?
                    }
                    other => expr::to_display(other),
                };
                inputs.insert(name.clone(), value);
            }
        }
        Ok(inputs)
    }

    /// `with:` plus the defaults declared in `action.yml`.
    fn resolve_inputs(
        &self,
        meta: &Metadata,
        with: &IndexMap<String, String>,
    ) -> Result<IndexMap<String, String>> {
        let mut inputs = with.clone();
        for (name, input) in &meta.inputs {
            let given = inputs.keys().any(|k| k.eq_ignore_ascii_case(name));
            if let (false, Some(default)) = (given, &input.default) {
                inputs.insert(name.clone(), expr::eval_string(default, &self.ctx)?);
            }
        }
        Ok(inputs)
    }

    fn input_env(inputs: &IndexMap<String, String>) -> IndexMap<String, String> {
        inputs.iter().map(|(name, value)| (action::input_env_name(name), value.clone())).collect()
    }

    fn run_action(
        &mut self,
        step: &Step,
        scope: &Scope,
        env: &IndexMap<String, String>,
        deadline: Option<Instant>,
    ) -> Result<Completed> {
        let uses = step.uses.as_deref().unwrap_or_default();
        let reference = ActionRef::parse(uses).map_err(|e| anyhow!(e))?;
        let with = self.eval_with(&step.with)?;

        if let Some(done) = self.run_builtin(&reference, &with, step)? {
            return Ok(done);
        }
        let dir = match &reference {
            ActionRef::Docker { image } => {
                let args = with.get("args").map(|a| backend::split_options(a)).unwrap_or_default();
                let mut env = env.clone();
                env.extend(Self::input_env(&with));
                let target =
                    Target::Image { image: image.clone(), entrypoint: with.get("entrypoint").cloned(), args };
                return self.invoke(target, &env, deadline);
            }
            ActionRef::Local { path } => self.dirs.workspace.join(path),
            ActionRef::Remote { owner, repo, path, git_ref } => {
                let key = self.spec.key.clone();
                let reporter = self.shared.reporter.clone();
                let root = action::fetch(
                    &self.dirs.actions,
                    owner,
                    repo,
                    git_ref,
                    self.shared.options.offline,
                    &|message| {
                        reporter.emit(Event::Note { job: Some(key.clone()), message });
                    },
                )?;
                root.join(path)
            }
        };
        if !dir.is_dir() {
            bail!(
                "'{uses}' does not exist{}",
                if matches!(reference, ActionRef::Local { .. }) {
                    " in the workspace (is there a checkout step before it?)"
                } else {
                    ""
                }
            );
        }
        let meta = action::load_metadata(&dir)?;
        let inputs = self.resolve_inputs(&meta, &with)?;

        match &meta.runs {
            Runs::Composite { steps } => {
                let mut inner = Scope {
                    steps: Map::new(),
                    inputs: Some(to_object(&inputs)),
                    env: env.clone(),
                    action_path: Some(dir.clone()),
                    failed: false,
                    top: false,
                };
                self.run_steps(steps, &mut inner, 0);
                self.bind(&inner);
                let mut outputs = Map::new();
                for (name, template) in &meta.outputs {
                    if let Some(template) = template {
                        outputs.insert(name.clone(), Value::String(expr::eval_string(template, &self.ctx)?));
                    }
                }
                self.bind(scope);
                Ok(Completed { exit: Exit::Code(i32::from(inner.failed)), outputs, state: IndexMap::new() })
            }
            Runs::Node { main, pre, post, post_if } => {
                let mut action_env = env.clone();
                action_env.extend(Self::input_env(&inputs));
                self.with_action_path(&dir, |runner| {
                    if let Some(pre) = pre {
                        let done = runner.run_node(&dir, pre, &action_env, &IndexMap::new(), deadline)?;
                        if !done.exit.success() {
                            return Ok(done);
                        }
                    }
                    let done = runner.run_node(&dir, main, &action_env, &IndexMap::new(), deadline)?;
                    if let Some(post) = post {
                        runner.posts.push(PostAction {
                            name: format!("Post {}", step.default_name()),
                            kind: PostKind::Node { dir: dir.clone(), script: post.clone() },
                            with: step.with.clone(),
                            state: done.state.clone(),
                            condition: post_if.clone(),
                            env: Some(action_env.clone()),
                        });
                    }
                    Ok(done)
                })
            }
            Runs::Docker { image, entrypoint, args, env: action_env, .. } => {
                let mut full = env.clone();
                full.extend(Self::input_env(&inputs));
                self.ctx.set("inputs", to_object(&inputs));
                for (name, value) in self.eval_env(action_env)? {
                    full.insert(name, value);
                }
                let args = args
                    .iter()
                    .map(|a| expr::eval_string(a, &self.ctx).map_err(|e| anyhow!(e)))
                    .collect::<Result<Vec<_>>>()?;
                self.bind(scope);
                let image = match image.strip_prefix("docker://") {
                    Some(image) => image.to_string(),
                    None => self.build_image(&dir, image)?,
                };
                self.invoke(Target::Image { image, entrypoint: entrypoint.clone(), args }, &full, deadline)
            }
        }
    }

    fn with_action_path<T>(&mut self, dir: &Path, body: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let guest = self.backend.guest_path(dir);
        let previous = match self.ctx.roots.get_mut("github") {
            Some(Value::Object(github)) => github.insert("action_path".into(), json!(guest)),
            _ => None,
        };
        let result = body(self);
        if let Some(Value::Object(github)) = self.ctx.roots.get_mut("github") {
            github.insert("action_path".into(), previous.unwrap_or_else(|| json!("")));
        }
        result
    }

    fn run_node(
        &mut self,
        dir: &Path,
        script: &str,
        env: &IndexMap<String, String>,
        state: &IndexMap<String, String>,
        deadline: Option<Instant>,
    ) -> Result<Completed> {
        let probe = self.probe_env();
        let node = self
            .backend
            .find_program("node", &probe)
            .ok_or_else(|| anyhow!("this action runs on Node.js, and 'node' is not installed here"))?;
        let mut env = env.clone();
        for (name, value) in state {
            env.insert(format!("STATE_{name}"), value.clone());
        }
        let argv = vec![node, self.backend.guest_path(&dir.join(script))];
        self.invoke(
            Target::Backend { argv, raw_tail: None, cwd: self.dirs.workspace.clone() },
            &env,
            deadline,
        )
    }

    fn build_image(&mut self, dir: &Path, dockerfile: &str) -> Result<String> {
        let Some(program) = backend::docker_program().filter(|_| backend::docker_available()) else {
            bail!("this action builds a container image and needs Docker, which is not available");
        };
        let tag = format!("greenci-action-{}", util::short_hash(&dir.to_string_lossy()));
        let mut command = Command::new(program);
        command.args(["build", "-q", "-t", &tag, "-f"]).arg(dir.join(dockerfile)).arg(dir);
        self.log(&format!("building {dockerfile}"));
        let output = command.output()?;
        if !output.status.success() {
            bail!("docker build failed: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(tag)
    }

    // ---- post steps -----------------------------------------------------------

    fn run_posts(&mut self, scope: &mut Scope) {
        let posts = std::mem::take(&mut self.posts);
        for post in posts.into_iter().rev() {
            self.bind(scope);
            let wanted = expr::eval_condition(post.condition.as_deref().unwrap_or("always()"), &self.ctx)
                .unwrap_or(true);
            if !wanted || self.spec.cancel.is_cancelled() {
                continue;
            }
            let started = Instant::now();
            let index = self.begin_step(&post.name, StepKind::Post, None, 0);
            let executed = self.run_post(&post);
            let (outcome, exit_code) = match executed {
                Ok(done) if done.exit.success() => (Conclusion::Success, done.exit.code()),
                Ok(done) => (Conclusion::Failure, done.exit.code()),
                Err(error) => {
                    self.annotate("error", &format!("{error:#}"));
                    (Conclusion::Failure, None)
                }
            };
            if outcome == Conclusion::Failure {
                self.failed = true;
                scope.failed = true;
            }
            let result = StepResult { outcome, conclusion: outcome, outputs: Map::new(), exit_code };
            self.end_step(index, &post.name, started, &result);
        }
    }

    fn run_post(&mut self, post: &PostAction) -> Result<Completed> {
        match &post.kind {
            PostKind::Node { dir, script } => {
                let env = match &post.env {
                    Some(env) => env.clone(),
                    None => {
                        // Restored from disk: work the inputs out again.
                        let meta = action::load_metadata(dir)?;
                        Self::input_env(&self.resolve_inputs(&meta, &self.eval_with(&post.with)?)?)
                    }
                };
                self.with_action_path(dir, |runner| {
                    runner.run_node(dir, script, &env, &post.state, runner.deadline)
                })
            }
            PostKind::CacheSave { key, paths } => {
                self.cache_save(key, paths).map(|()| Completed::ok(Map::new()))
            }
        }
    }

    // ---- snapshots ------------------------------------------------------------

    fn fingerprint(&self, steps: &[Step], upto: usize) -> String {
        let text =
            format!("{:?}|{:?}|{:?}", &steps[..upto.min(steps.len())], self.spec.matrix, self.spec.job.env);
        util::short_hash(&text)
    }

    fn save_snapshot(&self, next_step: usize, steps: &[Step], scope: &Scope) {
        let snapshot = Snapshot {
            next_step,
            env: self.global_env.clone(),
            path: self.path.clone(),
            steps: scope.steps.clone(),
            failed: self.failed,
            posts: self.posts.iter().filter_map(|p| serde_json::to_value(p).ok()).collect(),
            checkouts: self.checkouts.iter().filter_map(|c| serde_json::to_value(c).ok()).collect(),
            fingerprint: self.fingerprint(steps, next_step),
        };
        let _ = self.shared.store.save_snapshot(&self.shared.run_id, self.spec.number, &snapshot);
    }

    /// Puts the job back in the state it had just before step `from`.
    fn restore(&mut self, from: usize, steps: &[Step]) -> Result<Map<String, Value>, String> {
        if from == 0 {
            return Ok(Map::new());
        }
        if from > steps.len() {
            return Err(format!("the job now has {} steps", steps.len()));
        }
        let snapshot = self
            .shared
            .store
            .load_snapshot(&self.shared.run_id, self.spec.number, from)
            .ok_or("the earlier attempt did not get that far")?;
        if snapshot.fingerprint != self.fingerprint(steps, from) {
            return Err("the steps before it changed since the last attempt".to_string());
        }
        if !self.dirs.workspace.is_dir() {
            return Err("its workspace is gone".to_string());
        }
        self.global_env = snapshot.env;
        self.path = snapshot.path;
        self.posts = snapshot.posts.into_iter().filter_map(|v| serde_json::from_value(v).ok()).collect();
        self.checkouts =
            snapshot.checkouts.into_iter().filter_map(|v| serde_json::from_value(v).ok()).collect();
        // The step that failed is exactly what is being retried, so the job
        // goes back to "nothing failed yet" unless an earlier step did.
        self.failed = snapshot.failed;
        Ok(snapshot.steps)
    }
}

/// Reads a process's output: handles workflow commands, hides secrets,
/// forwards the rest.
struct Sink<'a> {
    io: &'a mut StepIo,
    masker: &'a mut Masker,
    reporter: &'a dyn Reporter,
    job: &'a str,
    debug: bool,
    outputs: Map<String, Value>,
    state: IndexMap<String, String>,
    /// Set by `::stop-commands::TOKEN` until `::TOKEN::` arrives.
    stopped: Option<String>,
}

impl Sink<'_> {
    fn print(&mut self, text: &str) {
        let masked = self.masker.mask(text);
        if let Some(file) = &mut self.io.file {
            let _ = writeln!(file, "{masked}");
        }
        self.reporter.emit(Event::Log { job: self.job.to_string(), index: self.io.index, line: masked });
    }

    fn line(&mut self, raw: &str) {
        let Some(command) = commands::parse(raw) else {
            return self.print(raw);
        };
        if let Some(token) = &self.stopped {
            if command.name == token.to_ascii_lowercase() {
                self.stopped = None;
            } else {
                self.print(raw);
            }
            return;
        }
        match command.name.as_str() {
            "add-mask" => self.masker.add(&command.message),
            "set-output" => {
                if let Some(name) = command.properties.get("name") {
                    self.outputs.insert(name.clone(), Value::String(command.message));
                }
            }
            "save-state" => {
                if let Some(name) = command.properties.get("name") {
                    self.state.insert(name.clone(), command.message);
                }
            }
            "stop-commands" => self.stopped = Some(command.message),
            "error" | "warning" | "notice" => {
                let annotation = Annotation {
                    level: command.name.clone(),
                    message: self.masker.mask(&command.message),
                    file: command.properties.get("file").cloned(),
                    line: command.properties.get("line").and_then(|l| l.parse().ok()),
                };
                if let Some(file) = &mut self.io.file {
                    let _ = writeln!(file, "{}: {}", annotation.level, annotation.message);
                }
                self.io.annotations.push(annotation.clone());
                self.reporter.emit(Event::Annotation {
                    job: self.job.to_string(),
                    index: self.io.index,
                    annotation,
                });
            }
            "debug" => {
                if self.debug {
                    self.print(&format!("[debug] {}", command.message));
                } else if let Some(file) = &mut self.io.file {
                    let _ = writeln!(file, "[debug] {}", self.masker.mask(&command.message));
                }
            }
            "group" => self.print(&command.message),
            "endgroup" | "echo" => {}
            "set-env" | "add-path" => self.print(&format!(
                "warning: the '{}' command is disabled on GitHub; write to GITHUB_ENV or GITHUB_PATH instead",
                command.name
            )),
            _ => self.print(raw),
        }
    }
}

struct ContainerOptions {
    env: IndexMap<String, String>,
    ports: Vec<String>,
    volumes: Vec<String>,
    options: Vec<String>,
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| items.iter().map(expr::to_display).collect())
        .unwrap_or_default()
}

fn setup_contexts(shared: &Shared, spec: &JobSpec) -> Contexts {
    let mut ctx = Contexts::default();
    ctx.set("github", Value::Object(shared.github.clone()));
    ctx.set("matrix", Value::Object(spec.matrix.clone()));
    ctx.set("strategy", spec.strategy.clone());
    ctx.set("needs", spec.needs.clone());
    ctx.set("inputs", Value::Object(shared.options.inputs.clone()));
    ctx.set("vars", to_object(&shared.options.vars));
    ctx.set("secrets", to_object(&shared.options.secrets));
    ctx.set("env", to_object(&shared.options.env));
    ctx
}

fn container_parts(value: &Value) -> ContainerOptions {
    let env = value
        .get("env")
        .and_then(Value::as_object)
        .map(|map| map.iter().map(|(k, v)| (k.clone(), expr::to_display(v))).collect())
        .unwrap_or_default();
    ContainerOptions {
        env,
        ports: strings(value.get("ports")),
        volumes: strings(value.get("volumes")),
        options: value
            .get("options")
            .map(|o| backend::split_options(&expr::to_display(o)))
            .unwrap_or_default(),
    }
}

fn container_spec(container: &Value, shared: &Shared, spec: &JobSpec) -> Result<ContainerOptions> {
    let evaluated = expr::eval_value(container, &setup_contexts(shared, spec))?;
    Ok(container_parts(&evaluated))
}

fn service_specs(services: &Value, shared: &Shared, spec: &JobSpec) -> Result<Vec<ServiceSpec>> {
    let evaluated = expr::eval_value(services, &setup_contexts(shared, spec))?;
    let Value::Object(map) = evaluated else { return Ok(Vec::new()) };
    let mut out = Vec::new();
    for (name, definition) in map {
        let image = match &definition {
            Value::String(image) => image.clone(),
            other => string_of(other, "image"),
        };
        if image.is_empty() {
            // GitHub skips a service whose image evaluates to nothing.
            continue;
        }
        let parts = container_parts(&definition);
        out.push(ServiceSpec {
            name,
            image,
            env: parts.env,
            ports: parts.ports,
            volumes: parts.volumes,
            options: parts.options,
        });
    }
    Ok(out)
}

fn services_context(services: &[backend::Service], network: &str) -> Value {
    let mut map = Map::new();
    for service in services {
        map.insert(
            service.name.clone(),
            json!({"id": service.id, "network": network, "ports": service.ports}),
        );
    }
    Value::Object(map)
}

/// Runs one job and reports it. Never panics the run: every failure
/// becomes the job's result.
pub(crate) fn run_job(shared: Arc<Shared>, spec: JobSpec) -> JobOutcome {
    let started = Instant::now();
    let (key, name) = (spec.key.clone(), spec.name.clone());
    shared.reporter.emit(Event::JobStarted {
        job: key.clone(),
        name: name.clone(),
        backend: spec.placement.describe(),
    });
    let os = match spec.placement {
        Placement::Docker { .. } | Placement::Wsl { .. } => Os::Linux,
        _ => Os::host(),
    };
    shared.update_job(&key, |job| {
        job.os = Some(os);
        job.started_at = util::now_ms();
        job.result = None;
        job.reason = None;
    });
    let workspace = shared.store.work_dir(&shared.run_id, spec.number).join(&shared.repo.name);
    let outcome = match JobRunner::new(shared.clone(), spec) {
        Ok(runner) => runner.run(),
        Err(error) => {
            let reason = format!("{error:#}");
            shared.reporter.emit(Event::Note {
                job: Some(key.clone()),
                message: format!("could not set up the job: {reason}"),
            });
            shared.update_job(&key, |job| job.reason = Some(reason));
            JobOutcome { result: JobResult::Failure, outputs: IndexMap::new(), tolerated: false }
        }
    };
    let duration_ms = started.elapsed().as_millis() as u64;
    shared.update_job(&key, |job| {
        job.result = Some(outcome.result);
        job.outputs = outcome.outputs.clone();
        job.duration_ms = duration_ms;
        job.workspace = Some(workspace);
    });
    shared.reporter.emit(Event::JobFinished { job: key, name, result: outcome.result, duration_ms });
    outcome
}

/// The environment a recorded step ran in, rebuilt so a command can be
/// run inside it.
pub struct StepEnvironment {
    pub backend: Box<dyn Backend>,
    pub env: EnvMap,
    pub cwd: PathBuf,
    pub step_name: String,
    /// The `shell:` the step ran with, if it named one.
    pub shell: Option<String>,
}

/// Rebuilds the environment of step `index` of a job from its snapshot.
pub(crate) fn rebuild(shared: Arc<Shared>, mut spec: JobSpec, index: usize) -> Result<StepEnvironment> {
    spec.resume_from = Some(index);
    let steps = spec.job.steps.clone();
    let mut runner = JobRunner::new(shared, spec)?;
    let mut scope = Scope::top();
    scope.steps =
        runner.restore(index, &steps).map_err(|e| anyhow!("cannot rebuild that step's environment: {e}"))?;
    runner.bind(&scope);

    let mut env = runner.backend.base_env().clone();
    for (name, value) in &runner.fixed_env {
        env.set(name, value);
    }
    let mut merged = runner.global_env.clone();
    let mut cwd = runner.dirs.workspace.clone();
    let mut step_name = String::new();
    let mut shell = None;
    if let Some(step) = steps.get(index) {
        shell = step
            .shell
            .clone()
            .or_else(|| runner.spec.job.defaults.shell.clone())
            .or_else(|| runner.shared.workflow.defaults.shell.clone());
        runner.ctx.set("env", to_object(&merged));
        if let Ok(pairs) = runner.eval_env(&step.env) {
            merged.extend(pairs);
        }
        let dir = step
            .working_directory
            .clone()
            .or_else(|| runner.spec.job.defaults.working_directory.clone())
            .or_else(|| runner.shared.workflow.defaults.working_directory.clone());
        if let Some(dir) = dir.and_then(|d| expr::eval_string(&d, &runner.ctx).ok()) {
            let candidate = runner.dirs.workspace.join(dir);
            if candidate.is_dir() {
                cwd = candidate;
            }
        }
        step_name = step.default_name();
    }
    for (name, value) in &merged {
        env.set(name, value);
    }
    env.prepend_path(&runner.path);
    Ok(StepEnvironment { backend: runner.backend, env, cwd, step_name, shell })
}

pub use super::schedule::step_environment;
