//! What a run tells the outside world while it happens and when it ends.
//!
//! The runner emits [`Event`]s; a [`Reporter`] turns them into terminal
//! output or one JSON object per line. The [`Summary`] at the end is the
//! same data in both forms, and is what an agent should read.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader, IsTerminal, Write};
use std::path::Path;
use std::sync::Mutex;

use serde::Serialize;

use crate::store::{Annotation, Conclusion, JobResult, RunRecord, RunStatus, Store};
use crate::util;

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    RunStarted {
        run_id: String,
        workflow: String,
        file: String,
        trigger: String,
        attempt: u32,
    },
    JobStarted {
        job: String,
        name: String,
        backend: String,
    },
    /// The job did not run: skipped by a condition, or not runnable here.
    JobSkipped {
        job: String,
        name: String,
        result: JobResult,
        reason: String,
    },
    StepStarted {
        job: String,
        index: usize,
        name: String,
    },
    Log {
        job: String,
        index: usize,
        line: String,
    },
    Annotation {
        job: String,
        index: usize,
        annotation: Annotation,
    },
    StepFinished {
        job: String,
        index: usize,
        name: String,
        conclusion: Conclusion,
        outcome: Conclusion,
        exit_code: Option<i32>,
        duration_ms: u64,
    },
    JobFinished {
        job: String,
        name: String,
        result: JobResult,
        duration_ms: u64,
    },
    /// Something the user should know that is not a step's output.
    Note {
        job: Option<String>,
        message: String,
    },
    RunFinished {
        summary: Summary,
    },
}

pub trait Reporter: Send + Sync {
    fn emit(&self, event: Event);
}

#[derive(Debug, Clone, Serialize)]
pub struct JobSummary {
    pub job: String,
    pub name: String,
    pub result: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub backend: String,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Failure {
    pub job: String,
    pub job_name: String,
    pub step_index: usize,
    pub step: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// `file:line` of the step in the workflow.
    pub location: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub annotations: Vec<Annotation>,
    /// The lines of the step's log most likely to explain the failure.
    pub excerpt: Vec<String>,
    /// Full log of the step.
    pub log: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub run_id: String,
    pub workflow: String,
    pub file: String,
    pub trigger: String,
    pub attempt: u32,
    pub status: String,
    pub duration_ms: u64,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub cancelled: usize,
    /// Jobs that need an OS or tool this machine does not have. They did
    /// not run; a green run with unsupported jobs is not a full pass.
    pub unsupported: usize,
    pub jobs: Vec<JobSummary>,
    pub failures: Vec<Failure>,
    /// Commands that make sense as a next step.
    pub next: Vec<String>,
}

pub fn summarize(record: &RunRecord, store: &Store) -> Summary {
    let count = |result: JobResult| record.jobs.iter().filter(|j| j.result == Some(result)).count();
    let mut failures = Vec::new();
    for job in record.jobs.iter().filter(|j| matches!(j.result, Some(JobResult::Failure))) {
        let Some(step) = job.steps.iter().find(|s| s.conclusion == Some(Conclusion::Failure)) else {
            continue;
        };
        let log = store.job_dir(&record.id, job.number).join(&step.log);
        let workflow = job.workflow_file.as_deref().unwrap_or(&record.workflow);
        failures.push(Failure {
            job: job.key.clone(),
            job_name: job.name.clone(),
            step_index: step.index,
            step: step.name.clone(),
            exit_code: step.exit_code,
            location: if step.line > 0 { format!("{workflow}:{}", step.line) } else { workflow.to_string() },
            annotations: step.annotations.iter().filter(|a| a.level == "error").cloned().collect(),
            excerpt: excerpt(&log, 30),
            log: log.to_string_lossy().into_owned(),
        });
    }
    let mut next = Vec::new();
    if !failures.is_empty() {
        next.push("greenci rerun    # fix, then re-run from the failed step".to_string());
        next.push(
            "greenci exec -- <command>    # run a command in the failed step's environment".to_string(),
        );
    }
    let unsupported = count(JobResult::Unsupported);
    if unsupported > 0 && !crate::backend::docker_available() {
        next.push(
            "start Docker (or, on Windows, install a WSL distribution) to run Linux jobs here, or pass --host to try them on this machine".to_string(),
        );
    }
    Summary {
        run_id: record.id.clone(),
        workflow: record.workflow_name.clone(),
        file: record.workflow.clone(),
        trigger: record.event.clone(),
        attempt: record.attempt,
        status: record.status.as_str().to_string(),
        duration_ms: record.finished_at.unwrap_or_else(util::now_ms).saturating_sub(record.started_at),
        passed: count(JobResult::Success),
        failed: count(JobResult::Failure),
        skipped: count(JobResult::Skipped),
        cancelled: count(JobResult::Cancelled),
        unsupported,
        jobs: record
            .jobs
            .iter()
            .map(|j| JobSummary {
                job: j.key.clone(),
                name: j.name.clone(),
                result: j.result.map_or("running", JobResult::as_str).to_string(),
                reason: j.reason.clone(),
                backend: j.backend.clone(),
                duration_ms: j.duration_ms,
            })
            .collect(),
        failures,
        next,
    }
}

const SIGNALS: &[&str] = &[
    "error",
    "failed",
    "failure",
    "panicked",
    "fatal",
    "traceback",
    "exception",
    "assert",
    "not found",
    "denied",
    "cannot ",
    "undefined",
];

/// Picks the lines of a log that most likely explain a failure: the end of
/// the log, plus earlier lines that look like errors. Agents read this
/// instead of thousands of lines of build output.
pub fn excerpt(log: &Path, tail: usize) -> Vec<String> {
    let Ok(file) = File::open(log) else { return Vec::new() };
    const EARLIER: usize = 12;
    let mut tail_lines = VecDeque::new();
    let mut signals: VecDeque<(String, Option<String>)> = VecDeque::new();
    let mut earlier = 0usize;
    let mut previous_signal = false;
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let line = if line.contains('\u{1b}') { util::strip_ansi(&line) } else { line };
        tail_lines.push_back(line);
        if tail_lines.len() <= tail {
            continue;
        }
        let Some(line) = tail_lines.pop_front() else { break };
        earlier += 1;
        if previous_signal
            && line.trim_start().starts_with("-->")
            && let Some((_, location)) = signals.back_mut()
        {
            *location = Some(clip(&line));
        }
        let lower = line.to_lowercase();
        previous_signal = SIGNALS.iter().any(|signal| lower.contains(signal));
        if previous_signal {
            if signals.len() == EARLIER {
                signals.pop_front();
            }
            signals.push_back((clip(&line), None));
        }
    }
    let mut out: Vec<_> =
        signals.into_iter().flat_map(|(line, location)| [Some(line), location]).flatten().collect();
    if earlier > 0 {
        out.push(format!("... ({} earlier lines not shown)", earlier.saturating_sub(out.len())));
    }
    out.extend(tail_lines.iter().map(|line| clip(line)));
    out
}

