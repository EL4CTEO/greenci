//! Which jobs run, in what order, and what happens to the rest.

use std::collections::VecDeque;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Result, anyhow, bail};
use indexmap::IndexMap;
use serde_json::{Map, Value, json};

use super::context::{RunMeta, event_payload, github_context};
use super::job::{self, JobOutcome, JobSpec, Placement, Shared, StepEnvironment};
use super::{BackendMode, Plan, RepoInfo, Resume, RunOptions};
use crate::backend::docker_available;
use crate::expr::{self, Contexts, Status};
use crate::proc::Cancel;
use crate::report::{Event, Reporter, SilentReporter, summarize};
use crate::store::{Conclusion, JobRecord, JobResult, RunRecord, RunStatus, Store};
use crate::util::{self, Os};
use crate::workflow::{self, Job, Workflow};

const STATUS_FUNCTIONS: &[&str] = &["success", "failure", "always", "cancelled"];

fn labels(runs_on: &Value) -> Vec<String> {
    match runs_on {
        Value::String(label) => vec![label.clone()],
        Value::Array(items) => items.iter().map(expr::to_display).collect(),
        Value::Object(map) => map.get("labels").map(labels).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// The OS a set of `runs-on` labels asks for. Labels that name no OS
/// (`self-hosted`) mean "whatever the runner is", which here is the host.
fn target_os(labels: &[String]) -> Os {
    for label in labels {
        let label = label.to_ascii_lowercase();
        if label.contains("windows") {
            return Os::Windows;
        }
        if label.contains("macos") || label.contains("mac-") {
            return Os::Macos;
        }
        if label.contains("ubuntu") || label.contains("linux") {
            return Os::Linux;
        }
    }
    if labels.iter().any(|l| l.eq_ignore_ascii_case("self-hosted")) { Os::host() } else { Os::Linux }
}

fn default_image(labels: &[String]) -> String {
    let tag = labels
        .iter()
        .find_map(|label| match label.to_ascii_lowercase().as_str() {
            "ubuntu-24.04" => Some("act-24.04"),
            "ubuntu-22.04" => Some("act-22.04"),
            "ubuntu-20.04" => Some("act-20.04"),
            _ => None,
        })
        .unwrap_or("act-latest");
    format!("ghcr.io/catthehacker/ubuntu:{tag}")
}

/// Decides where a job runs. This never guesses silently: a job that
/// cannot run faithfully here is `Unsupported`, with the reason.
pub fn place(runs_on: &Value, container: &Value, has_services: bool, options: &RunOptions) -> Placement {
    let labels = labels(runs_on);
    let target = target_os(&labels);
    let host = Os::host();
    let container_image = match container {
        Value::String(image) => Some(image.clone()),
        other => other.get("image").map(expr::to_display),
    }
    .filter(|image| !image.is_empty());

    if options.backend == BackendMode::Host {
        return Placement::Host;
    }
    if target != Os::Linux {
        return if target != host {
            Placement::Unsupported(format!(
                "needs {} ({}); this machine runs {}",
                target.runner_name(),
                labels.join(", "),
                host.runner_name()
            ))
        } else if has_services && !docker_available() {
            Placement::Unsupported("needs Docker for its service containers".to_string())
        } else {
            Placement::Host
        };
    }
    let in_container =
        container_image.is_some() || options.backend == BackendMode::Docker || host != Os::Linux;
    if !in_container {
        return if has_services && !docker_available() {
            Placement::Unsupported("needs Docker for its service containers".to_string())
        } else {
            Placement::Host
        };
    }
    let needs_docker = container_image.is_some() || has_services;
    let wsl = if host == Os::Windows { crate::backend::wsl::default_distro() } else { None };
    if let Some(distro) = wsl
        && !needs_docker
        && (options.backend == BackendMode::Wsl || !docker_available())
    {
        return Placement::Wsl { distro };
    }
    if !docker_available() {
        return Placement::Unsupported(if host == Os::Linux {
            "needs Docker, which is not running".to_string()
        } else {
            format!(
                "needs Linux ({}): start Docker or install a WSL distribution, or pass --host to try it on this machine",
                labels.join(", ")
            )
        });
    }
    let image = container_image
        .or_else(|| labels.iter().find_map(|label| options.platforms.get(label).cloned()))
        .unwrap_or_else(|| default_image(&labels));
    Placement::Docker { image }
}

fn workflow_file(repo: &RepoInfo, workflow: &Workflow) -> String {
    let path = std::fs::canonicalize(&workflow.path).unwrap_or_else(|_| workflow.path.clone());
    let root = std::fs::canonicalize(&repo.root).unwrap_or_else(|_| repo.root.clone());
    path.strip_prefix(&root).unwrap_or(&workflow.path).to_string_lossy().replace('\\', "/")
}

fn build_shared(
    repo: RepoInfo,
    workflow: Workflow,
    options: RunOptions,
    store: Store,
    record: RunRecord,
    reporter: Arc<dyn Reporter>,
    cancel: Cancel,
) -> Shared {
    let meta = RunMeta {
        run_id: u64::from_str_radix(&record.id, 36).unwrap_or(1),
        attempt: record.attempt,
        workflow: workflow.display_name(),
        workflow_file: record.workflow.clone(),
        event: record.event.clone(),
        actor: options.actor.clone().unwrap_or_else(|| repo.owner.clone()),
        token: options.secrets.get("GITHUB_TOKEN").cloned().unwrap_or_default(),
        git_ref: options.git_ref.clone(),
    };
    let payload = match &record.event_payload {
        Value::Null => event_payload(&repo, &meta, &options.inputs),
        stored => stored.clone(),
    };
    let github = github_context(&repo, &meta, &payload);
    Shared {
        run_id: record.id.clone(),
        store,
        repo,
        workflow,
        workflow_file: None,
        options,
        reporter,
        record: Arc::new(Mutex::new(record)),
        cancel,
        github,
        event_payload: payload,
        cache: None,
    }
}

enum State {
    Waiting,
    Running(Active),
    Done { result: JobResult, outputs: IndexMap<String, String> },
}

/// Something a job leg turns into: steps to run, or a workflow to call.
enum Work {
    Job(Box<JobSpec>),
    Call(Box<Call>),
}

impl Work {
    fn key(&self) -> &str {
        match self {
            Work::Job(spec) => &spec.key,
            Work::Call(call) => &call.key,
        }
    }

    fn name(&self) -> &str {
        match self {
            Work::Job(spec) => &spec.name,
            Work::Call(call) => &call.name,
        }
    }
}

/// A job that calls a reusable workflow (`jobs.<id>.uses`).
struct Call {
    id: String,
    key: String,
    name: String,
    matrix: Map<String, Value>,
    position: (usize, usize),
    uses: String,
    /// The caller's `with:`, evaluated.
    with: Value,
    secrets: IndexMap<String, String>,
    cancel: Cancel,
}

impl Call {
    fn leg(&self) -> Leg<'_> {
        Leg {
            id: &self.id,
            key: &self.key,
            name: &self.name,
            matrix: self.matrix.clone(),
            position: self.position,
        }
    }
}

struct Active {
    queue: VecDeque<Work>,
    running: usize,
    finished: Vec<(JobResult, IndexMap<String, String>)>,
    cancel: Cancel,
    fail_fast: bool,
    max_parallel: usize,
}

/// Every job the selection needs, including the jobs those depend on.
fn wanted_jobs(workflow: &Workflow, selection: &[String]) -> Result<Vec<String>> {
    if selection.is_empty() {
        return Ok(workflow.job_order().into_iter().map(str::to_string).collect());
    }
    let mut wanted: Vec<String> = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    for selector in selection {
        let id = workflow
            .jobs
            .iter()
            .find(|(id, job)| *id == selector || job.name.as_deref() == Some(selector.as_str()))
            .map(|(id, _)| id.clone())
            .ok_or_else(|| {
                anyhow!(
                    "no job '{selector}' in {} (jobs: {})",
                    workflow.file_name(),
                    workflow.jobs.keys().cloned().collect::<Vec<_>>().join(", ")
                )
            })?;
        pending.push(id);
    }
    while let Some(id) = pending.pop() {
        if !wanted.contains(&id) {
            pending.extend(workflow.jobs[&id].needs.iter().cloned());
            wanted.push(id);
        }
    }
    Ok(workflow
        .job_order()
        .into_iter()
        .filter(|id| wanted.iter().any(|w| w == id))
        .map(str::to_string)
        .collect())
}

/// Resolves `--from` against the steps of a job: an id, a name or a
/// 1-based number.
fn step_index(job: &Job, selector: &str) -> Result<usize> {
    if let Ok(number) = selector.parse::<usize>() {
        if number >= 1 && number <= job.steps.len() {
            return Ok(number - 1);
        }
        bail!("job '{}' has {} steps; there is no step {number}", job.id, job.steps.len());
    }
    job.steps
        .iter()
        .position(|s| {
            s.id.as_deref() == Some(selector)
                || s.name.as_deref() == Some(selector)
                || s.default_name() == selector
        })
        .ok_or_else(|| anyhow!("job '{}' has no step with id or name '{selector}'", job.id))
}

/// One leg of a job as it goes into the run record.
struct Leg<'a> {
    /// The job id as recorded: prefixed with its callers' keys when the
    /// job is inside a reusable workflow.
    id: &'a str,
    key: &'a str,
    name: &'a str,
    matrix: Map<String, Value>,
    /// Index in the matrix, and the matrix size.
    position: (usize, usize),
}

