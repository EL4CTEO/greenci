//! The operations behind the commands. The CLI and the MCP server both
//! call these, so a person and an agent get exactly the same behaviour.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use indexmap::IndexMap;
use serde_json::{Map, Value, json};

use crate::backend::Exec;
use crate::filter;
use crate::proc::{self, Cancel, Exit};
use crate::report::Reporter;
use crate::runner::{self, Plan, RepoInfo, Resume, RunOptions, StepEnvironment};
use crate::store::{Conclusion, JobResult, RunRecord, Store};
use crate::util::Os;
use crate::workflow::{self, Diagnostic, Workflow};

/// `NAME=value` pairs from the command line.
pub fn parse_pairs(specs: &[String], what: &str) -> Result<IndexMap<String, String>> {
    specs
        .iter()
        .map(|spec| {
            spec.split_once('=')
                .filter(|(name, _)| !name.is_empty())
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .ok_or_else(|| anyhow!("{what} '{spec}' must be NAME=value"))
        })
        .collect()
}

/// A `.env`-style file: `NAME=value` lines, `#` comments, optional quotes.
pub fn read_dotenv(path: &Path) -> Result<IndexMap<String, String>> {
    let text = fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut out = IndexMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((name, value)) = line.split_once('=') else {
            bail!("{}: '{line}' is not NAME=value", path.display());
        };
        let value = value.trim();
        let unquoted = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(value);
        out.insert(name.trim().to_string(), unquoted.to_string());
    }
    Ok(out)
}

/// Secrets come from `.secrets` in the repository, from files and from
/// the command line. `NAME` alone takes the value from the environment,
/// which keeps it out of the shell history.
pub fn load_secrets(root: &Path, specs: &[String], files: &[PathBuf]) -> Result<IndexMap<String, String>> {
    let mut secrets = IndexMap::new();
    let default = root.join(".secrets");
    if default.is_file() {
        secrets.extend(read_dotenv(&default)?);
    }
    for file in files {
        secrets.extend(read_dotenv(file)?);
    }
    for spec in specs {
        match spec.split_once('=') {
            Some((name, value)) if !name.is_empty() => {
                secrets.insert(name.to_string(), value.to_string());
            }
            None if !spec.is_empty() => {
                let value = std::env::var(spec)
                    .map_err(|_| anyhow!("secret '{spec}': no environment variable with that name"))?;
                secrets.insert(spec.clone(), value);
            }
            _ => bail!("secret '{spec}' must be NAME or NAME=value"),
        }
    }
    Ok(secrets)
}

pub fn load_vars(root: &Path, specs: &[String], files: &[PathBuf]) -> Result<IndexMap<String, String>> {
    let mut vars = IndexMap::new();
    let default = root.join(".vars");
    if default.is_file() {
        vars.extend(read_dotenv(&default)?);
    }
    for file in files {
        vars.extend(read_dotenv(file)?);
    }
    vars.extend(parse_pairs(specs, "variable")?);
    Ok(vars)
}

/// The workflows of a repository. Files that do not parse are returned
/// separately so one broken file does not hide the others.
pub fn load_workflows(repo: &RepoInfo) -> (Vec<Workflow>, Vec<Diagnostic>) {
    let mut workflows = Vec::new();
    let mut broken = Vec::new();
    for file in workflow::discover(&repo.root) {
        match workflow::load(&file) {
            Ok(workflow) => workflows.push(workflow),
            Err(diagnostic) => broken.push(diagnostic),
        }
    }
    (workflows, broken)
}

fn matches(workflow: &Workflow, repo: &RepoInfo, selector: &str) -> bool {
    let file = workflow.file_name();
    let stem = workflow.path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let relative =
        workflow.path.strip_prefix(&repo.root).unwrap_or(&workflow.path).to_string_lossy().replace('\\', "/");
    let wanted = selector.replace('\\', "/");
    file == wanted
        || stem == wanted
        || relative == wanted.trim_start_matches("./")
        || workflow.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(selector))
}

