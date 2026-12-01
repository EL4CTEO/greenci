use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand};
use serde_json::Value;

use greenci::backend::{Exec, docker_available, docker_program};
use greenci::ops::{self, LogQuery};
use greenci::proc::Cancel;
use greenci::report::{self, HumanReporter, JsonReporter, Reporter, Verbosity, summarize};
use greenci::runner::{BackendMode, RepoInfo, RunOptions};
use greenci::store::{RunStatus, Store};
use greenci::util::{self, Os};
use greenci::{mcp, workflow};

#[derive(Parser)]
#[command(
    name = "greenci",
    version,
    about = "Run your GitHub Actions workflows on your own machine, then re-run from the step that broke."
)]
struct Cli {
    /// Work in this folder instead of the current one
    #[arg(short = 'C', long, global = true, value_name = "DIR")]
    dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run workflows: the one named, or everything a push would start
    Run(Box<RunArgs>),
    /// Continue the last run after a fix, from the step that failed
    Rerun(RerunArgs),
    /// Show the workflows, their jobs, and which can run here
    List {
        #[arg(long)]
        json: bool,
    },
    /// Check workflow files for errors without running anything
    Check {
        /// Workflow file, file name or name (default: all)
        workflow: Option<String>,
    },
    /// Show the result of a run (default: the latest)
    Status {
        run: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Print step logs (default: the steps that failed)
    Logs(LogArgs),
    /// Run a command in the environment of a step (default: the one that failed)
    Exec(ExecArgs),
    /// Open a shell in the environment of a step (default: the one that failed)
    Shell(StepArgs),
    /// List the runs kept for this repository
    Runs,
    /// Delete runs and their workspaces
    Clean {
        /// Also delete downloaded actions, tools and caches, for every repository
        #[arg(long)]
        all: bool,
    },
    /// Stop a push when CI fails locally (a git pre-push hook)
    Hook {
        #[command(subcommand)]
        action: HookAction,
    },
    /// Check that this machine has what jobs need
    Doctor,
    /// Serve the MCP tools on stdio, for coding agents
    Mcp,
}

#[derive(Subcommand)]
enum HookAction {
    /// Install the pre-push hook in this repository
    Install {
        /// Replace a pre-push hook that greenci did not write
        #[arg(long)]
        force: bool,
    },
    /// Remove the pre-push hook
    Uninstall,
}

#[derive(Args)]
struct OutputArgs {
    /// Print one JSON object per line instead of text
    #[arg(long)]
    json: bool,
    /// With --json, include every line of step output
    #[arg(long, requires = "json")]
    logs: bool,
    /// Only print step results; show a step's output if it fails
    #[arg(short, long, conflicts_with = "json")]
    quiet: bool,
}

#[derive(Args)]
struct SecretArgs {
    /// A secret: NAME=value, or NAME to read it from the environment
    #[arg(short, long = "secret", value_name = "NAME[=VALUE]")]
    secrets: Vec<String>,
    /// A file of NAME=value secrets (.secrets is read automatically)
    #[arg(long = "secret-file", value_name = "FILE")]
    secret_files: Vec<PathBuf>,
}

#[derive(Args)]
struct RunArgs {
    /// Workflow file, file name or name
    workflow: Option<String>,
    /// Run only this job and the jobs it needs (repeatable)
    #[arg(short, long = "job", value_name = "JOB")]
    jobs: Vec<String>,
    /// Event to simulate (default: push, or what the workflow declares)
    #[arg(short, long)]
    event: Option<String>,
    /// A JSON file to use as the event payload
    #[arg(long, value_name = "FILE")]
    event_file: Option<PathBuf>,
    /// A workflow_dispatch input
    #[arg(short, long = "input", value_name = "NAME=VALUE")]
    inputs: Vec<String>,
    #[command(flatten)]
    secrets: SecretArgs,
    /// A configuration variable (vars.NAME)
    #[arg(long = "var", value_name = "NAME=VALUE")]
    vars: Vec<String>,
    /// A file of NAME=value variables (.vars is read automatically)
    #[arg(long = "var-file", value_name = "FILE")]
    var_files: Vec<PathBuf>,
    /// An environment variable for every step
    #[arg(long = "env", value_name = "NAME=VALUE")]
    env: Vec<String>,
    /// Value of github.ref, e.g. refs/tags/v1.0.0 to rehearse a release
    #[arg(long = "ref", value_name = "REF")]
    git_ref: Option<String>,
    /// Value of github.actor
    #[arg(long)]
    actor: Option<String>,
    /// Run every job on this machine, whatever runs-on says
    #[arg(long, conflicts_with = "docker")]
    host: bool,
    /// Run Linux jobs in containers even on a Linux machine
    #[arg(long)]
    docker: bool,
    /// On Windows, run Linux jobs in WSL even when Docker is there
    #[arg(long, conflicts_with_all = ["host", "docker"])]
    wsl: bool,
    /// Container image for a runs-on label (repeatable)
    #[arg(short = 'P', long = "platform", value_name = "LABEL=IMAGE")]
    platforms: Vec<String>,
    /// Jobs to run at the same time
    #[arg(long, value_name = "N")]
    parallel: Option<usize>,
    /// Never download actions; use the copies already here
    #[arg(long)]
    offline: bool,
    /// Test the last commit only, without uncommitted changes
    #[arg(long)]
    committed: bool,
    /// Show debug lines and set runner.debug
    #[arg(long)]
    debug: bool,
    #[command(flatten)]
    output: OutputArgs,
}

#[derive(Args)]
struct RerunArgs {
    /// Run id (default: the latest run)
    run: Option<String>,
    /// Re-run this job even if it passed
    #[arg(short, long)]
    job: Option<String>,
    /// Restart from this step (id, name or number) instead of the failed one
    #[arg(long, value_name = "STEP")]
    from: Option<String>,
    #[command(flatten)]
    secrets: SecretArgs,
    #[command(flatten)]
    output: OutputArgs,
}

#[derive(Args)]
struct LogArgs {
    /// Run id (default: the latest run)
    run: Option<String>,
    #[arg(short, long)]
    job: Option<String>,
    /// Step id, name or number
    #[arg(long)]
    step: Option<String>,
    /// Only the last N lines of each step
    #[arg(long, value_name = "N")]
    tail: Option<usize>,
    /// Only lines containing this text
    #[arg(long, value_name = "TEXT")]
    grep: Option<String>,
}

#[derive(Args)]
struct StepArgs {
    /// Run id (default: the latest run)
    #[arg(long)]
    run: Option<String>,
    #[arg(short, long)]
    job: Option<String>,
    /// Step id, name or number
    #[arg(long)]
    step: Option<String>,
    #[command(flatten)]
    secrets: SecretArgs,
}

#[derive(Args)]
struct ExecArgs {
    #[command(flatten)]
    step: StepArgs,
    /// The command and its arguments, after --
    #[arg(last = true, required = true)]
    command: Vec<String>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(cli) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("greenci: {error:#}");
            ExitCode::from(2)
        }
    }
}