struct Scheduler {
    shared: Arc<Shared>,
    resume: Option<Arc<Resume>>,
    states: IndexMap<String, State>,
    /// `caller/` for the jobs of a called workflow; empty at the top.
    prefix: String,
    /// `caller / `, the same thing for display names.
    name_prefix: String,
    /// How many workflows deep this one is called.
    depth: usize,
    parallel: usize,
}

/// GitHub allows ten levels of reusable workflows.
const MAX_CALL_DEPTH: usize = 10;

impl Scheduler {
    fn selected(&self, record: &JobRecord) -> bool {
        match self.resume.as_ref().and_then(|r| r.job.as_deref()) {
            Some(selector) => record.key == selector || record.id == selector || record.name == selector,
            None => false,
        }
    }

    fn prior(&self, id: &str) -> Vec<&JobRecord> {
        self.resume
            .as_ref()
            .map(|r| r.record.jobs.iter().filter(|j| j.id == id).collect())
            .unwrap_or_default()
    }

    fn needs_context(&self, job: &Job) -> Value {
        let mut needs = Map::new();
        for need in &job.needs {
            if let Some(State::Done { result, outputs }) = self.states.get(need) {
                needs.insert(need.clone(), json!({"result": result.needs_result(), "outputs": outputs}));
            }
        }
        Value::Object(needs)
    }

    fn ancestors_failed(&self, job: &Job) -> bool {
        let workflow = &self.shared.workflow;
        let mut pending: Vec<&str> = job.needs.iter().map(String::as_str).collect();
        let mut seen: Vec<&str> = Vec::new();
        while let Some(id) = pending.pop() {
            if seen.contains(&id) {
                continue;
            }
            seen.push(id);
            if matches!(self.states.get(id), Some(State::Done { result: JobResult::Failure, .. })) {
                return true;
            }
            if let Some(ancestor) = workflow.jobs.get(id) {
                pending.extend(ancestor.needs.iter().map(String::as_str));
            }
        }
        false
    }

    fn contexts(&self, job: &Job) -> Contexts {
        let options = &self.shared.options;
        let object = |map: &IndexMap<String, String>| {
            Value::Object(map.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect())
        };
        let mut ctx = Contexts::default();
        ctx.set("github", Value::Object(self.shared.github.clone()));
        ctx.set("needs", self.needs_context(job));
        ctx.set("inputs", Value::Object(options.inputs.clone()));
        ctx.set("vars", object(&options.vars));
        ctx.set("secrets", object(&options.secrets));
        ctx.set("env", object(&options.env));
        ctx.status = if self.shared.cancel.is_cancelled() {
            Status::Cancelled
        } else if self.ancestors_failed(job) {
            Status::Failure
        } else {
            Status::Success
        };
        ctx
    }