/// The events that make sense to simulate by default, in order. A release
/// or scheduled workflow never starts unless it is asked for by name.
const DEFAULT_EVENTS: &[&str] = &["push", "pull_request"];

/// The files a push or pull request of the current state would carry:
/// what differs from the upstream branch (or the default branch), plus
/// what is not committed yet. `None` when that cannot be worked out.
pub fn changed_files(repo: &RepoInfo) -> Option<Vec<String>> {
    if !repo.is_git {
        return None;
    }
    let git = |args: &[&str]| {
        proc::capture(std::process::Command::new("git").arg("-C").arg(&repo.root).args(args))
            .filter(|s| !s.is_empty())
    };
    let default = format!("origin/{}", repo.default_branch);
    let base =
        git(&["merge-base", "HEAD", "@{upstream}"]).or_else(|| git(&["merge-base", "HEAD", &default]))?;
    let mut files: Vec<String> = Vec::new();
    for listing in [
        git(&["-c", "core.quotepath=false", "diff", "--name-only", &base]),
        git(&["-c", "core.quotepath=false", "ls-files", "--others", "--exclude-standard"]),
    ] {
        files.extend(listing.unwrap_or_default().lines().map(str::to_string));
    }
    (!files.is_empty()).then_some(files)
}

/// Would this event, on this ref, start the workflow on GitHub? Applies
/// the `branches`, `tags` and `paths` filters. `changed` is the list of
/// changed files; without it `paths` filters let everything through.
pub fn triggered(
    workflow: &Workflow,
    event: &str,
    repo: &RepoInfo,
    git_ref: Option<&str>,
    changed: Option<&[String]>,
) -> bool {
    let Some(config) = workflow.events.get(event) else { return false };
    let has = |key: &str| config.get(key).is_some_and(|v| !v.is_null());
    let branch_filter = |branch: &str| {
        if has("branches") {
            filter::list_matches(&config["branches"], branch)
        } else if has("branches-ignore") {
            !filter::list_matches(&config["branches-ignore"], branch)
        } else {
            true
        }
    };
    let path_filter = || match changed {
        None => true,
        Some(files) if has("paths") => files.iter().any(|f| filter::list_matches(&config["paths"], f)),
        Some(files) if has("paths-ignore") => {
            files.iter().any(|f| !filter::list_matches(&config["paths-ignore"], f))
        }
        Some(_) => true,
    };
    let current = repo.branch.clone().unwrap_or_else(|| repo.default_branch.clone());
    match event {
        "push" => match git_ref.and_then(|r| r.strip_prefix("refs/tags/")) {
            // Path filters are not evaluated for tag pushes.
            Some(tag) => {
                if has("tags") {
                    filter::list_matches(&config["tags"], tag)
                } else if has("tags-ignore") {
                    !filter::list_matches(&config["tags-ignore"], tag)
                } else {
                    // Only branch filters: a tag push does not match them.
                    !has("branches") && !has("branches-ignore")
                }
            }
            None => {
                let branch = git_ref.and_then(|r| r.strip_prefix("refs/heads/")).unwrap_or(&current);
                // Only tag filters: a branch push does not match them.
                let tags_only =
                    (has("tags") || has("tags-ignore")) && !has("branches") && !has("branches-ignore");
                !tags_only && branch_filter(branch) && path_filter()
            }
        },
        // Pull request filters look at the branch being merged into.
        "pull_request" | "pull_request_target" => branch_filter(&repo.default_branch) && path_filter(),
        _ => true,
    }
}

