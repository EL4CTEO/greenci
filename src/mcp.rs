//! MCP server on stdio (JSON-RPC 2.0, one message per line).
//!
//! It speaks both generations of the protocol: 2026-07-28 clients discover
//! the server and send the version with every request, older clients use
//! the `initialize` handshake. The tools are the same operations the
//! command line runs, returning the same summary.

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use indexmap::IndexMap;
use serde_json::{Value, json};

use crate::ops::{self, LogQuery};
use crate::proc::Cancel;
use crate::report::{Event, Reporter, Summary, summarize};
use crate::runner::{BackendMode, RepoInfo, RunOptions};
use crate::store::Store;

pub const LATEST: &str = "2026-07-28";
pub const SUPPORTED: &[&str] = &["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";

const INSTRUCTIONS: &str = "greenci runs this repository's GitHub Actions workflows on this machine, so CI can be \
checked before pushing. Loop: greenci_run -> read 'failures' (each has the failing step, its exit code and the log \
lines that explain it) -> fix the code -> greenci_rerun, which keeps the jobs that passed and restarts the failed job \
at the failed step with your new code, reusing build outputs. Use greenci_exec to try a command in the failed step's \
exact environment. A job reported as 'unsupported' did not run (it needs another OS or Docker): say so instead of \
calling the run green.";

fn tools() -> Value {
    let path = json!({"type": "string", "description": "A folder inside the repository (default: the server's working folder)"});
    let run_id = json!({"type": "string", "description": "A run id (default: the latest run)"});
    let wait = json!({"type": "integer", "default": 600, "description": "Seconds to wait for the run. If it takes longer the tool returns status 'running' and the run id; poll greenci_status."});
    let job = json!({"type": "string", "description": "A job id, a matrix leg key such as 'test.2', or a job name"});
    let tool = |name: &str, description: &str, properties: Value, required: Value| {
        json!({"name": name, "description": description,
               "inputSchema": {"type": "object", "properties": properties, "required": required, "additionalProperties": false}})
    };
    json!([
        tool(
            "greenci_list",
            "The workflows of the repository: their events, their jobs, and whether each job can run on this machine.",
            json!({"path": path}),
            json!([])
        ),
        tool(
            "greenci_run",
            "Run workflows locally and return a summary. Without 'workflow', runs everything a push (or a pull request) would start.",
            json!({
                "path": path,
                "workflow": {"type": "string", "description": "File name, path or name of one workflow"},
                "job": {"type": "string", "description": "Run only this job and the jobs it needs"},
                "event": {"type": "string", "description": "Event to simulate, e.g. push, pull_request, workflow_dispatch"},
                "inputs": {"type": "object", "description": "workflow_dispatch inputs", "additionalProperties": {"type": "string"}},
                "host": {"type": "boolean", "default": false, "description": "Run every job on this machine even when runs-on names another OS. Results may differ from GitHub."},
                "wait_seconds": wait,
            }),
            json!([])
        ),
        tool(
            "greenci_rerun",
            "Continue a run after a fix: jobs that passed are kept, failed jobs restart at the step that failed, with the working tree as it is now.",
            json!({
                "path": path,
                "run_id": run_id,
                "job": job,
                "from_step": {"type": "string", "description": "Restart from this step (id, name or 1-based number) instead of the one that failed"},
                "wait_seconds": wait,
            }),
            json!([])
        ),
        tool(
            "greenci_status",
            "The summary of a run: every job's result and, for failures, the step and the log lines that explain it.",
            json!({"path": path, "run_id": run_id}),
            json!([])
        ),
        tool(
            "greenci_logs",
            "Step logs of a run. Without 'job' and 'step': the steps that failed.",
            json!({
                "path": path,
                "run_id": run_id,
                "job": job,
                "step": {"type": "string", "description": "Step id, name or 1-based number"},
                "tail": {"type": "integer", "description": "Only the last N lines of each step"},
                "grep": {"type": "string", "description": "Only lines containing this text (any case)"},
            }),
            json!([])
        ),
        tool(
            "greenci_exec",
            "Run a shell command in the environment of a step of a finished job (default: the step that failed): same workspace, same variables, same PATH.",
            json!({
                "path": path,
                "run_id": run_id,
                "job": job,
                "step": {"type": "string", "description": "Step id, name or 1-based number"},
                "command": {"type": "string", "description": "The command line"},
            }),
            json!(["command"])
        ),
    ])
}

fn repo(args: &Value) -> RepoInfo {
    RepoInfo::discover(&args["path"].as_str().map_or_else(|| PathBuf::from("."), PathBuf::from))
}

/// Tells the client which step just finished, and remembers the run id so
/// a run that outlives the wait can still be named.
struct ProgressReporter {
    token: Option<Value>,
    count: Mutex<u64>,
    started: Mutex<Option<mpsc::Sender<String>>>,
}

impl Reporter for ProgressReporter {
    fn emit(&self, event: Event) {
        let message = match event {
            Event::RunStarted { run_id, .. } => {
                if let Some(tx) = self.started.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    let _ = tx.send(run_id);
                }
                return;
            }
            Event::StepFinished { job, name, conclusion, .. } => {
                format!("{job}: {name}: {}", conclusion.as_str())
            }
            Event::JobFinished { name, result, .. } => format!("{name}: {}", result.as_str()),
            Event::JobSkipped { name, result, reason, .. } => {
                format!("{name}: {} ({reason})", result.as_str())
            }
            _ => return,
        };
        let Some(token) = &self.token else { return };
        let mut count = self.count.lock().unwrap_or_else(|e| e.into_inner());
        *count += 1;
        let note = json!({"jsonrpc": "2.0", "method": "notifications/progress",
                          "params": {"progressToken": token, "progress": *count, "message": message}});
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{note}");
        let _ = out.flush();
    }
}