    /// Evaluates what a calling job passes on: its `with:` and the secrets
    /// the called workflow may see.
    fn call(&self, job: &Job, uses: &str, ctx: &Contexts) -> Result<(Value, IndexMap<String, String>)> {
        if self.depth >= MAX_CALL_DEPTH {
            bail!("'{uses}' is nested more than {MAX_CALL_DEPTH} workflows deep");
        }
        let with = expr::eval_value(&job.with, ctx).map_err(|e| anyhow!("in 'with': {e}"))?;
        let secrets = passed_secrets(job, &self.shared.options.secrets, ctx)?;
        Ok((with, secrets))
    }

    /// Runs the jobs in `wanted` to the end, each after the jobs it needs.
    fn drive(&mut self, wanted: &[String]) -> Result<()> {
        let shared = self.shared.clone();
        let (tx, rx) = mpsc::channel::<(String, JobOutcome)>();
        let mut running_total = 0usize;
        loop {
            // Promote every job whose needs are finished, and close the
            // jobs with nothing left to run.
            let mut progressed = true;
            while progressed {
                progressed = false;
                for id in wanted {
                    let ready = matches!(self.states[id], State::Waiting)
                        && shared.workflow.jobs[id]
                            .needs
                            .iter()
                            .all(|need| matches!(self.states.get(need), Some(State::Done { .. }) | None));
                    if ready {
                        let state = self.prepare(id);
                        self.states.insert(id.clone(), state);
                        progressed = true;
                    }
                }
                for (_, state) in self.states.iter_mut() {
                    if let State::Running(active) = state
                        && active.running == 0
                        && active.queue.is_empty()
                    {
                        let (result, outputs) = aggregate(&active.finished);
                        *state = State::Done { result, outputs };
                        progressed = true;
                    }
                }
            }

            // Start legs while there is room.
            let mut idle = false;
            for (id, state) in self.states.iter_mut() {
                let State::Running(active) = state else { continue };
                while active.running < active.max_parallel && running_total < self.parallel {
                    let Some(work) = active.queue.pop_front() else { break };
                    if active.cancel.is_cancelled() {
                        let reason = "cancelled before it started".to_string();
                        match &work {
                            Work::Call(call) => shared.finish_unrun(call.leg(), JobResult::Cancelled, reason),
                            Work::Job(_) => {
                                shared.mark_unrun(work.key(), work.name(), JobResult::Cancelled, reason)
                            }
                        }
                        active.finished.push((JobResult::Cancelled, IndexMap::new()));
                        continue;
                    }
                    active.running += 1;
                    running_total += 1;
                    let (shared, tx, id) = (shared.clone(), tx.clone(), id.clone());
                    let (resume, depth, parallel) = (self.resume.clone(), self.depth, self.parallel);
                    thread::spawn(move || {
                        let outcome = match work {
                            Work::Job(spec) => job::run_job(shared, *spec),
                            Work::Call(call) => run_call(&shared, *call, resume, depth, parallel),
                        };
                        let _ = tx.send((id, outcome));
                    });
                }
                idle |= active.running == 0 && active.queue.is_empty();
            }
            if idle {
                continue;
            }
            if running_total == 0 {
                return Ok(());
            }

            let (id, outcome) = rx.recv().map_err(|_| anyhow!("a job ended without reporting its result"))?;
            running_total -= 1;
            if let Some(State::Running(active)) = self.states.get_mut(&id) {
                active.running -= 1;
                if outcome.result == JobResult::Failure && !outcome.tolerated && active.fail_fast {
                    active.cancel.cancel();
                }
                let result = if outcome.result == JobResult::Failure && outcome.tolerated {
                    JobResult::Success
                } else {
                    outcome.result
                };
                active.finished.push((result, outcome.outputs));
            }
        }
    }
}

impl Shared {
    /// Records a job that ends without running any step.
    fn finish_unrun(&self, leg: Leg, result: JobResult, reason: String) {
        let (key, name) = (leg.key.to_string(), leg.name.to_string());
        self.record_job(leg, "");
        self.mark_unrun(&key, &name, result, reason);
    }

    fn mark_unrun(&self, key: &str, name: &str, result: JobResult, reason: String) {
        self.update_job(key, |record| {
            record.result = Some(result);
            record.reason = Some(reason.clone());
            record.steps.clear();
            record.outputs.clear();
            record.workspace = None;
            record.duration_ms = 0;
        });
        self.reporter.emit(Event::JobSkipped {
            job: key.to_string(),
            name: name.to_string(),
            result,
            reason,
        });
    }

    /// Creates the record of a job leg, or resets the one an earlier
    /// attempt left, and returns its directory number.
    fn record_job(&self, leg: Leg, backend: &str) -> usize {
        let mut record = self.record.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = record.jobs.iter_mut().find(|j| j.key == leg.key) {
            existing.name = leg.name.to_string();
            existing.matrix = leg.matrix;
            existing.workflow_file = self.workflow_file.clone();
            (existing.index, existing.total) = leg.position;
            existing.backend = backend.to_string();
            existing.result = None;
            existing.reason = None;
            return existing.number;
        }
        let number = record.jobs.iter().map(|j| j.number).max().unwrap_or(0) + 1;
        record.jobs.push(JobRecord {
            key: leg.key.to_string(),
            id: leg.id.to_string(),
            name: leg.name.to_string(),
            matrix: leg.matrix,
            workflow_file: self.workflow_file.clone(),
            index: leg.position.0,
            total: leg.position.1,
            number,
            backend: backend.to_string(),
            os: None,
            result: None,
            reason: None,
            outputs: IndexMap::new(),
            started_at: util::now_ms(),
            duration_ms: 0,
            workspace: None,
            steps: Vec::new(),
        });
        number
    }
}