fn clip(line: &str) -> String {
    const MAX: usize = 400;
    if line.chars().count() > MAX {
        format!("{}...", line.chars().take(MAX).collect::<String>())
    } else {
        line.to_string()
    }
}

/// One JSON object per line on stdout.
pub struct JsonReporter {
    /// Step output is on disk and in the summary's excerpts; streaming it
    /// too is opt-in.
    pub logs: bool,
}

impl Reporter for JsonReporter {
    fn emit(&self, event: Event) {
        if !self.logs && matches!(event, Event::Log { .. }) {
            return;
        }
        if let Ok(line) = serde_json::to_string(&event) {
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        }
    }
}

/// Collects nothing and prints nothing. The record on disk is the result.
pub struct SilentReporter;

impl Reporter for SilentReporter {
    fn emit(&self, _event: Event) {}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verbosity {
    /// Step results only; the log of a step is shown if it fails.
    Quiet,
    /// Step results and their output as it happens.
    Normal,
}

pub struct HumanReporter {
    verbosity: Verbosity,
    color: bool,
    state: Mutex<HumanState>,
}

#[derive(Default)]
struct HumanState {
    /// Jobs currently running; with more than one, lines are prefixed.
    running: Vec<String>,
    /// The job whose header was printed last.
    current: Option<String>,
}

impl HumanReporter {
    pub fn new(verbosity: Verbosity) -> Self {
        let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
        Self { verbosity, color, state: Mutex::new(HumanState::default()) }
    }

    fn paint(&self, code: &str, text: &str) -> String {
        if self.color { format!("\x1b[{code}m{text}\x1b[0m") } else { text.to_string() }
    }