/// Picks what to run: the named workflow, or every workflow a push (or a
/// pull request) of the current branch would start. Each comes with the
/// event to simulate.
pub fn select_workflows(
    repo: &RepoInfo,
    selector: Option<&str>,
    event: Option<&str>,
    git_ref: Option<&str>,
) -> Result<Vec<(Workflow, String)>> {
    let (workflows, broken) = load_workflows(repo);
    let pick_event = |workflow: &Workflow| -> String {
        if let Some(event) = event {
            return event.to_string();
        }
        DEFAULT_EVENTS
            .iter()
            .find(|e| workflow.events.contains_key(**e))
            .map(|e| (*e).to_string())
            .or_else(|| workflow.events.keys().next().cloned())
            .unwrap_or_else(|| "push".to_string())
    };

    if let Some(selector) = selector {
        // A path outside .github/workflows is fine too.
        let direct = Path::new(selector);
        if direct.is_file() && !workflows.iter().any(|w| matches(w, repo, selector)) {
            let workflow = workflow::load(direct)?;
            let event = pick_event(&workflow);
            return Ok(vec![(workflow, event)]);
        }
        if let Some(diagnostic) =
            broken.iter().find(|d| d.file.file_name().is_some_and(|n| n.to_string_lossy() == selector))
        {
            bail!("{diagnostic}");
        }
        let found: Vec<Workflow> = workflows.into_iter().filter(|w| matches(w, repo, selector)).collect();
        if found.is_empty() {
            bail!("no workflow '{selector}' in {}", repo.root.join(".github").join("workflows").display());
        }
        return Ok(found
            .into_iter()
            .map(|w| {
                let e = pick_event(&w);
                (w, e)
            })
            .collect());
    }

    if workflows.is_empty() {
        if let Some(diagnostic) = broken.first() {
            bail!("{diagnostic}");
        }
        bail!("no workflows in {}", repo.root.join(".github").join("workflows").display());
    }
    let changed = changed_files(repo);
    let wanted: Vec<&str> = match event {
        Some(event) => vec![event],
        None => DEFAULT_EVENTS.to_vec(),
    };
    let selected: Vec<(Workflow, String)> = workflows
        .iter()
        .filter_map(|w| {
            wanted
                .iter()
                .find(|e| triggered(w, e, repo, git_ref, changed.as_deref()))
                .map(|e| (w.clone(), (*e).to_string()))
        })
        .collect();
    if selected.is_empty() {
        let names: Vec<String> = workflows.iter().map(Workflow::file_name).collect();
        let place = git_ref.map_or_else(|| "this branch".to_string(), str::to_string);
        bail!("no workflow runs on a {} of {place}; name one: {}", wanted.join(" or "), names.join(", "));
    }
    Ok(selected)
}

/// The `inputs` of a `workflow_dispatch` run: what was given, plus the
/// defaults the workflow declares, in the types it declares.
pub fn dispatch_inputs(workflow: &Workflow, given: &IndexMap<String, String>) -> Result<Map<String, Value>> {
    let declared =
        workflow.events.get("workflow_dispatch").and_then(|e| e.get("inputs")).and_then(Value::as_object);
    runner::typed_inputs(declared, given).map_err(|e| anyhow!("{e}: pass it with --input NAME=value"))
}