fn reporter(output: &OutputArgs) -> Arc<dyn Reporter> {
    if output.json {
        Arc::new(JsonReporter { logs: output.logs })
    } else {
        Arc::new(HumanReporter::new(if output.quiet { Verbosity::Quiet } else { Verbosity::Normal }))
    }
}

/// The first Ctrl-C stops the run cleanly; the second one stops greenci.
fn cancel_on_ctrl_c() -> Cancel {
    let cancel = Cancel::new();
    let handle = cancel.clone();
    let presses = AtomicUsize::new(0);
    let _ = ctrlc::set_handler(move || {
        if presses.fetch_add(1, Ordering::SeqCst) == 0 {
            eprintln!("\ngreenci: stopping (Ctrl-C again to quit now)");
            handle.cancel();
        } else {
            std::process::exit(130);
        }
    });
    cancel
}

fn worst(codes: impl IntoIterator<Item = i32>) -> u8 {
    let codes: Vec<i32> = codes.into_iter().collect();
    // A failure anywhere wins; "nothing ran" only counts when nothing did.
    if codes.contains(&1) {
        1
    } else if !codes.is_empty() && codes.iter().all(|c| *c == 3) {
        3
    } else {
        0
    }
}

fn dispatch(cli: Cli) -> Result<u8> {
    let dir = cli.dir.unwrap_or_else(|| PathBuf::from("."));
    if !dir.is_dir() {
        bail!("{} is not a folder", dir.display());
    }
    if matches!(cli.command, Command::Mcp) {
        std::env::set_current_dir(&dir)?;
        mcp::serve()?;
        return Ok(0);
    }
    let repo = RepoInfo::discover(&dir);
    let store = Store::new(&repo.root);
    match cli.command {
        Command::Run(args) => run(repo, *args),
        Command::Rerun(args) => {
            let secrets = ops::load_secrets(&repo.root, &args.secrets.secrets, &args.secrets.secret_files)?;
            let record = ops::rerun(
                repo,
                args.run.as_deref(),
                args.job,
                args.from,
                secrets,
                reporter(&args.output),
                cancel_on_ctrl_c(),
            )?;
            Ok(report::exit_code(record.status) as u8)
        }
        Command::List { json } => {
            let listing = ops::listing(&repo);
            if json {
                println!("{}", serde_json::to_string_pretty(&listing)?);
            } else {
                print_listing(&listing);
            }
            Ok(0)
        }
        Command::Check { workflow } => check(&repo, workflow.as_deref()),
        Command::Status { run, json } => {
            let record = store.resolve(run.as_deref())?;
            let summary = summarize(&record, &store);
            if json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                report::print_status(&summary);
            }
            Ok(if record.status == RunStatus::Running { 0 } else { report::exit_code(record.status) as u8 })
        }
        Command::Logs(args) => {
            let record = store.resolve(args.run.as_deref())?;
            let query = LogQuery {
                job: args.job.as_deref(),
                step: args.step.as_deref(),
                tail: args.tail,
                grep: args.grep.as_deref(),
            };
            print!("{}", ops::logs(&store, &record, &query)?);
            Ok(0)
        }
        Command::Exec(args) => {
            let secrets =
                ops::load_secrets(&repo.root, &args.step.secrets.secrets, &args.step.secrets.secret_files)?;
            let (environment, _) = ops::step_environment(
                repo,
                args.step.run.as_deref(),
                args.step.job.as_deref(),
                args.step.step.as_deref(),
                secrets,
            )?;
            // A program on the step's PATH runs directly; anything else
            // (a pipeline, a shell builtin) goes through the step's shell.
            let argv = match environment.backend.find_program(&args.command[0], &environment.env) {
                Some(program) => std::iter::once(program).chain(args.command[1..].iter().cloned()).collect(),
                None => ops::shell_command(&environment, &args.command.join(" "))?,
            };
            interactive(&environment, argv)
        }
        Command::Shell(args) => {
            let secrets = ops::load_secrets(&repo.root, &args.secrets.secrets, &args.secrets.secret_files)?;
            let (environment, record) = ops::step_environment(
                repo,
                args.run.as_deref(),
                args.job.as_deref(),
                args.step.as_deref(),
                secrets,
            )?;
            let find = |name: &str| environment.backend.find_program(name, &environment.env);
            let shell = if environment.backend.os() == Os::Windows {
                find("pwsh").or_else(|| find("powershell")).or_else(|| find("cmd"))
            } else {
                find("bash").or_else(|| find("sh"))
            };
            let Some(shell) = shell else { bail!("no shell found in the step's environment") };
            eprintln!(
                "greenci: run {}, step '{}', in {}. Type 'exit' to leave.",
                record.id,
                environment.step_name,
                environment.cwd.display()
            );
            interactive(&environment, vec![shell])
        }
        Command::Runs => {
            let ids = store.list();
            if ids.is_empty() {
                println!("no runs yet for this repository");
            }
            for id in ids.iter().rev() {
                if let Ok(record) = store.load(id) {
                    println!(
                        "{id}  {:9}  {}  {}  ({} on {})",
                        record.status.as_str(),
                        util::iso8601(record.started_at / 1000),
                        record.workflow_name,
                        record.workflow,
                        record.event
                    );
                }
            }
            Ok(0)
        }
        Command::Clean { all } => {
            let removed = store.prune(0);
            println!("removed {} run(s) of this repository", removed.len());
            if all {
                util::remove_tree(&store.home)?;
                println!("removed {}", store.home.display());
            }
            Ok(0)
        }
        Command::Hook { action: HookAction::Install { force } } => {
            let path = ops::hook_install(&repo, force)?;
            println!("installed {}", path.display());
            println!("every 'git push' now runs 'greenci run --committed' first; skip once with --no-verify");
            Ok(0)
        }
        Command::Hook { action: HookAction::Uninstall } => {
            let removed = ops::hook_uninstall(&repo)?;
            println!("{}", if removed { "removed the pre-push hook" } else { "there was no pre-push hook" });
            Ok(0)
        }
        Command::Doctor => doctor(&repo, &store),
        Command::Mcp => unreachable!("handled above"),
    }
}