/// Runs `work` on its own thread and waits up to `wait` for it. A run that
/// is still going keeps going; the caller gets its id to ask about later.
fn wait_for(
    wait: Duration,
    token: Option<Value>,
    work: impl FnOnce(Arc<dyn Reporter>) -> Result<Vec<Summary>> + Send + 'static,
) -> Result<Value> {
    let (started_tx, started_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let reporter: Arc<dyn Reporter> =
        Arc::new(ProgressReporter { token, count: Mutex::new(0), started: Mutex::new(Some(started_tx)) });
    thread::spawn(move || {
        let _ = done_tx.send(work(reporter));
    });
    match done_rx.recv_timeout(wait) {
        Ok(result) => {
            let summaries = result?;
            Ok(match summaries.as_slice() {
                [one] => serde_json::to_value(one)?,
                many => json!({"runs": many}),
            })
        }
        Err(RecvTimeoutError::Timeout) => {
            let run_ids: Vec<String> = started_rx.try_iter().collect();
            Ok(json!({
                "status": "running",
                "run_id": run_ids.last(),
                "message": "still running; call greenci_status with this run_id",
            }))
        }
        Err(RecvTimeoutError::Disconnected) => Err(anyhow!("the run ended without a result")),
    }
}

fn wait_duration(args: &Value) -> Duration {
    Duration::from_secs(args["wait_seconds"].as_u64().unwrap_or(600).clamp(1, 6 * 3600))
}

fn call(name: &str, args: &Value, token: Option<Value>) -> Result<Value> {
    let text = |key: &str| args[key].as_str().map(str::to_string);
    Ok(match name {
        "greenci_list" => ops::listing(&repo(args)),
        "greenci_run" => {
            let repo = repo(args);
            let selected =
                ops::select_workflows(&repo, text("workflow").as_deref(), text("event").as_deref(), None)?;
            let given: IndexMap<String, String> = args["inputs"]
                .as_object()
                .map(|map| map.iter().map(|(k, v)| (k.clone(), crate::expr::to_display(v))).collect())
                .unwrap_or_default();
            let secrets = ops::load_secrets(&repo.root, &[], &[])?;
            let vars = ops::load_vars(&repo.root, &[], &[])?;
            let host = args["host"].as_bool().unwrap_or(false);
            let jobs: Vec<String> = text("job").into_iter().collect();
            let mut plans = Vec::new();
            for (workflow, event) in selected {
                ops::ensure_valid(&workflow)?;
                let options = RunOptions {
                    inputs: ops::dispatch_inputs(&workflow, &given)?,
                    event,
                    jobs: jobs.clone(),
                    backend: if host { BackendMode::Host } else { BackendMode::Auto },
                    secrets: secrets.clone(),
                    vars: vars.clone(),
                    ..RunOptions::default()
                };
                plans.push((workflow, options));
            }
            wait_for(wait_duration(args), token, move |reporter| {
                let store = Store::new(&repo.root);
                let mut summaries = Vec::new();
                for (workflow, options) in plans {
                    let record =
                        ops::start(repo.clone(), workflow, options, reporter.clone(), Cancel::new())?;
                    summaries.push(summarize(&record, &store));
                }
                Ok(summaries)
            })?
        }
        "greenci_rerun" => {
            let repo = repo(args);
            let secrets = ops::load_secrets(&repo.root, &[], &[])?;
            let (run, job, from) = (text("run_id"), text("job"), text("from_step"));
            wait_for(wait_duration(args), token, move |reporter| {
                let store = Store::new(&repo.root);
                let record = ops::rerun(repo, run.as_deref(), job, from, secrets, reporter, Cancel::new())?;
                Ok(vec![summarize(&record, &store)])
            })?
        }
        "greenci_status" => {
            let repo = repo(args);
            let store = Store::new(&repo.root);
            let record = store.resolve(text("run_id").as_deref())?;
            serde_json::to_value(summarize(&record, &store))?
        }
        "greenci_logs" => {
            let repo = repo(args);
            let store = Store::new(&repo.root);
            let record = store.resolve(text("run_id").as_deref())?;
            let (job, step, grep) = (text("job"), text("step"), text("grep"));
            let query = LogQuery {
                job: job.as_deref(),
                step: step.as_deref(),
                tail: args["tail"].as_u64().map(|n| n as usize),
                grep: grep.as_deref(),
            };
            json!({"run_id": record.id, "logs": ops::logs(&store, &record, &query)?})
        }
        "greenci_exec" => {
            let repo = repo(args);
            let command = text("command").context("'command' is required")?;
            let secrets = ops::load_secrets(&repo.root, &[], &[])?;
            let (environment, record) = ops::step_environment(
                repo,
                text("run_id").as_deref(),
                text("job").as_deref(),
                text("step").as_deref(),
                secrets,
            )?;
            let argv = ops::shell_command(&environment, &command)?;
            let (exit_code, output) = ops::exec_captured(&environment, argv, 200)?;
            json!({"run_id": record.id, "step": environment.step_name, "exit_code": exit_code, "output": output})
        }
        other => anyhow::bail!("unknown tool {other}"),
    })
}

fn server_info() -> Value {
    json!({"name": "greenci", "version": env!("CARGO_PKG_VERSION")})
}

fn error(id: Value, code: i64, message: &str, data: Option<Value>) -> Value {
    let mut body = json!({"code": code, "message": message});
    if let Some(data) = data {
        body["data"] = data;
    }
    json!({"jsonrpc": "2.0", "id": id, "error": body})
}

/// Answers one message. Notifications get no reply.
pub fn handle(message: &Value) -> Option<Value> {
    let id = message.get("id")?.clone();
    let params = &message["params"];
    if let Some(version) = params["_meta"][VERSION_KEY].as_str()
        && !SUPPORTED.contains(&version)
    {
        return Some(error(
            id,
            -32022,
            "Unsupported protocol version",
            Some(json!({"supported": SUPPORTED, "requested": version})),
        ));
    }
    let result = match message["method"].as_str().unwrap_or_default() {
        "server/discover" => json!({
            "resultType": "complete",
            "supportedVersions": SUPPORTED,
            "capabilities": {"tools": {}},
            "instructions": INSTRUCTIONS,
            "ttlMs": 3_600_000,
            "cacheScope": "public",
            "_meta": {"io.modelcontextprotocol/serverInfo": server_info()},
        }),
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or("2025-11-25");
            let version = if SUPPORTED.contains(&asked) { asked } else { "2025-11-25" };
            json!({"protocolVersion": version, "capabilities": {"tools": {}}, "serverInfo": server_info(), "instructions": INSTRUCTIONS})
        }
        "ping" => json!({}),
        "tools/list" => {
            json!({"resultType": "complete", "tools": tools(), "ttlMs": 300_000, "cacheScope": "public"})
        }
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default();
            let known = tools().as_array().is_some_and(|all| all.iter().any(|t| t["name"] == name));
            if !known {
                return Some(error(id, -32602, &format!("unknown tool {name}"), None));
            }
            let token =
                Some(params["_meta"]["progressToken"].clone()).filter(|t| t.is_string() || t.is_number());
            match call(name, &params["arguments"], token) {
                Ok(value) => {
                    let text = match value.get("logs").and_then(Value::as_str) {
                        Some(logs) => logs.to_string(),
                        None => serde_json::to_string_pretty(&value).unwrap_or_default(),
                    };
                    let failed = value["status"] == "failure";
                    let structured = if value.is_object() { value } else { json!({"result": value}) };
                    json!({"resultType": "complete", "content": [{"type": "text", "text": text}], "structuredContent": structured, "isError": false, "_meta": {"greenci/failed": failed}})
                }
                Err(error) => {
                    json!({"resultType": "complete", "content": [{"type": "text", "text": format!("{error:#}")}], "isError": true})
                }
            }
        }
        method => return Some(error(id, -32601, &format!("unknown method {method}"), None)),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

pub fn serve() -> Result<()> {
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(message) => handle(&message),
            Err(e) => Some(error(Value::Null, -32700, &e.to_string(), None)),
        };
        if let Some(reply) = reply {
            let mut out = std::io::stdout().lock();
            writeln!(out, "{reply}")?;
            out.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_protocol_generations() {
        let discover = handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {"_meta": {VERSION_KEY: LATEST}}})).unwrap();
        assert_eq!(discover["result"]["supportedVersions"][0], LATEST);
        let init = handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}})).unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(init["result"]["serverInfo"]["name"], "greenci");
        let unknown = handle(&json!({"jsonrpc": "2.0", "id": 3, "method": "initialize", "params": {"protocolVersion": "1999-01-01"}})).unwrap();
        assert_eq!(unknown["result"]["protocolVersion"], "2025-11-25");
    }

    #[test]
    fn tools_and_errors() {
        let list = handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 6);
        assert!(tools.iter().all(|t| t["inputSchema"]["type"] == "object"
            && t["description"].as_str().is_some_and(|d| !d.is_empty())));

        let old = handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {"_meta": {VERSION_KEY: "1900-01-01"}}})).unwrap();
        assert_eq!(old["error"]["code"], -32022);
        assert!(handle(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).is_none());
        let missing =
            handle(&json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "nope"}}))
                .unwrap();
        assert_eq!(missing["error"]["code"], -32602);
        let method = handle(&json!({"jsonrpc": "2.0", "id": 4, "method": "nope"})).unwrap();
        assert_eq!(method["error"]["code"], -32601);
        assert_eq!(
            handle(&json!({"jsonrpc": "2.0", "id": 5, "method": "ping"})).unwrap()["result"],
            json!({})
        );
    }

    #[test]
    fn a_failing_tool_is_a_result_not_a_protocol_error() {
        let dir = tempfile::tempdir().unwrap();
        let reply = handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "greenci_status", "arguments": {"path": dir.path()}}}))
        .unwrap();
        assert_eq!(reply["result"]["isError"], true);
        assert!(reply["result"]["content"][0]["text"].as_str().unwrap().contains("no runs yet"));
    }
}