    fn mark(&self, conclusion: Conclusion) -> String {
        match conclusion {
            Conclusion::Success => self.paint("32", "ok  "),
            Conclusion::Failure => self.paint("1;31", "FAIL"),
            Conclusion::Cancelled => self.paint("33", "stop"),
            Conclusion::Skipped => self.paint("2", "skip"),
        }
    }

    fn job_mark(&self, result: JobResult) -> String {
        match result {
            JobResult::Success => self.paint("1;32", "PASS"),
            JobResult::Failure => self.paint("1;31", "FAIL"),
            JobResult::Cancelled => self.paint("33", "STOP"),
            JobResult::Skipped => self.paint("2", "SKIP"),
            JobResult::Unsupported => self.paint("35", "N/A "),
        }
    }
}

impl Reporter for HumanReporter {
    fn emit(&self, event: Event) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = std::io::stdout().lock();
        let parallel = state.running.len() > 1;
        let prefix = |job: &str| if parallel { format!("[{job}] ") } else { String::new() };
        match event {
            Event::RunStarted { run_id, workflow, file, trigger, attempt } => {
                let attempt = if attempt > 1 { format!("  attempt {attempt}") } else { String::new() };
                let _ = writeln!(
                    out,
                    "{} {workflow} ({file})  on {trigger}  run {run_id}{attempt}",
                    self.paint("1", "greenci")
                );
            }
            Event::JobStarted { job, name, backend } => {
                state.running.push(job.clone());
                state.current = Some(job);
                let _ = writeln!(
                    out,
                    "\n{}  {}",
                    self.paint("1", &name),
                    self.paint("2", &format!("[{backend}]"))
                );
            }
            Event::JobSkipped { name, result, reason, .. } => {
                let _ = writeln!(out, "\n{}  {name}  {}", self.job_mark(result), self.paint("2", &reason));
            }
            Event::StepStarted { job, name, .. } => {
                if self.verbosity == Verbosity::Normal {
                    let _ = writeln!(out, "  {}{}", prefix(&job), self.paint("36", &format!("> {name}")));
                }
            }
            Event::Log { job, line, .. } => {
                if self.verbosity == Verbosity::Normal {
                    let _ = writeln!(out, "  {}{} {line}", prefix(&job), self.paint("2", "|"));
                }
            }
            Event::Annotation { job, annotation, .. } => {
                let code = match annotation.level.as_str() {
                    "error" => "31",
                    "warning" => "33",
                    _ => "36",
                };
                let place = match (&annotation.file, annotation.line) {
                    (Some(file), Some(line)) => format!(" {file}:{line}"),
                    (Some(file), None) => format!(" {file}"),
                    _ => String::new(),
                };
                let _ = writeln!(
                    out,
                    "  {}{}{place}: {}",
                    prefix(&job),
                    self.paint(code, &annotation.level),
                    annotation.message
                );
            }
            Event::StepFinished { job, name, conclusion, outcome, exit_code, duration_ms, .. } => {
                let mut detail = String::new();
                if conclusion != Conclusion::Skipped {
                    detail.push_str(&format!("  {}", util::duration(duration_ms)));
                }
                if let Some(code) = exit_code.filter(|c| *c != 0) {
                    detail.push_str(&format!("  exit {code}"));
                }
                if outcome == Conclusion::Failure && conclusion == Conclusion::Success {
                    detail.push_str("  (failed, continue-on-error)");
                }
                let _ = writeln!(
                    out,
                    "  {}{}  {name}{}",
                    prefix(&job),
                    self.mark(conclusion),
                    self.paint("2", &detail)
                );
            }
            Event::JobFinished { job, name, result, duration_ms } => {
                state.running.retain(|j| j != &job);
                let _ = writeln!(
                    out,
                    "{}  {name}  {}",
                    self.job_mark(result),
                    self.paint("2", &util::duration(duration_ms))
                );
            }
            Event::Note { job, message } => {
                let job = job.map(|j| prefix(&j)).unwrap_or_default();
                let _ = writeln!(out, "  {job}{}", self.paint("33", &message));
            }
            Event::RunFinished { summary } => {
                let _ = writeln!(out);
                print_summary(&mut out, &summary, self, self.verbosity == Verbosity::Quiet, false);
            }
        }
        let _ = out.flush();
    }
}