fn run(repo: RepoInfo, args: RunArgs) -> Result<u8> {
    let selected = ops::select_workflows(
        &repo,
        args.workflow.as_deref(),
        args.event.as_deref(),
        args.git_ref.as_deref(),
    )?;
    let secrets = ops::load_secrets(&repo.root, &args.secrets.secrets, &args.secrets.secret_files)?;
    let vars = ops::load_vars(&repo.root, &args.vars, &args.var_files)?;
    let given_inputs = ops::parse_pairs(&args.inputs, "input")?;
    let env = ops::parse_pairs(&args.env, "environment variable")?;
    let platforms = ops::parse_pairs(&args.platforms, "platform")?;
    let event_payload: Option<Value> = match &args.event_file {
        Some(file) => Some(serde_json::from_str(&std::fs::read_to_string(file)?)?),
        None => None,
    };
    if selected.len() > 1 && !args.jobs.is_empty() {
        bail!(
            "--job needs one workflow; name it: {}",
            selected.iter().map(|(w, _)| w.file_name()).collect::<Vec<_>>().join(", ")
        );
    }

    let reporter = reporter(&args.output);
    let cancel = cancel_on_ctrl_c();
    let mut codes = Vec::new();
    for (workflow, event) in selected {
        let options = RunOptions {
            inputs: ops::dispatch_inputs(&workflow, &given_inputs)?,
            event,
            jobs: args.jobs.clone(),
            backend: if args.host {
                BackendMode::Host
            } else if args.docker {
                BackendMode::Docker
            } else if args.wsl {
                BackendMode::Wsl
            } else {
                BackendMode::Auto
            },
            platforms: platforms.clone(),
            secrets: secrets.clone(),
            vars: vars.clone(),
            env: env.clone(),
            event_payload: event_payload.clone(),
            git_ref: args.git_ref.clone(),
            actor: args.actor.clone(),
            parallel: args.parallel.unwrap_or(0),
            offline: args.offline,
            debug: args.debug,
            keep: 0,
            committed: args.committed,
        };
        let record = ops::start(repo.clone(), workflow, options, reporter.clone(), cancel.clone())?;
        codes.push(report::exit_code(record.status));
        if cancel.is_cancelled() {
            break;
        }
    }
    Ok(worst(codes))
}