impl Scheduler {
    /// Turns a job whose needs are all finished into its legs, or into a
    /// final result when it does not run.
    fn prepare(&self, id: &str) -> State {
        let job = &self.shared.workflow.jobs[id];
        let full_id = format!("{}{id}", self.prefix);
        let plain_name = format!(
            "{}{}",
            self.name_prefix,
            job.name.clone().filter(|n| !expr::has_expression(n)).unwrap_or_else(|| id.to_string())
        );
        let done = |result| State::Done { result, outputs: IndexMap::new() };
        let unrun = |result, reason: String| {
            let leg =
                Leg { id: &full_id, key: &full_id, name: &plain_name, matrix: Map::new(), position: (0, 1) };
            self.shared.finish_unrun(leg, result, reason);
            done(result)
        };

        // A job that already passed keeps its result when resuming.
        let prior = self.prior(&full_id);
        if !prior.is_empty()
            && prior.iter().all(|p| p.result == Some(JobResult::Success) && !self.selected(p))
        {
            let outputs = prior.iter().flat_map(|p| p.outputs.clone()).collect();
            self.shared.reporter.emit(Event::Note {
                job: None,
                message: format!("kept {plain_name}: it passed in an earlier attempt"),
            });
            return State::Done { result: JobResult::Success, outputs };
        }
        if self.shared.cancel.is_cancelled() {
            return unrun(JobResult::Cancelled, "the run was cancelled".to_string());
        }

        let ctx = self.contexts(job);
        let blocked: Vec<String> = job
            .needs
            .iter()
            .filter_map(|need| match self.states.get(need) {
                Some(State::Done { result: JobResult::Success, .. }) => None,
                Some(State::Done { result, .. }) => Some(format!(
                    "'{need}' ({})",
                    match result {
                        JobResult::Unsupported => "not runnable here",
                        other => other.as_str(),
                    }
                )),
                _ => Some(format!("'{need}'")),
            })
            .collect();
        let condition = job.condition.as_deref().unwrap_or("success()");
        let asks_status = expr::parse(condition.trim().trim_start_matches("${{").trim_end_matches("}}"))
            .map(|e| e.calls_any(STATUS_FUNCTIONS))
            .unwrap_or(false);
        if !blocked.is_empty() && (!asks_status || job.condition.is_none()) {
            return unrun(JobResult::Skipped, format!("needs {}", blocked.join(", ")));
        }
        match expr::eval_condition(condition, &ctx) {
            Ok(true) => {}
            Ok(false) => return unrun(JobResult::Skipped, format!("if: {}", condition.trim())),
            Err(error) => return unrun(JobResult::Failure, format!("in 'if': {error}")),
        }
        let strategy = job.strategy.clone().unwrap_or_default();
        let evaluated = (|| -> Result<_> {
            let matrix = expr::eval_value(&strategy.matrix, &ctx)?;
            let combinations = workflow::expand_matrix(&matrix).map_err(|e| anyhow!(e))?;
            let fail_fast = match &strategy.fail_fast {
                Value::Null => true,
                other => expr::is_truthy(&expr::eval_value(other, &ctx)?),
            };
            let max_parallel = match expr::eval_value(&strategy.max_parallel, &ctx)? {
                Value::Number(n) => n.as_u64().unwrap_or(0) as usize,
                _ => 0,
            };
            Ok((combinations, fail_fast, max_parallel))
        })();
        let (combinations, fail_fast, max_parallel) = match evaluated {
            Ok(parts) => parts,
            Err(error) => return unrun(JobResult::Failure, format!("in 'strategy': {error:#}")),
        };
        if combinations.is_empty() {
            return unrun(JobResult::Skipped, "the matrix is empty".to_string());
        }

        let total = combinations.len();
        let mut active = Active {
            queue: VecDeque::new(),
            running: 0,
            finished: Vec::new(),
            cancel: self.shared.cancel.child(),
            fail_fast,
            max_parallel: if max_parallel == 0 { usize::MAX } else { max_parallel },
        };
        let from = self.resume.as_ref().and_then(|r| r.from.as_ref());
        for (index, matrix) in combinations.into_iter().enumerate() {
            let key = if total == 1 { full_id.clone() } else { format!("{full_id}.{}", index + 1) };
            let strategy_ctx = json!({"fail-fast": fail_fast, "job-index": index, "job-total": total, "max-parallel": if max_parallel == 0 { total } else { max_parallel }});
            let leg_ctx = ctx
                .clone()
                .with("matrix", Value::Object(matrix.clone()))
                .with("strategy", strategy_ctx.clone());
            let name = format!(
                "{}{}",
                self.name_prefix,
                match &job.name {
                    Some(name) => expr::eval_string(name, &leg_ctx).unwrap_or_else(|_| name.clone()),
                    None => workflow::combination_name(id, &matrix),
                }
            );
            if let Some(uses) = &job.uses {
                match self.call(job, uses, &leg_ctx) {
                    Ok((with, secrets)) => active.queue.push_back(Work::Call(Box::new(Call {
                        id: full_id.clone(),
                        key,
                        name,
                        matrix,
                        position: (index, total),
                        uses: uses.clone(),
                        with,
                        secrets,
                        cancel: active.cancel.clone(),
                    }))),
                    Err(error) => {
                        let leg =
                            Leg { id: &full_id, key: &key, name: &name, matrix, position: (index, total) };
                        self.shared.finish_unrun(leg, JobResult::Failure, format!("{error:#}"));
                        active.finished.push((JobResult::Failure, IndexMap::new()));
                    }
                }
                continue;
            }
            let before = prior.iter().find(|p| p.key == key);
            if let Some(before) = before
                && before.result == Some(JobResult::Success)
                && !self.selected(before)
            {
                active.finished.push((JobResult::Success, before.outputs.clone()));
                continue;
            }
            let (runs_on, container, services) = match (
                expr::eval_value(&job.runs_on, &leg_ctx),
                expr::eval_value(&job.container, &leg_ctx),
                expr::eval_value(&job.services, &leg_ctx),
            ) {
                (Ok(a), Ok(b), Ok(c)) => (a, b, c),
                (a, b, c) => {
                    let error = [a.err(), b.err(), c.err()]
                        .into_iter()
                        .flatten()
                        .next()
                        .map(|e| e.to_string())
                        .unwrap_or_default();
                    let leg = Leg { id: &full_id, key: &key, name: &name, matrix, position: (index, total) };
                    self.shared.finish_unrun(
                        leg,
                        JobResult::Failure,
                        format!("in 'runs-on' or 'container': {error}"),
                    );
                    active.finished.push((JobResult::Failure, IndexMap::new()));
                    continue;
                }
            };
            let has_services = services.as_object().is_some_and(|m| !m.is_empty());
            let placement = place(&runs_on, &container, has_services, &self.shared.options);
            if let Placement::Unsupported(reason) = &placement {
                let leg = Leg { id: &full_id, key: &key, name: &name, matrix, position: (index, total) };
                self.shared.finish_unrun(leg, JobResult::Unsupported, reason.clone());
                active.finished.push((JobResult::Unsupported, IndexMap::new()));
                continue;
            }
            if self.shared.options.backend == BackendMode::Host && target_os(&labels(&runs_on)) != Os::host()
            {
                self.shared.reporter.emit(Event::Note {
                    job: Some(key.clone()),
                    message: format!(
                        "--host: '{}' is running on {}, results may differ from GitHub",
                        labels(&runs_on).join(", "),
                        Os::host().runner_name()
                    ),
                });
            }

            let resume_from = match before {
                Some(before)
                    if matches!(before.result, Some(JobResult::Failure | JobResult::Cancelled) | None)
                        || self.selected(before) =>
                {
                    let index = match from {
                        Some(selector) => step_index(job, selector).ok(),
                        None => before.first_failed_step().map(|s| s.index).filter(|i| *i < job.steps.len()),
                    };
                    Some(index.unwrap_or(0))
                }
                _ => None,
            };
            let number = self.shared.record_job(
                Leg {
                    id: &full_id,
                    key: &key,
                    name: &name,
                    matrix: matrix.clone(),
                    position: (index, total),
                },
                &placement.describe(),
            );
            active.queue.push_back(Work::Job(Box::new(JobSpec {
                key,
                number,
                job: job.clone(),
                name,
                matrix,
                strategy: strategy_ctx,
                needs: self.needs_context(job),
                placement,
                resume_from,
                cancel: active.cancel.clone(),
            })));
        }
        State::Running(active)
    }
}