fn print_summary(
    out: &mut impl Write,
    summary: &Summary,
    style: &HumanReporter,
    with_excerpts: bool,
    list_unsupported: bool,
) {
    let mut parts = Vec::new();
    for (count, label, code) in [
        (summary.passed, "passed", "32"),
        (summary.failed, "failed", "1;31"),
        (summary.cancelled, "cancelled", "33"),
        (summary.skipped, "skipped", "2"),
        (summary.unsupported, "not runnable here", "35"),
    ] {
        if count > 0 {
            parts.push(style.paint(code, &format!("{count} {label}")));
        }
    }
    if parts.is_empty() {
        parts.push("no jobs".to_string());
    }
    let _ = writeln!(out, "{}  {}", parts.join(", "), style.paint("2", &util::duration(summary.duration_ms)));
    for failure in &summary.failures {
        let exit = failure.exit_code.map(|c| format!(", exit {c}")).unwrap_or_default();
        let _ = writeln!(
            out,
            "\n{} {} > {}  ({}{exit})",
            style.paint("1;31", "failed:"),
            failure.job_name,
            failure.step,
            failure.location
        );
        if with_excerpts {
            for line in &failure.excerpt {
                let _ = writeln!(out, "  {} {line}", style.paint("2", "|"));
            }
        }
        let _ = writeln!(out, "  {}", style.paint("2", &format!("log: {}", failure.log)));
    }
    for job in &summary.jobs {
        if job.result == "failure"
            && let Some(reason) = &job.reason
        {
            let _ = writeln!(out, "{} {}: {reason}", style.paint("1;31", "failed:"), job.name);
        }
    }
    if list_unsupported {
        for job in summary.jobs.iter().filter(|j| j.result == "unsupported") {
            let _ = writeln!(
                out,
                "{} {}: {}",
                style.paint("35", "not run:"),
                job.name,
                job.reason.as_deref().unwrap_or("not runnable here")
            );
        }
    }
    if !summary.next.is_empty() {
        let _ = writeln!(out);
        for hint in &summary.next {
            let _ = writeln!(out, "  {hint}");
        }
    }
}

/// Prints a finished run the way `greenci status` shows it.
pub fn print_status(summary: &Summary) {
    let style = HumanReporter::new(Verbosity::Quiet);
    let mut out = std::io::stdout().lock();
    let _ = writeln!(
        out,
        "{} {} ({})  on {}  run {}  {}",
        style.paint("1", "greenci"),
        summary.workflow,
        summary.file,
        summary.trigger,
        summary.run_id,
        summary.status
    );
    for job in &summary.jobs {
        let mark = match job.result.as_str() {
            "success" => style.job_mark(JobResult::Success),
            "failure" => style.job_mark(JobResult::Failure),
            "cancelled" => style.job_mark(JobResult::Cancelled),
            "skipped" => style.job_mark(JobResult::Skipped),
            "unsupported" => style.job_mark(JobResult::Unsupported),
            _ => "....".to_string(),
        };
        let _ = writeln!(
            out,
            "  {mark}  {}  {}",
            job.name,
            style.paint("2", &format!("[{}] {}", job.job, util::duration(job.duration_ms)))
        );
    }
    let _ = writeln!(out);
    print_summary(&mut out, summary, &style, true, true);
}

/// The exit code a run ends the process with.
pub fn exit_code(status: RunStatus) -> i32 {
    match status {
        RunStatus::Success => 0,
        RunStatus::Failure | RunStatus::Cancelled | RunStatus::Running => 1,
        RunStatus::Nothing => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn excerpt_keeps_the_tail_and_earlier_errors() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("step.log");
        let mut text = String::new();
        for i in 0..100 {
            if i == 10 {
                text.push_str("error[E0308]: mismatched types\n");
            }
            text.push_str(&format!("line {i}\n"));
        }
        fs::write(&log, text).unwrap();
        let lines = excerpt(&log, 5);
        assert_eq!(lines[0], "error[E0308]: mismatched types");
        assert!(lines[1].starts_with("... ("));
        assert_eq!(&lines[2..], ["line 95", "line 96", "line 97", "line 98", "line 99"]);
        assert!(excerpt(&dir.path().join("missing.log"), 5).is_empty());
    }

    #[test]
    fn short_logs_are_returned_whole() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("step.log");
        fs::write(&log, "a\nb\n").unwrap();
        assert_eq!(excerpt(&log, 30), ["a", "b"]);
    }

    #[test]
    fn exit_codes() {
        assert_eq!(exit_code(RunStatus::Success), 0);
        assert_eq!(exit_code(RunStatus::Failure), 1);
        assert_eq!(exit_code(RunStatus::Nothing), 3);
    }
}