/// Problems that would make GitHub reject the workflow, as one error.
pub fn ensure_valid(workflow: &Workflow) -> Result<()> {
    let problems = workflow::check(workflow);
    if problems.is_empty() {
        return Ok(());
    }
    bail!("{}", problems.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n"))
}

/// Starts a new run of one workflow and waits for it.
pub fn start(
    repo: RepoInfo,
    workflow: Workflow,
    options: RunOptions,
    reporter: Arc<dyn Reporter>,
    cancel: Cancel,
) -> Result<RunRecord> {
    ensure_valid(&workflow)?;
    let store = Store::new(&repo.root);
    runner::run(Plan { repo, workflow, options, store, resume: None }, reporter, cancel)
}

/// Continues an earlier run: jobs that passed are kept, the others pick up
/// at the step that failed, with the working tree as it is now.
pub fn rerun(
    repo: RepoInfo,
    run: Option<&str>,
    job: Option<String>,
    from: Option<String>,
    secrets: IndexMap<String, String>,
    reporter: Arc<dyn Reporter>,
    cancel: Cancel,
) -> Result<RunRecord> {
    let store = Store::new(&repo.root);
    let record = store.resolve(run)?;
    let workflow = workflow::load(&repo.root.join(&record.workflow))?;
    ensure_valid(&workflow)?;
    let mut options: RunOptions = serde_json::from_value(record.options.clone()).unwrap_or_default();
    options.event = record.event.clone();
    options.secrets = secrets;
    if let Some(selector) = &job
        && record.select_jobs(selector).is_empty()
    {
        bail!(
            "run {} has no job '{selector}' (jobs: {})",
            record.id,
            record.jobs.iter().map(|j| j.key.as_str()).collect::<Vec<_>>().join(", ")
        );
    }
    let unfinished = |j: &crate::store::JobRecord| {
        matches!(j.result, Some(JobResult::Failure | JobResult::Cancelled) | None)
    };
    if job.is_none() && !record.jobs.iter().any(unfinished) {
        bail!("run {} has no failed job; there is nothing to re-run (use --job to force one)", record.id);
    }
    let resume = Resume { record, job, from };
    runner::run(Plan { repo, workflow, options, store, resume: Some(resume) }, reporter, cancel)
}

/// What `greenci list` shows, as data.
pub fn listing(repo: &RepoInfo) -> Value {
    let (workflows, broken) = load_workflows(repo);
    let options = RunOptions::default();
    let workflows: Vec<Value> = workflows
        .iter()
        .map(|w| {
            let jobs: Vec<Value> = w
                .job_order()
                .into_iter()
                .map(|id| {
                    let job = &w.jobs[id];
                    let dynamic = job.runs_on.to_string().contains("${{");
                    let runs_here = if let Some(uses) = &job.uses {
                        format!("calls {uses}")
                    } else if dynamic {
                        "depends on the matrix".to_string()
                    } else {
                        match runner::place(&job.runs_on, &job.container, false, &options) {
                            runner::Placement::Unsupported(reason) => format!("no: {reason}"),
                            placement => placement.describe(),
                        }
                    };
                    json!({
                        "id": id,
                        "name": job.name,
                        "needs": job.needs,
                        "runs_on": job.runs_on,
                        "steps": job.steps.len(),
                        "matrix": job.strategy.as_ref().is_some_and(|s| !s.matrix.is_null()),
                        "runs_here": runs_here,
                    })
                })
                .collect();
            json!({
                "name": w.display_name(),
                "file": w.path.strip_prefix(&repo.root).unwrap_or(&w.path).to_string_lossy().replace('\\', "/"),
                "events": w.events.keys().collect::<Vec<_>>(),
                "jobs": jobs,
            })
        })
        .collect();
    json!({
        "repository": repo.repository,
        "workflows": workflows,
        "broken": broken.iter().map(ToString::to_string).collect::<Vec<_>>(),
    })
}

pub struct LogQuery<'a> {
    pub job: Option<&'a str>,
    /// Step id, name or 1-based number. `None`: the steps that failed, or
    /// every step when a job is named.
    pub step: Option<&'a str>,
    pub tail: Option<usize>,
    pub grep: Option<&'a str>,
}