fn check(repo: &RepoInfo, selector: Option<&str>) -> Result<u8> {
    let (workflows, broken) = ops::load_workflows(repo);
    let mut problems: Vec<String> = broken.iter().map(ToString::to_string).collect();
    let mut checked = broken.len();
    for workflow in &workflows {
        let name = workflow.file_name();
        if selector.is_some_and(|s| s != name && Some(s) != workflow.name.as_deref()) {
            continue;
        }
        checked += 1;
        problems.extend(workflow::check(workflow).iter().map(ToString::to_string));
    }
    if checked == 0 {
        bail!("no workflow to check");
    }
    for problem in &problems {
        println!("{problem}");
    }
    if problems.is_empty() {
        println!("{checked} workflow(s) checked, no problems");
        Ok(0)
    } else {
        Ok(2)
    }
}

fn print_listing(listing: &Value) {
    let empty = Vec::new();
    for workflow in listing["workflows"].as_array().unwrap_or(&empty) {
        let events: Vec<&str> =
            workflow["events"].as_array().unwrap_or(&empty).iter().filter_map(Value::as_str).collect();
        println!(
            "{} ({})  on {}",
            workflow["name"].as_str().unwrap_or(""),
            workflow["file"].as_str().unwrap_or(""),
            events.join(", ")
        );
        for job in workflow["jobs"].as_array().unwrap_or(&empty) {
            let needs: Vec<&str> =
                job["needs"].as_array().unwrap_or(&empty).iter().filter_map(Value::as_str).collect();
            let needs =
                if needs.is_empty() { String::new() } else { format!("  needs {}", needs.join(", ")) };
            let matrix = if job["matrix"] == true { "  matrix" } else { "" };
            println!(
                "  {:<24} {} steps{matrix}{needs}  -> {}",
                job["id"].as_str().unwrap_or(""),
                job["steps"],
                job["runs_here"].as_str().unwrap_or("")
            );
        }
    }
    for broken in listing["broken"].as_array().unwrap_or(&empty) {
        println!("broken: {}", broken.as_str().unwrap_or(""));
    }
    if listing["workflows"].as_array().is_none_or(Vec::is_empty)
        && listing["broken"].as_array().is_none_or(Vec::is_empty)
    {
        println!("no workflows in .github/workflows");
    }
}