/// Declared inputs with what was given, in the declared types. Used for
/// `workflow_dispatch` and for `workflow_call`.
pub fn typed_inputs(
    declared: Option<&Map<String, Value>>,
    given: &IndexMap<String, String>,
) -> Result<Map<String, Value>> {
    let mut inputs = Map::new();
    for (name, definition) in declared.into_iter().flatten() {
        let kind = definition.get("type").and_then(Value::as_str).unwrap_or("string");
        let raw = given.get(name).cloned().or_else(|| definition.get("default").map(expr::to_display));
        let Some(raw) = raw else {
            if definition.get("required").is_some_and(expr::is_truthy) {
                bail!("input '{name}' is required");
            }
            inputs.insert(name.clone(), if kind == "boolean" { json!(false) } else { json!("") });
            continue;
        };
        inputs.insert(
            name.clone(),
            match kind {
                "boolean" => json!(raw.eq_ignore_ascii_case("true")),
                "number" => raw
                    .parse::<f64>()
                    .map(expr::num)
                    .map_err(|_| anyhow!("input '{name}' must be a number"))?,
                _ => json!(raw),
            },
        );
    }
    for (name, value) in given {
        if !inputs.contains_key(name) {
            inputs.insert(name.clone(), json!(value));
        }
    }
    Ok(inputs)
}

/// Finds the file a `jobs.<id>.uses` points at: in this repository, or in
/// another one, which is downloaded like an action.
fn called_workflow(shared: &Shared, uses: &str) -> Result<std::path::PathBuf> {
    if uses.starts_with("./") {
        return Ok(shared.repo.root.join(uses));
    }
    let (name, git_ref) =
        uses.rsplit_once('@').ok_or_else(|| anyhow!("'{uses}' must be './path' or 'owner/repo/path@ref'"))?;
    let mut parts = name.splitn(3, '/');
    let (Some(owner), Some(repo), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
        bail!("'{uses}' must be './path' or 'owner/repo/path@ref'");
    };
    let reporter = shared.reporter.clone();
    let root = crate::action::fetch(
        &shared.store.actions_dir(),
        owner,
        repo,
        git_ref,
        shared.options.offline,
        &|message| reporter.emit(Event::Note { job: None, message }),
    )?;
    Ok(root.join(path))
}

/// The secrets a calling job hands to the workflow it calls: all of its
/// own with `secrets: inherit`, or the ones it maps by name.
fn passed_secrets(
    job: &Job,
    own: &IndexMap<String, String>,
    ctx: &Contexts,
) -> Result<IndexMap<String, String>> {
    Ok(match &job.secrets {
        Value::String(word) if word == "inherit" => own.clone(),
        Value::Object(map) => {
            let mut passed = IndexMap::new();
            for (name, template) in map {
                let value = match template {
                    Value::String(text) => {
                        expr::eval_string(text, ctx).map_err(|e| anyhow!("in 'secrets.{name}': {e}"))?
                    }
                    other => expr::to_display(other),
                };
                passed.insert(name.clone(), value);
            }
            passed
        }
        _ => IndexMap::new(),
    })
}