/// The log of the steps a query selects, with a header per step.
pub fn logs(store: &Store, record: &RunRecord, query: &LogQuery) -> Result<String> {
    let jobs: Vec<_> = match query.job {
        Some(selector) => {
            let jobs = record.select_jobs(selector);
            if jobs.is_empty() {
                bail!(
                    "run {} has no job '{selector}' (jobs: {})",
                    record.id,
                    record.jobs.iter().map(|j| j.key.as_str()).collect::<Vec<_>>().join(", ")
                );
            }
            jobs
        }
        None => record.jobs.iter().collect(),
    };
    let failed_only = query.job.is_none() && query.step.is_none();
    let mut out = String::new();
    let mut matched = false;
    for job in jobs {
        for step in &job.steps {
            let wanted = match query.step {
                Some(selector) => {
                    selector.parse::<usize>().is_ok_and(|n| n == step.index + 1)
                        || step.id.as_deref() == Some(selector)
                        || step.name == selector
                }
                None if failed_only => step.conclusion == Some(Conclusion::Failure),
                None => true,
            };
            if !wanted {
                continue;
            }
            matched = true;
            let path = store.job_dir(&record.id, job.number).join(&step.log);
            let text = fs::read_to_string(&path).unwrap_or_default();
            let mut lines: Vec<&str> = text.lines().collect();
            if let Some(pattern) = query.grep {
                let pattern = pattern.to_lowercase();
                lines.retain(|line| line.to_lowercase().contains(&pattern));
            }
            if let Some(tail) = query.tail {
                lines = lines.split_off(lines.len().saturating_sub(tail));
            }
            let result = step.conclusion.map_or("running", Conclusion::as_str);
            out.push_str(&format!("== {} > {}. {} [{result}]\n", job.name, step.index + 1, step.name));
            for line in lines {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    if !matched {
        if failed_only {
            return Ok(format!("run {}: no step failed\n", record.id));
        }
        bail!("no step matches");
    }
    Ok(out)
}

/// Rebuilds the environment of a step of the given run.
pub fn step_environment(
    repo: RepoInfo,
    run: Option<&str>,
    job: Option<&str>,
    step: Option<&str>,
    secrets: IndexMap<String, String>,
) -> Result<(StepEnvironment, RunRecord)> {
    let store = Store::new(&repo.root);
    let record = store.resolve(run)?;
    let workflow = workflow::load(&repo.root.join(&record.workflow))?;
    let mut options: RunOptions = serde_json::from_value(record.options.clone()).unwrap_or_default();
    options.secrets = secrets;
    let environment = runner::step_environment(repo, workflow, options, store, &record, job, step)?;
    Ok((environment, record))
}

/// A command line that runs `text` in the shell the step itself used, so
/// what worked in the workflow works here too.
pub fn shell_command(environment: &StepEnvironment, text: &str) -> Result<Vec<String>> {
    let find = |name: &str| environment.backend.find_program(name, &environment.env);
    let windows = environment.backend.os() == Os::Windows;
    let wanted = environment.shell.as_deref().and_then(|s| s.split_whitespace().next()).unwrap_or("");
    let posix = |shell: String| vec![shell, "-c".to_string(), text.to_string()];
    let powershell = |shell: String| {
        vec![
            shell,
            "-NoLogo".into(),
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            text.to_string(),
        ]
    };
    Ok(match wanted {
        "bash" | "sh" => posix(find(wanted).ok_or_else(|| anyhow!("'{wanted}' is not installed here"))?),
        "cmd" if windows => vec![
            find("cmd").ok_or_else(|| anyhow!("no cmd found"))?,
            "/D".into(),
            "/C".into(),
            text.to_string(),
        ],
        _ if windows => powershell(
            find("pwsh").or_else(|| find("powershell")).ok_or_else(|| anyhow!("no PowerShell found"))?,
        ),
        _ => posix(find("bash").or_else(|| find("sh")).ok_or_else(|| anyhow!("no shell found"))?),
    })
}

/// Runs a command inside a step's environment and returns its exit code
/// and output. The output is capped; the end is what matters.
pub fn exec_captured(
    environment: &StepEnvironment,
    argv: Vec<String>,
    max_lines: usize,
) -> Result<(Option<i32>, String)> {
    let command = environment.backend.command(&Exec {
        argv,
        raw_tail: None,
        env: environment.env.clone(),
        cwd: environment.cwd.clone(),
        interactive: false,
    });
    let mut lines: Vec<String> = Vec::new();
    let mut dropped = 0usize;
    let (exit, group) = proc::run(command, None, &Cancel::new(), &mut |line| {
        lines.push(line.to_string());
        if lines.len() > max_lines * 2 {
            dropped += lines.len() - max_lines;
            lines.drain(..lines.len() - max_lines);
        }
    })?;
    group.finish();
    if lines.len() > max_lines {
        dropped += lines.len() - max_lines;
        lines.drain(..lines.len() - max_lines);
    }
    let mut output = String::new();
    if dropped > 0 {
        output.push_str(&format!("... ({dropped} earlier lines not shown)\n"));
    }
    output.push_str(&lines.join("\n"));
    Ok((
        match exit {
            Exit::Code(code) => Some(code),
            _ => None,
        },
        output,
    ))
}

const HOOK_MARK: &str = "# greenci pre-push hook";

fn hook_path(repo: &RepoInfo) -> Result<PathBuf> {
    if !repo.is_git {
        bail!("{} is not a git repository", repo.root.display());
    }
    let hooks = proc::capture(std::process::Command::new("git").arg("-C").arg(&repo.root).args([
        "rev-parse",
        "--git-path",
        "hooks",
    ]))
    .ok_or_else(|| anyhow!("git could not tell where the hooks are"))?;
    let hooks = PathBuf::from(hooks);
    Ok(if hooks.is_absolute() { hooks } else { repo.root.join(hooks) }.join("pre-push"))
}

/// Installs a pre-push hook that stops a push when CI fails locally.
/// A hook that greenci did not write is only replaced with `force`.
pub fn hook_install(repo: &RepoInfo, force: bool) -> Result<PathBuf> {
    let path = hook_path(repo)?;
    if let Ok(existing) = fs::read_to_string(&path)
        && !existing.contains(HOOK_MARK)
        && !force
    {
        bail!("{} already exists and was not written by greenci; use --force to replace it", path.display());
    }
    let script = [
        "#!/bin/sh",
        &format!("{HOOK_MARK} (remove with: greenci hook uninstall)"),
        "# Runs what a push would start on GitHub, on the commit being pushed.",
        "# Skip it once with: git push --no-verify",
        "greenci run --committed --quiet",
        "status=$?",
        "if [ \"$status\" -eq 1 ]; then",
        "  echo \"greenci: CI fails locally, push stopped (git push --no-verify to push anyway)\" >&2",
        "  exit 1",
        "fi",
        "exit 0",
        "",
    ]
    .join("\n");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, script)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    }
    Ok(path)
}

/// Removes the hook, if greenci wrote it. Returns whether there was one.
pub fn hook_uninstall(repo: &RepoInfo) -> Result<bool> {
    let path = hook_path(repo)?;
    match fs::read_to_string(&path) {
        Ok(existing) if existing.contains(HOOK_MARK) => {
            fs::remove_file(&path)?;
            Ok(true)
        }
        Ok(_) => bail!("{} was not written by greenci; it was left alone", path.display()),
        Err(_) => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_and_dotenv() {
        let pairs = parse_pairs(&["A=1".into(), "B=x=y".into(), "C=".into()], "input").unwrap();
        assert_eq!(pairs["B"], "x=y");
        assert_eq!(pairs["C"], "");
        assert!(parse_pairs(&["nope".into()], "input").unwrap_err().to_string().contains("NAME=value"));

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".secrets");
        fs::write(&file, "# comment\nTOKEN=abc\nexport QUOTED=\"with space\"\nSINGLE='x'\n\nEMPTY=\n")
            .unwrap();
        let env = read_dotenv(&file).unwrap();
        assert_eq!(env["TOKEN"], "abc");
        assert_eq!(env["QUOTED"], "with space");
        assert_eq!(env["SINGLE"], "x");
        assert_eq!(env["EMPTY"], "");

        let secrets = load_secrets(dir.path(), &["EXTRA=1".into()], &[]).unwrap();
        assert_eq!(secrets["TOKEN"], "abc");
        assert_eq!(secrets["EXTRA"], "1");
        assert!(load_secrets(dir.path(), &["GREENCI_SURELY_UNSET_VAR".into()], &[]).is_err());
    }

    #[test]
    fn branch_and_tag_filters() {
        let parse = |on: &str| {
            workflow::parse_str(
                Path::new("w.yml"),
                &format!("on:\n{on}\njobs:\n  a:\n    runs-on: x\n    steps: [{{run: a}}]\n"),
            )
            .unwrap()
        };
        let mut repo = RepoInfo::discover(Path::new("."));
        repo.branch = Some("feature/login".to_string());
        repo.default_branch = "main".to_string();
        let on = |text: &str, event: &str, git_ref: Option<&str>| {
            triggered(&parse(text), event, &repo, git_ref, None)
        };

        assert!(on("  push:", "push", None));
        assert!(on("  push:", "push", Some("refs/tags/v1")));
        assert!(!on("  push:", "pull_request", None));
        // A release workflow must not start on a branch push.
        assert!(!on("  push:\n    tags: ['v*']", "push", None));
        assert!(on("  push:\n    tags: ['v*']", "push", Some("refs/tags/v1.2.3")));
        assert!(!on("  push:\n    tags: ['v*']", "push", Some("refs/tags/nightly")));
        assert!(!on("  push:\n    branches: [main]", "push", None));
        assert!(!on("  push:\n    branches: [main]", "push", Some("refs/tags/v1")));
        assert!(on("  push:\n    branches: [main, 'feature/**']", "push", None));
        assert!(!on("  push:\n    branches: ['feature/*', '!feature/login']", "push", None));
        assert!(!on("  push:\n    branches: ['*']", "push", None), "'*' does not cross '/'");
        assert!(on("  push:\n    branches-ignore: [main]", "push", None));
        assert!(on("  push:\n    branches: [release]", "push", Some("refs/heads/release")));
        assert!(on("  pull_request:\n    branches: [main]", "pull_request", None));
        assert!(!on("  pull_request:\n    branches: [develop]", "pull_request", None));
    }

    #[test]
    fn path_filters() {
        let parse = |on: &str| {
            workflow::parse_str(
                Path::new("w.yml"),
                &format!("on:\n{on}\njobs:\n  a:\n    runs-on: x\n    steps: [{{run: a}}]\n"),
            )
            .unwrap()
        };
        let repo = RepoInfo::discover(Path::new("."));
        let changed = |files: &[&str]| files.iter().map(|f| f.to_string()).collect::<Vec<_>>();
        let on =
            |text: &str, files: &[&str]| triggered(&parse(text), "push", &repo, None, Some(&changed(files)));

        let docs_only = "  push:\n    paths: ['docs/**', '!docs/internal/**']";
        assert!(on(docs_only, &["docs/guide.md", "src/main.rs"]));
        assert!(!on(docs_only, &["src/main.rs"]));
        assert!(!on(docs_only, &["docs/internal/notes.md"]));

        let not_docs = "  push:\n    paths-ignore: ['**.md', 'docs/**']";
        assert!(!on(not_docs, &["README.md", "docs/a.txt"]));
        assert!(on(not_docs, &["README.md", "src/main.rs"]));
        // Unknown changes: do not guess, run it.
        assert!(triggered(&parse(docs_only), "push", &repo, None, None));
        assert!(on("  push:", &["anything"]));
    }

    #[test]
    fn dispatch_input_types_and_defaults() {
        let workflow = workflow::parse_str(
            Path::new("w.yml"),
            "on:\n  workflow_dispatch:\n    inputs:\n      dry:\n        type: boolean\n        default: true\n      count:\n        type: number\n        default: 3\n      tag:\n        required: true\n      note:\n        type: string\njobs:\n  a:\n    runs-on: x\n    steps: [{run: a}]\n",
        )
        .unwrap();
        let given = IndexMap::from([
            ("tag".to_string(), "v1".to_string()),
            ("dry".to_string(), "false".to_string()),
            ("extra".to_string(), "e".to_string()),
        ]);
        let inputs = dispatch_inputs(&workflow, &given).unwrap();
        assert_eq!(
            Value::Object(inputs),
            json!({"dry": false, "count": 3, "tag": "v1", "note": "", "extra": "e"})
        );
        assert!(
            dispatch_inputs(&workflow, &IndexMap::new())
                .unwrap_err()
                .to_string()
                .contains("'tag' is required")
        );
    }
}