fn interactive(environment: &greenci::runner::StepEnvironment, argv: Vec<String>) -> Result<u8> {
    let attached = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let mut command = environment.backend.command(&Exec {
        argv,
        raw_tail: None,
        env: environment.env.clone(),
        cwd: environment.cwd.clone(),
        interactive: attached,
    });
    let status = command.status()?;
    environment.backend.finish(true);
    Ok(status.code().unwrap_or(1).clamp(0, 255) as u8)
}

fn doctor(repo: &RepoInfo, store: &Store) -> Result<u8> {
    let mut out = std::io::stdout().lock();
    let mut line = |ok: bool, what: &str, detail: String| {
        let _ = writeln!(out, "{}  {what:<10} {detail}", if ok { "ok  " } else { "miss" });
    };
    let version = |program: &str, arg: &str| {
        greenci::proc::capture(std::process::Command::new(program).arg(arg))
            .map(|v| v.lines().next().unwrap_or("").to_string())
    };
    let host = Os::host();
    line(true, "machine", format!("{} {}", host.runner_name(), util::host_arch()));
    line(
        repo.is_git,
        "repository",
        if repo.is_git {
            format!("{} at {}", repo.repository, repo.root.display())
        } else {
            format!("{} is not a git repository; files are copied as they are", repo.root.display())
        },
    );
    let git = version("git", "--version");
    line(
        git.is_some(),
        "git",
        git.unwrap_or_else(|| "not found: needed for checkout and to download actions".into()),
    );
    let docker = docker_available();
    line(
        docker,
        "docker",
        match (docker_program(), docker) {
            (Some(program), true) => format!("{program} is running: Linux jobs run in containers"),
            (Some(program), false) => format!("{program} is installed but not running"),
            _ if host == Os::Linux => "not found: only needed for container jobs and services".into(),
            _ if !greenci::backend::wsl::distros().is_empty() => {
                "not found: Linux jobs run in WSL instead".into()
            }
            _ => "not found: Linux jobs cannot run here (or try them with --host)".into(),
        },
    );
    if host == Os::Windows {
        let distros = greenci::backend::wsl::distros();
        line(
            !distros.is_empty(),
            "wsl",
            if distros.is_empty() {
                "no distribution: without Docker, Linux jobs need one (wsl --install)".to_string()
            } else {
                format!("{}: Linux jobs can run there when Docker is not running", distros.join(", "))
            },
        );
    }
    let node = version("node", "--version");
    line(
        node.is_some(),
        "node",
        node.unwrap_or_else(|| "not found: JavaScript actions cannot run on the host".into()),
    );
    let shells: &[&str] = if host == Os::Windows { &["pwsh", "bash"] } else { &["bash", "sh"] };
    for shell in shells {
        let found = util::which(shell);
        line(
            found.is_some(),
            shell,
            found.map_or_else(|| "not found".to_string(), |p| p.display().to_string()),
        );
    }
    line(
        true,
        "data",
        format!("{} ({} run(s) kept for this repository)", store.home.display(), store.list().len()),
    );
    Ok(0)
}