/// Loads the workflow a job calls and builds the state its jobs share:
/// the caller's run, with the called workflow's inputs and secrets.
/// Also returns the `on.workflow_call` definition.
fn enter_call(
    parent: &Arc<Shared>,
    uses: &str,
    with: &Value,
    secrets: IndexMap<String, String>,
    cancel: Cancel,
) -> Result<(Arc<Shared>, Value)> {
    let path = called_workflow(parent, uses)?;
    let workflow = workflow::load(&path)?;
    let problems = workflow::check(&workflow);
    if !problems.is_empty() {
        bail!("{}", problems.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "));
    }
    let Some(definition) = workflow.events.get("workflow_call").cloned() else {
        bail!("'{uses}' is not a reusable workflow: it has no 'on: workflow_call'");
    };
    let given: IndexMap<String, String> = with
        .as_object()
        .map(|map| map.iter().map(|(k, v)| (k.clone(), expr::to_display(v))).collect())
        .unwrap_or_default();
    let mut options = parent.options.clone();
    options.inputs = typed_inputs(definition.get("inputs").and_then(Value::as_object), &given)?;
    options.secrets = secrets;
    options.jobs = Vec::new();
    let shared = Arc::new(Shared {
        store: parent.store.clone(),
        run_id: parent.run_id.clone(),
        repo: parent.repo.clone(),
        workflow_file: Some(workflow_file(&parent.repo, &workflow)),
        workflow,
        options,
        reporter: parent.reporter.clone(),
        record: parent.record.clone(),
        cancel,
        github: parent.github.clone(),
        event_payload: parent.event_payload.clone(),
        cache: parent.cache.clone(),
    });
    Ok((shared, definition))
}

/// Runs a called workflow as part of the same run. Its jobs are recorded
/// under the caller's key (`caller/job`), and the call ends with one result
/// and the outputs the called workflow declares.
fn run_call(
    parent: &Arc<Shared>,
    call: Call,
    resume: Option<Arc<Resume>>,
    depth: usize,
    parallel: usize,
) -> JobOutcome {
    let attempt = (|| -> Result<JobOutcome> {
        let (shared, definition) =
            enter_call(parent, &call.uses, &call.with, call.secrets.clone(), call.cancel.clone())?;
        let wanted = wanted_jobs(&shared.workflow, &[])?;
        // A setup error from a previous attempt is superseded by the called jobs.
        {
            let mut record = parent.record.lock().unwrap_or_else(|e| e.into_inner());
            record.jobs.retain(|job| job.key != call.key);
        }
        let mut scheduler = Scheduler {
            shared: shared.clone(),
            resume,
            states: wanted.iter().map(|id| (id.clone(), State::Waiting)).collect(),
            prefix: format!("{}/", call.key),
            name_prefix: format!("{} / ", call.name),
            depth: depth + 1,
            parallel,
        };
        scheduler.drive(&wanted)?;

        let mut jobs = Map::new();
        let mut finished = Vec::new();
        for (id, state) in &scheduler.states {
            if let State::Done { result, outputs } = state {
                jobs.insert(id.clone(), json!({"result": result.needs_result(), "outputs": outputs}));
                finished.push((*result, IndexMap::new()));
            }
        }
        let (result, _) = aggregate(&finished);
        let ctx = Contexts::default()
            .with("github", Value::Object(shared.github.clone()))
            .with("jobs", Value::Object(jobs))
            .with("inputs", Value::Object(shared.options.inputs.clone()));
        let mut outputs = IndexMap::new();
        for (name, output) in definition.get("outputs").and_then(Value::as_object).into_iter().flatten() {
            if let Some(Value::String(template)) = output.get("value") {
                outputs.insert(name.clone(), expr::eval_string(template, &ctx).unwrap_or_default());
            }
        }
        Ok(JobOutcome { result, outputs, tolerated: false })
    })();
    attempt.unwrap_or_else(|error| {
        parent.finish_unrun(call.leg(), JobResult::Failure, format!("{error:#}"));
        JobOutcome { result: JobResult::Failure, outputs: IndexMap::new(), tolerated: false }
    })
}

fn aggregate(finished: &[(JobResult, IndexMap<String, String>)]) -> (JobResult, IndexMap<String, String>) {
    let any = |wanted: JobResult| finished.iter().any(|(result, _)| *result == wanted);
    let result = if any(JobResult::Failure) {
        JobResult::Failure
    } else if any(JobResult::Cancelled) {
        JobResult::Cancelled
    } else if any(JobResult::Success) {
        JobResult::Success
    } else if any(JobResult::Unsupported) {
        JobResult::Unsupported
    } else {
        JobResult::Skipped
    };
    (result, finished.iter().flat_map(|(_, outputs)| outputs.clone()).collect())
}

pub fn execute(plan: Plan, reporter: Arc<dyn Reporter>, cancel: Cancel) -> Result<RunRecord> {
    let Plan { repo, workflow, mut options, store, resume } = plan;
    if options.parallel == 0 {
        options.parallel = (thread::available_parallelism().map_or(4, |n| n.get()) / 4).clamp(1, 4);
    }
    if options.keep == 0 {
        options.keep = 10;
    }
    let wanted = wanted_jobs(&workflow, &options.jobs)?;
    if let Some(resume) = &resume
        && let Some(selector) = &resume.from
    {
        let jobs: Vec<&Job> = resume
            .record
            .jobs
            .iter()
            .filter(|j| match &resume.job {
                Some(job) => j.key == *job || j.id == *job || j.name == *job,
                None => j.result != Some(JobResult::Success),
            })
            .filter_map(|j| workflow.jobs.get(&j.id))
            .collect();
        if jobs.is_empty() {
            bail!("--from needs a job to apply to; name one with --job");
        }
        for job in jobs {
            step_index(job, selector)?;
        }
    }

    let record = match &resume {
        Some(resume) => {
            let mut record = resume.record.clone();
            record.attempt += 1;
            record.status = RunStatus::Running;
            record.started_at = util::now_ms();
            record.finished_at = None;
            record
        }
        None => RunRecord {
            id: util::new_run_id(),
            repo: repo.root.clone(),
            workflow: workflow_file(&repo, &workflow),
            workflow_name: workflow.display_name(),
            event: options.event.clone(),
            event_payload: options.event_payload.clone().unwrap_or(Value::Null),
            inputs: options.inputs.clone(),
            attempt: 1,
            started_at: util::now_ms(),
            finished_at: None,
            status: RunStatus::Running,
            options: serde_json::to_value(&options)?,
            jobs: Vec::new(),
        },
    };
    store.save(&record)?;
    reporter.emit(Event::RunStarted {
        run_id: record.id.clone(),
        workflow: record.workflow_name.clone(),
        file: record.workflow.clone(),
        trigger: record.event.clone(),
        attempt: record.attempt,
    });

    let parallel = options.parallel;
    let keep = options.keep;
    let mut shared = build_shared(repo, workflow, options, store, record, reporter, cancel);
    shared.cache = Some(Arc::default());
    let shared = Arc::new(shared);
    let mut scheduler = Scheduler {
        shared: shared.clone(),
        resume: resume.map(Arc::new),
        states: wanted.iter().map(|id| (id.clone(), State::Waiting)).collect(),
        prefix: String::new(),
        name_prefix: String::new(),
        depth: 0,
        parallel,
    };
    scheduler.drive(&wanted)?;

    let mut record = shared.record.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let has = |wanted: JobResult| record.jobs.iter().any(|j| j.result == Some(wanted));
    record.status = if shared.cancel.is_cancelled() {
        RunStatus::Cancelled
    } else if has(JobResult::Failure) {
        RunStatus::Failure
    } else if has(JobResult::Cancelled) {
        RunStatus::Cancelled
    } else if has(JobResult::Success) {
        RunStatus::Success
    } else {
        RunStatus::Nothing
    };
    record.finished_at = Some(util::now_ms());
    shared.store.save(&record)?;
    shared.reporter.emit(Event::RunFinished { summary: summarize(&record, &shared.store) });
    // Records are small and kept for a while; workspaces hold whole build
    // trees, so only the newest runs keep theirs.
    const WORKSPACES_KEPT: usize = 2;
    for (age, id) in shared.store.list().into_iter().rev().enumerate() {
        if id == record.id {
            continue;
        }
        if age >= keep {
            shared.store.remove_run(&id);
        } else if age >= WORKSPACES_KEPT {
            let _ = util::remove_tree(&shared.store.home.join("w").join(&id));
        }
    }
    Ok(record)
}

/// The `needs` context of a job, read back from a run's record. `prefix`
/// is the chain of callers when the job is inside a reusable workflow.
fn recorded_needs(record: &RunRecord, prefix: &str, job: &Job) -> Map<String, Value> {
    let mut needs = Map::new();
    for need in &job.needs {
        let full = format!("{prefix}{need}");
        let inside = format!("{full}/");
        let legs: Vec<(JobResult, IndexMap<String, String>)> = record
            .jobs
            .iter()
            .filter(|j| j.id == full || j.id.starts_with(&inside))
            .map(|j| (j.result.unwrap_or(JobResult::Skipped), j.outputs.clone()))
            .collect();
        let (result, outputs) = aggregate(&legs);
        needs.insert(need.clone(), json!({"result": result.needs_result(), "outputs": outputs}));
    }
    needs
}

/// Rebuilds the environment a step of a recorded job ran in, so a command
/// or a shell can be started inside it.
pub fn step_environment(
    repo: RepoInfo,
    workflow: Workflow,
    mut options: RunOptions,
    store: Store,
    record: &RunRecord,
    job_selector: Option<&str>,
    step_selector: Option<&str>,
) -> Result<StepEnvironment> {
    let candidates: Vec<&JobRecord> = match job_selector {
        Some(selector) => record.select_jobs(selector),
        None => record.jobs.iter().filter(|j| j.result == Some(JobResult::Failure)).collect(),
    };
    let job_record = match candidates.as_slice() {
        [one] => *one,
        [] if job_selector.is_some() => {
            bail!("run {} has no job '{}'", record.id, job_selector.unwrap_or_default())
        }
        [] => bail!("run {} has no failed job; name one with --job", record.id),
        many => bail!(
            "more than one job matches; pick one with --job: {}",
            many.iter().map(|j| j.key.as_str()).collect::<Vec<_>>().join(", ")
        ),
    };
    if job_record.steps.is_empty() {
        bail!(
            "job '{}' never ran a step ({})",
            job_record.key,
            job_record.reason.clone().unwrap_or_default()
        );
    }
    options.event = record.event.clone();
    options.inputs = record.inputs.clone();
    let mut shared = Arc::new(build_shared(
        repo,
        workflow,
        options,
        store,
        record.clone(),
        Arc::new(SilentReporter),
        Cancel::new(),
    ));

    // A job inside a reusable workflow is recorded as `caller/job`. Walk
    // down the callers, entering each called workflow as the run did.
    let segments: Vec<&str> = job_record.id.split('/').collect();
    let mut prefix = String::new();
    for caller_key in &segments[..segments.len() - 1] {
        let caller_id = if shared.workflow.jobs.contains_key(*caller_key) {
            *caller_key
        } else {
            // A matrix leg: `call.2` is leg 2 of job `call`.
            caller_key.rsplit_once('.').map_or(*caller_key, |(id, _)| id)
        };
        let caller = shared
            .workflow
            .jobs
            .get(caller_id)
            .ok_or_else(|| anyhow!("job '{caller_id}' is no longer in the workflow"))?
            .clone();
        let uses =
            caller.uses.clone().ok_or_else(|| anyhow!("job '{caller_id}' no longer calls a workflow"))?;
        let ctx = Contexts::default()
            .with("github", Value::Object(shared.github.clone()))
            .with("needs", Value::Object(recorded_needs(record, &prefix, &caller)))
            .with("inputs", Value::Object(shared.options.inputs.clone()))
            .with("matrix", json!({}));
        let with =
            expr::eval_value(&caller.with, &ctx).map_err(|e| anyhow!("in 'with' of '{caller_id}': {e}"))?;
        let secrets = passed_secrets(&caller, &shared.options.secrets, &ctx)?;
        shared = enter_call(&shared, &uses, &with, secrets, Cancel::new())?.0;
        prefix = format!("{prefix}{caller_key}/");
    }
    let job_id = segments[segments.len() - 1];
    let job = shared
        .workflow
        .jobs
        .get(job_id)
        .ok_or_else(|| anyhow!("job '{}' is no longer in the workflow", job_record.id))?
        .clone();
    let index = match step_selector {
        Some(selector) => step_index(&job, selector)?,
        None => job_record
            .steps
            .iter()
            .find(|s| s.conclusion == Some(Conclusion::Failure))
            .or(job_record.steps.last())
            .map_or(0, |s| s.index)
            .min(job.steps.len().saturating_sub(1)),
    };
    let needs = recorded_needs(record, &prefix, &job);
    let ctx = Contexts::default()
        .with("github", Value::Object(shared.github.clone()))
        .with("matrix", Value::Object(job_record.matrix.clone()))
        .with("needs", Value::Object(needs.clone()))
        .with("inputs", Value::Object(shared.options.inputs.clone()));
    let runs_on = expr::eval_value(&job.runs_on, &ctx).unwrap_or(Value::Null);
    let container = expr::eval_value(&job.container, &ctx).unwrap_or(Value::Null);
    let placement = place(&runs_on, &container, false, &shared.options);
    let spec = JobSpec {
        key: job_record.key.clone(),
        number: job_record.number,
        name: job_record.name.clone(),
        matrix: job_record.matrix.clone(),
        strategy: json!({"fail-fast": true, "job-index": job_record.index, "job-total": job_record.total, "max-parallel": job_record.total}),
        needs: Value::Object(needs),
        placement,
        resume_from: Some(index),
        cancel: Cancel::new(),
        job,
    };
    job::rebuild(shared, spec, index)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(backend: BackendMode) -> RunOptions {
        RunOptions { backend, ..RunOptions::default() }
    }

    #[test]
    fn operating_systems() {
        let os = |labels: &[&str]| target_os(&labels.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(os(&["ubuntu-latest"]), Os::Linux);
        assert_eq!(os(&["windows-2025"]), Os::Windows);
        assert_eq!(os(&["macos-15"]), Os::Macos);
        assert_eq!(os(&["self-hosted", "linux", "x64"]), Os::Linux);
        assert_eq!(os(&["self-hosted"]), Os::host());
        assert_eq!(os(&["blacksmith-4vcpu-ubuntu-2404"]), Os::Linux);
        assert_eq!(os(&["something-custom"]), Os::Linux);
    }

    #[test]
    fn label_shapes() {
        assert_eq!(labels(&json!("ubuntu-latest")), ["ubuntu-latest"]);
        assert_eq!(labels(&json!(["self-hosted", "linux"])), ["self-hosted", "linux"]);
        assert_eq!(labels(&json!({"group": "big", "labels": ["windows-latest"]})), ["windows-latest"]);
        assert_eq!(default_image(&["ubuntu-22.04".to_string()]), "ghcr.io/catthehacker/ubuntu:act-22.04");
        assert_eq!(default_image(&["ubuntu-latest".to_string()]), "ghcr.io/catthehacker/ubuntu:act-latest");
    }

    #[test]
    fn placement() {
        let host_label = match Os::host() {
            Os::Windows => "windows-latest",
            Os::Macos => "macos-latest",
            Os::Linux => "ubuntu-latest",
        };
        let other_label = if Os::host() == Os::Macos { "windows-latest" } else { "macos-latest" };
        assert_eq!(
            place(&json!(host_label), &Value::Null, false, &options(BackendMode::Auto)),
            Placement::Host
        );
        assert!(matches!(
            place(&json!(other_label), &Value::Null, false, &options(BackendMode::Auto)),
            Placement::Unsupported(_)
        ));
        assert_eq!(
            place(&json!(other_label), &Value::Null, false, &options(BackendMode::Host)),
            Placement::Host
        );
    }

    #[test]
    fn job_selection_pulls_in_needs() {
        let workflow = workflow::parse_str(
            std::path::Path::new("w.yml"),
            "on: push\njobs:\n  a:\n    runs-on: x\n    steps: [{run: a}]\n  b:\n    runs-on: x\n    needs: a\n    steps: [{run: b}]\n  c:\n    name: Other\n    runs-on: x\n    steps: [{run: c, id: cc}, {run: d, name: Named}]\n",
        )
        .unwrap();
        assert_eq!(wanted_jobs(&workflow, &[]).unwrap(), ["a", "b", "c"]);
        assert_eq!(wanted_jobs(&workflow, &["b".to_string()]).unwrap(), ["a", "b"]);
        assert_eq!(wanted_jobs(&workflow, &["Other".to_string()]).unwrap(), ["c"]);
        assert!(
            wanted_jobs(&workflow, &["zzz".to_string()]).unwrap_err().to_string().contains("no job 'zzz'")
        );

        let c = &workflow.jobs["c"];
        assert_eq!(step_index(c, "2").unwrap(), 1);
        assert_eq!(step_index(c, "cc").unwrap(), 0);
        assert_eq!(step_index(c, "Named").unwrap(), 1);
        assert!(step_index(c, "9").is_err());
        assert!(step_index(c, "nope").is_err());
    }

    #[test]
    fn matrix_results_combine() {
        let leg = |r| (r, IndexMap::new());
        assert_eq!(aggregate(&[leg(JobResult::Success), leg(JobResult::Unsupported)]).0, JobResult::Success);
        assert_eq!(aggregate(&[leg(JobResult::Success), leg(JobResult::Failure)]).0, JobResult::Failure);
        assert_eq!(aggregate(&[leg(JobResult::Unsupported)]).0, JobResult::Unsupported);
        assert_eq!(aggregate(&[leg(JobResult::Skipped)]).0, JobResult::Skipped);
    }
}
