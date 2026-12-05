//! End-to-end tests: the real binary, on real (temporary) repositories.
//!
//! Every workflow here says `runs-on: ubuntu-latest` and is run with
//! `--host`, with `bash` as the shell, so the same test passes on Linux,
//! macOS and Windows.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Repo {
    dir: TempDir,
    home: TempDir,
    actions: Option<PathBuf>,
}

struct Output {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Output {
    fn events(&self) -> Vec<Value> {
        self.stdout.lines().filter_map(|line| serde_json::from_str(line).ok()).collect()
    }

    /// The summary a `--json` run ends with.
    fn summary(&self) -> Value {
        self.events()
            .into_iter()
            .rev()
            .find(|e| e["event"] == "run_finished")
            .map(|e| e["summary"].clone())
            .unwrap_or_else(|| panic!("no summary in output:\n{}\n{}", self.stdout, self.stderr))
    }

    fn step(&self, name: &str) -> Value {
        self.events()
            .into_iter()
            .find(|e| e["event"] == "step_finished" && e["name"] == name)
            .unwrap_or_else(|| panic!("no step '{name}' in:\n{}", self.stdout))
    }
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=test", "-c", "user.email=test@localhost", "-c", "init.defaultBranch=main"])
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("git is installed");
    assert!(status.success(), "git {args:?} failed in {}", dir.display());
}

fn write(dir: &Path, path: &str, body: &str) {
    let full = dir.join(path);
    fs::create_dir_all(full.parent().unwrap()).unwrap();
    fs::write(full, body).unwrap();
}

impl Repo {
    /// A committed repository with the given files.
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        for (path, body) in files {
            write(dir.path(), path, body);
        }
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-q", "-m", "first"]);
        Self { dir, home: tempfile::tempdir().unwrap(), actions: None }
    }

    fn with_workflow(workflow: &str) -> Self {
        Self::new(&[(".github/workflows/ci.yml", workflow)])
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_greenci"));
        command
            .arg("-C")
            .arg(self.path())
            .args(args)
            .env("GREENCI_HOME", self.home.path())
            .env("GREENCI_DOCKER", "off")
            .env("GREENCI_WSL", "off")
            .env("NO_COLOR", "1")
            .env_remove("GITHUB_TOKEN");
        if let Some(actions) = &self.actions {
            let url =
                format!("file:///{}", actions.to_string_lossy().replace('\\', "/").trim_start_matches('/'));
            command.env("GREENCI_ACTIONS_URL", url);
        }
        command
    }

    fn greenci(&self, args: &[&str]) -> Output {
        let output = self.command(args).stdin(Stdio::null()).output().expect("greenci starts");
        Output {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// `greenci run --host --json` plus extra arguments.
    fn run(&self, extra: &[&str]) -> Output {
        let mut args = vec!["run", "--host", "--json"];
        args.extend(extra);
        self.greenci(&args)
    }
}

const HEADER: &str = "on: push\ndefaults:\n  run:\n    shell: bash\n";

#[test]
fn a_whole_pipeline() {
    let workflow = format!(
        r#"{HEADER}env:
  GLOBAL: from-${{{{ github.event_name }}}}
jobs:
  prepare:
    runs-on: ubuntu-latest
    outputs:
      version: ${{{{ steps.read.outputs.version }}}}
    steps:
      - uses: actions/checkout@v6
      - id: read
        run: |
          echo "version=$(cat VERSION)" >> "$GITHUB_OUTPUT"
          echo "CARRIED=yes" >> "$GITHUB_ENV"
          echo "$GITHUB_WORKSPACE/tools" >> "$GITHUB_PATH"
      - name: Later steps see env, path and outputs
        run: |
          test "$CARRIED" = yes
          test "$GLOBAL" = from-push
          echo "$PATH" | grep -q tools
          test "$(bash tools/mytool)" = "tool ran"
          test "${{{{ steps.read.outputs.version }}}}" = 1.2.3
          test "${{{{ hashFiles('VERSION') }}}}" != ""
          test "$GITHUB_ACTIONS" = true
      - id: greet
        uses: ./.github/actions/greet
        with:
          who: ${{{{ steps.read.outputs.version }}}}
      - run: test "${{{{ steps.greet.outputs.message }}}}" = "hi 1.2.3"
      - uses: actions/upload-artifact@v4
        with:
          name: version
          path: VERSION
  test:
    needs: prepare
    runs-on: ubuntu-latest
    strategy:
      matrix:
        mode: [fast, slow]
        include:
          - mode: slow
            extra: more
    steps:
      - uses: actions/download-artifact@v4
        with:
          name: version
          path: got
      - run: |
          test "$(cat got/VERSION)" = "${{{{ needs.prepare.outputs.version }}}}"
          test "${{{{ matrix.mode }}}}" = fast || test "${{{{ matrix.extra }}}}" = more
  never:
    needs: test
    if: github.ref == 'refs/heads/does-not-exist'
    runs-on: ubuntu-latest
    steps:
      - run: exit 1
"#
    );
    let repo = Repo::new(&[
        (".github/workflows/ci.yml", &workflow),
        (
            ".github/actions/greet/action.yml",
            "name: Greet\ninputs:\n  who:\n    default: world\noutputs:\n  message:\n    value: ${{ steps.say.outputs.message }}\nruns:\n  using: composite\n  steps:\n    - id: say\n      shell: bash\n      run: echo \"message=hi ${{ inputs.who }}\" >> \"$GITHUB_OUTPUT\"\n",
        ),
        ("VERSION", "1.2.3\n"),
        ("tools/mytool", "echo tool ran\n"),
    ]);
    let output = repo.run(&[]);
    let summary = output.summary();
    assert_eq!(output.code, 0, "{}\n{}", output.stdout, output.stderr);
    assert_eq!(summary["status"], "success");
    assert_eq!(summary["passed"], 3, "{summary:#}");
    assert_eq!(summary["skipped"], 1);
    let names: Vec<&str> =
        summary["jobs"].as_array().unwrap().iter().map(|j| j["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["prepare", "test (fast)", "test (slow, more)", "never"]);
}

#[test]
fn rerun_continues_from_the_failed_step_with_new_code() {
    let workflow = format!(
        r#"{HEADER}jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
      - name: Expensive setup
        run: |
          echo ran >> "$RUNNER_TEMP/setup-count"
          echo "FROM_SETUP=kept" >> "$GITHUB_ENV"
      - name: Check
        run: bash check.sh
      - name: After
        run: |
          test "$FROM_SETUP" = kept
          test "$(wc -l < "$RUNNER_TEMP/setup-count" | tr -d ' ')" = 1
"#
    );
    let repo = Repo::new(&[
        (".github/workflows/ci.yml", &workflow),
        ("check.sh", "echo 'error: the answer is wrong'\nexit 3\n"),
    ]);

    let first = repo.run(&[]);
    let summary = first.summary();
    assert_eq!(first.code, 1);
    assert_eq!(summary["status"], "failure");
    let failure = &summary["failures"][0];
    assert_eq!(failure["step"], "Check");
    assert_eq!(failure["exit_code"], 3);
    assert_eq!(failure["location"], ".github/workflows/ci.yml:14");
    assert!(failure["excerpt"].to_string().contains("the answer is wrong"), "{failure:#}");
    assert_eq!(first.step("After")["conclusion"], "skipped");

    // Fix the code without committing, then continue the same run.
    write(repo.path(), "check.sh", "echo fixed\n");
    let second = repo.greenci(&["rerun", "--json"]);
    let summary = second.summary();
    assert_eq!(second.code, 0, "{}\n{}", second.stdout, second.stderr);
    assert_eq!(summary["status"], "success");
    assert_eq!(summary["attempt"], 2);
    assert_eq!(summary["run_id"], first.summary()["run_id"]);
    let ran: Vec<String> = second
        .events()
        .iter()
        .filter(|e| e["event"] == "step_started")
        .map(|e| e["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ran, ["Check", "After"], "earlier steps must not run again");

    // Nothing left to do.
    let third = repo.greenci(&["rerun"]);
    assert_eq!(third.code, 2);
    assert!(third.stderr.contains("no failed job"), "{}", third.stderr);

    // --from restarts a job that passed, from the step named.
    let again = repo.greenci(&["rerun", "--json", "--job", "build", "--from", "After"]);
    assert_eq!(again.code, 0, "{}\n{}", again.stdout, again.stderr);
    assert_eq!(again.events().iter().filter(|e| e["event"] == "step_started").count(), 1);
}

#[test]
fn uncommitted_changes_are_what_gets_tested() {
    let workflow = format!(
        r#"{HEADER}jobs:
  look:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
      - run: |
          test "$(cat changed.txt)" = new
          test -f untracked.txt
          test ! -e deleted.txt
          test ! -e ignored/secret.txt
          test "$(git rev-parse HEAD)" = "$GITHUB_SHA"
          test -n "$(git status --porcelain)"
"#
    );
    let repo = Repo::new(&[
        (".github/workflows/ci.yml", &workflow),
        ("changed.txt", "old\n"),
        ("deleted.txt", "bye\n"),
        (".gitignore", "ignored/\n"),
    ]);
    write(repo.path(), "changed.txt", "new\n");
    write(repo.path(), "untracked.txt", "hello\n");
    write(repo.path(), "ignored/secret.txt", "no\n");
    fs::remove_file(repo.path().join("deleted.txt")).unwrap();

    let output = repo.run(&[]);
    assert_eq!(output.code, 0, "{}\n{}", output.stdout, output.stderr);
    // The repository itself is left exactly as it was.
    let refs = Command::new("git")
        .arg("-C")
        .arg(repo.path())
        .args(["for-each-ref", "refs/greenci"])
        .output()
        .unwrap();
    assert!(refs.stdout.is_empty(), "temporary refs must be removed");
}

#[test]
fn a_job_that_cannot_run_here_is_not_a_pass() {
    let foreign = if cfg!(target_os = "macos") { "windows-latest" } else { "macos-latest" };
    let repo = Repo::with_workflow(&format!(
        "on: push\njobs:\n  elsewhere:\n    runs-on: {foreign}\n    steps:\n      - run: echo hi\n  after:\n    needs: elsewhere\n    runs-on: {foreign}\n    steps:\n      - run: echo hi\n"
    ));
    let output = repo.greenci(&["run", "--json"]);
    let summary = output.summary();
    assert_eq!(output.code, 3, "nothing ran, so the exit code must not be 0");
    assert_eq!(summary["status"], "nothing");
    assert_eq!(summary["unsupported"], 1);
    assert_eq!(summary["skipped"], 1);
    assert!(summary["jobs"][0]["reason"].as_str().unwrap().contains("needs"));

    let listing = repo.greenci(&["list"]);
    assert!(listing.stdout.contains("-> no: needs"), "{}", listing.stdout);
}

#[test]
fn conditions_timeouts_and_continue_on_error() {
    let repo = Repo::with_workflow(&format!(
        r#"{HEADER}jobs:
  job:
    runs-on: ubuntu-latest
    steps:
      - name: Tolerated
        continue-on-error: true
        run: exit 9
      - name: Still green
        run: test "${{{{ job.status }}}}" = success
      - name: Too slow
        timeout-minutes: 0.02
        run: sleep 30
      - name: Skipped after failure
        run: echo no
      - name: On failure
        if: failure()
        run: echo yes
      - name: Always
        if: always()
        run: test "${{{{ job.status }}}}" = failure
"#
    ));
    let started = std::time::Instant::now();
    let output = repo.run(&[]);
    assert!(started.elapsed().as_secs() < 25, "the timeout must stop the step");
    assert_eq!(output.code, 1);
    let tolerated = output.step("Tolerated");
    assert_eq!(
        (tolerated["outcome"].as_str(), tolerated["conclusion"].as_str()),
        (Some("failure"), Some("success"))
    );
    assert_eq!(output.step("Still green")["conclusion"], "success");
    assert_eq!(output.step("Too slow")["conclusion"], "failure");
    assert_eq!(output.step("Skipped after failure")["conclusion"], "skipped");
    assert_eq!(output.step("On failure")["conclusion"], "success");
    assert_eq!(output.step("Always")["conclusion"], "success");
    assert_eq!(output.summary()["failures"][0]["step"], "Too slow");
}

#[test]
fn workflow_commands_and_secrets() {
    let repo = Repo::with_workflow(&format!(
        r#"{HEADER}jobs:
  job:
    runs-on: ubuntu-latest
    steps:
      - id: old
        run: |
          echo "::set-output name=legacy::works"
          echo "::add-mask::runtime-secret"
          echo "token is ${{{{ secrets.TOKEN }}}} and runtime-secret"
      - run: |
          test "${{{{ steps.old.outputs.legacy }}}}" = works
          echo "::error file=src/a.rs,line=3::boom happened"
          exit 1
"#
    ));
    let output = repo.run(&["--secret", "TOKEN=hunter2-secret"]);
    assert_eq!(output.code, 1);
    let annotation = &output.summary()["failures"][0]["annotations"][0];
    assert_eq!(annotation["message"], "boom happened");
    assert_eq!(annotation["file"], "src/a.rs");
    assert_eq!(annotation["line"], 3);

    let logs = repo.greenci(&["logs", "--job", "job"]);
    assert!(logs.stdout.contains("token is *** and ***"), "{}", logs.stdout);
    assert!(!logs.stdout.contains("hunter2-secret"), "a secret reached the log");
    let failed_only = repo.greenci(&["logs"]);
    assert!(failed_only.stdout.contains("boom happened") && !failed_only.stdout.contains("token is"));
}

#[test]
fn exec_runs_inside_the_failed_step() {
    let repo = Repo::new(&[
        (
            ".github/workflows/ci.yml",
            &format!(
                "{HEADER}jobs:\n  job:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v6\n      - run: echo \"MARK=from-earlier-step\" >> \"$GITHUB_ENV\"\n      - name: Broken\n        env:\n          STEP_ONLY: mine\n        run: exit 1\n"
            ),
        ),
        ("marker.txt", "in the workspace\n"),
    ]);
    assert_eq!(repo.run(&[]).code, 1);
    let output =
        repo.greenci(&["exec", "--", "bash", "-c", "echo \"$MARK/$STEP_ONLY/$(cat marker.txt)\"; exit 7"]);
    assert!(
        output.stdout.contains("from-earlier-step/mine/in the workspace"),
        "{}\n{}",
        output.stdout,
        output.stderr
    );
    assert_eq!(output.code, 7, "the command's exit code is passed through");
}

#[test]
fn cache_is_restored_by_the_next_run() {
    let repo = Repo::with_workflow(&format!(
        r#"{HEADER}jobs:
  job:
    runs-on: ubuntu-latest
    steps:
      - id: cache
        uses: actions/cache@v4
        with:
          path: deps
          key: deps-v1
      - name: Report
        run: |
          echo "hit=[${{{{ steps.cache.outputs.cache-hit }}}}]"
          if [ -f deps/lib.txt ]; then echo "restored: $(cat deps/lib.txt)"; fi
          mkdir -p deps && echo payload > deps/lib.txt
"#
    ));
    let first = repo.run(&["--logs"]);
    assert_eq!(first.code, 0, "{}\n{}", first.stdout, first.stderr);
    assert!(first.stdout.contains("hit=[]"));
    assert!(!first.stdout.contains("restored:"));

    let second = repo.run(&["--logs"]);
    assert_eq!(second.code, 0, "{}\n{}", second.stdout, second.stderr);
    assert!(second.stdout.contains("hit=[true]"), "{}", second.stdout);
    assert!(second.stdout.contains("restored: payload"));
}

#[test]
fn dispatch_inputs_and_other_events() {
    let repo = Repo::with_workflow(
        "on:\n  workflow_dispatch:\n    inputs:\n      target:\n        default: staging\n      dry:\n        type: boolean\n        default: true\njobs:\n  job:\n    runs-on: ubuntu-latest\n    steps:\n      - shell: bash\n        run: |\n          test \"${{ github.event_name }}\" = workflow_dispatch\n          test \"${{ inputs.target }}\" = production\n          test \"${{ inputs.dry }}\" = true\n          test \"${{ github.ref }}\" = refs/tags/v9\n          test \"${{ github.ref_type }}\" = tag\n",
    );
    // A workflow that no push starts is never picked by default.
    let unnamed = repo.run(&[]);
    assert_eq!(unnamed.code, 2);
    assert!(unnamed.stderr.contains("name one"), "{}", unnamed.stderr);

    let output = repo.run(&["ci.yml", "--input", "target=production", "--ref", "refs/tags/v9"]);
    assert_eq!(output.code, 0, "{}\n{}", output.stdout, output.stderr);
    assert_eq!(output.summary()["trigger"], "workflow_dispatch");
}

#[test]
fn check_finds_problems_without_running() {
    let repo = Repo::with_workflow(
        "on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n    needs: ghost\n    steps:\n      - run: echo ${{ github. }}\n",
    );
    let output = repo.greenci(&["check"]);
    assert_eq!(output.code, 2);
    assert!(
        output.stdout.contains("ci.yml:4: job 'a' needs 'ghost', which does not exist"),
        "{}",
        output.stdout
    );
    assert!(output.stdout.contains("ci.yml:7: in 'run'"), "{}", output.stdout);
    // And a run refuses to start.
    let run = repo.run(&[]);
    assert_eq!(run.code, 2);
    assert!(run.stderr.contains("ghost"));
}

#[test]
fn reusable_workflows_run_as_part_of_the_caller() {
    let caller = "on: push\njobs:\n  call:\n    uses: ./.github/workflows/build.yml\n    with:\n      target: prod\n    secrets: inherit\n  after:\n    needs: call\n    runs-on: ubuntu-latest\n    steps:\n      - shell: bash\n        run: test \"${{ needs.call.outputs.artifact }}\" = prod-built\n";
    let called = r#"on:
  workflow_call:
    inputs:
      target:
        type: string
        required: true
      level:
        type: number
        default: 2
    outputs:
      artifact:
        value: ${{ jobs.compile.outputs.name }}
defaults:
  run:
    shell: bash
jobs:
  compile:
    runs-on: ubuntu-latest
    outputs:
      name: ${{ steps.n.outputs.name }}
    steps:
      - id: n
        run: |
          test "${{ inputs.level }}" = 2
          test "${{ github.event_name }}" = push
          test "${{ secrets.TOKEN }}" = inherited
          echo "name=${{ inputs.target }}-built" >> "$GITHUB_OUTPUT"
  verify:
    needs: compile
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
      - run: test "${{ needs.compile.outputs.name }}" = prod-built
      - name: Check
        run: bash check.sh
"#;
    let repo = Repo::new(&[
        (".github/workflows/ci.yml", caller),
        (".github/workflows/build.yml", called),
        ("check.sh", "exit 5\n"),
    ]);
    let first = repo.run(&["ci.yml", "--secret", "TOKEN=inherited"]);
    let summary = first.summary();
    assert_eq!(first.code, 1, "{}\n{}", first.stdout, first.stderr);
    let jobs: Vec<(&str, &str)> = summary["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|j| (j["name"].as_str().unwrap(), j["result"].as_str().unwrap()))
        .collect();
    assert_eq!(jobs, [("call / compile", "success"), ("call / verify", "failure"), ("after", "skipped")]);
    assert_eq!(summary["failures"][0]["job"], "call/verify");
    assert!(summary["failures"][0]["location"].as_str().unwrap().starts_with(".github/workflows/build.yml:"));

    // exec reaches a job inside the called workflow, with its inputs.
    let inside =
        repo.greenci(&["exec", "--secret", "TOKEN=inherited", "--", "bash", "-c", "echo job=$GITHUB_JOB"]);
    assert!(inside.stdout.contains("job=verify"), "{}\n{}", inside.stdout, inside.stderr);

    write(repo.path(), "check.sh", "exit 0\n");
    let second = repo.greenci(&["rerun", "--json", "--secret", "TOKEN=inherited"]);
    assert_eq!(second.code, 0, "{}\n{}", second.stdout, second.stderr);
    let started: Vec<String> = second
        .events()
        .iter()
        .filter(|e| e["event"] == "step_started")
        .map(|e| format!("{}: {}", e["job"].as_str().unwrap(), e["name"].as_str().unwrap()))
        .collect();
    assert_eq!(started.first().map(String::as_str), Some("call/verify: Check"), "{started:?}");
    assert_eq!(second.summary()["passed"], 3);
}

#[test]
fn a_missing_reusable_workflow_fails_the_run_and_can_be_retried() {
    let repo = Repo::with_workflow(&format!(
        "{HEADER}jobs:\n  call:\n    uses: ./.github/workflows/build.yml\n  other:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n"
    ));
    let first = repo.run(&[]);
    let summary = first.summary();
    assert_eq!(first.code, 1, "{}\n{}", first.stdout, first.stderr);
    assert_eq!(summary["failed"], 1);
    assert_eq!(summary["passed"], 1);
    let call = summary["jobs"].as_array().unwrap().iter().find(|job| job["job"] == "call").unwrap();
    assert!(call["reason"].as_str().unwrap().contains("build.yml"));
    let status = repo.greenci(&["status"]);
    assert!(status.stdout.contains("failed: call:"), "{}", status.stdout);

    write(
        repo.path(),
        ".github/workflows/build.yml",
        "on: workflow_call\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - shell: bash\n        run: echo fixed\n",
    );
    let second = repo.greenci(&["rerun", "--json"]);
    assert_eq!(second.code, 0, "{}\n{}", second.stdout, second.stderr);
    assert_eq!(second.summary()["passed"], 2);
    assert_eq!(second.summary()["failed"], 0);
}

#[test]
fn path_filters_use_the_worktree_even_without_a_remote() {
    let repo = Repo::with_workflow(
        "on:\n  push:\n    paths: ['src/caffè file.txt']\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - shell: bash\n        run: echo ran\n",
    );
    write(repo.path(), "docs/file.txt", "unrelated");
    let skipped = repo.run(&[]);
    assert_eq!(skipped.code, 2, "{}\n{}", skipped.stdout, skipped.stderr);
    assert!(skipped.stderr.contains("no workflow runs"));
    write(repo.path(), "src/caffè file.txt", "matches");
    let ran = repo.run(&[]);
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, ran.stderr);
    assert_eq!(ran.summary()["passed"], 1);
}

#[test]
fn logs_tail_counts_matching_lines() {
    let repo = Repo::with_workflow(&format!(
        "{HEADER}jobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - name: Output\n        run: |\n          printf '%s\\n' MATCH-one skip Match-two match-three skip\n          exit 1\n"
    ));
    assert_eq!(repo.run(&[]).code, 1);
    let logs = repo.greenci(&["logs", "--grep", "MATCH", "--tail", "2"]);
    assert_eq!(logs.code, 0, "{}", logs.stderr);
    assert_eq!(logs.stdout.lines().skip(1).collect::<Vec<_>>(), ["Match-two", "match-three"]);
    let tail = repo.greenci(&["logs", "--tail", "2"]);
    assert_eq!(tail.code, 0, "{}", tail.stderr);
    assert_eq!(tail.stdout.lines().skip(1).collect::<Vec<_>>(), ["match-three", "skip"]);
}

/// The bug this guards against: `greenci run` starting a release workflow
/// that GitHub would only start for a tag.
#[test]
fn a_release_workflow_does_not_start_on_a_branch_push() {
    let job = "jobs:\n  job:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo hi\n";
    let repo = Repo::new(&[
        (".github/workflows/ci.yml", &format!("name: CI\non: [push, pull_request]\n{job}")),
        (".github/workflows/release.yml", &format!("name: Release\non:\n  push:\n    tags: ['v*']\n{job}")),
        (
            ".github/workflows/nightly.yml",
            &format!("name: Nightly\non:\n  schedule:\n    - cron: '0 3 * * *'\n{job}"),
        ),
    ]);
    let started = |output: &Output| -> Vec<String> {
        output
            .events()
            .iter()
            .filter(|e| e["event"] == "run_started")
            .map(|e| e["workflow"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(started(&repo.run(&[])), ["CI"]);
    assert_eq!(started(&repo.run(&["--ref", "refs/tags/v1.0.0"])), ["CI", "Release"]);
    // Asking for it by name always works.
    assert_eq!(started(&repo.run(&["release.yml"])), ["Release"]);
    assert_eq!(started(&repo.run(&["Nightly"])), ["Nightly"]);
}

#[test]
fn pre_push_hook_and_committed_only() {
    let repo = Repo::new(&[
        (
            ".github/workflows/ci.yml",
            &format!(
                "{HEADER}jobs:\n  job:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@v6\n      - run: test \"$(cat state.txt)\" = good\n      - run: test -z \"$ACTIONS_CACHE_URL\"\n"
            ),
        ),
        ("state.txt", "good\n"),
    ]);
    // An uncommitted change breaks the working tree, not the commit.
    write(repo.path(), "state.txt", "bad\n");
    assert_eq!(repo.run(&[]).code, 1);
    assert_eq!(repo.run(&["--committed"]).code, 0, "--committed must test HEAD, not the working tree");

    let installed = repo.greenci(&["hook", "install"]);
    assert_eq!(installed.code, 0, "{}", installed.stderr);
    let hook = repo.path().join(".git").join("hooks").join("pre-push");
    let script = fs::read_to_string(&hook).unwrap();
    assert!(script.starts_with("#!/bin/sh\n") && script.contains("greenci run --committed --quiet"));
    assert_eq!(repo.greenci(&["hook", "install"]).code, 0, "installing twice is fine");
    assert!(repo.greenci(&["hook", "uninstall"]).stdout.contains("removed"));
    assert!(!hook.exists());

    // A hook someone else wrote is not touched.
    fs::write(&hook, "#!/bin/sh\necho mine\n").unwrap();
    assert_eq!(repo.greenci(&["hook", "install"]).code, 2);
    assert_eq!(repo.greenci(&["hook", "uninstall"]).code, 2);
    assert_eq!(fs::read_to_string(&hook).unwrap(), "#!/bin/sh\necho mine\n");
    assert_eq!(repo.greenci(&["hook", "install", "--force"]).code, 0);
}

fn have(program: &str) -> bool {
    Command::new(program)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Actions are cloned from `GREENCI_ACTIONS_URL`, which here is a folder
/// of local repositories, so no test touches the network.
#[test]
fn remote_actions_composite_and_javascript() {
    let actions = tempfile::tempdir().unwrap();
    let composite = actions.path().join("acme").join("hello");
    write(
        &composite,
        "action.yml",
        "name: Hello\ninputs:\n  who:\n    default: world\noutputs:\n  greeting:\n    value: ${{ steps.g.outputs.greeting }}\nruns:\n  using: composite\n  steps:\n    - id: g\n      shell: bash\n      run: echo \"greeting=hello ${{ inputs.who }} from $(basename \"$GITHUB_ACTION_PATH\")\" >> \"$GITHUB_OUTPUT\"\n",
    );
    git(&composite, &["init", "-q"]);
    git(&composite, &["add", "-A"]);
    git(&composite, &["commit", "-q", "-m", "v1"]);
    git(&composite, &["tag", "v1"]);

    let node = actions.path().join("acme").join("js");
    write(
        &node,
        "action.yml",
        "name: JS\ninputs:\n  value:\n    default: fallback\nruns:\n  using: node24\n  main: main.js\n  post: post.js\n",
    );
    write(
        &node,
        "main.js",
        "const fs = require('fs');\nfs.appendFileSync(process.env.GITHUB_OUTPUT, 'echoed=' + process.env.INPUT_VALUE + '\\n');\nfs.appendFileSync(process.env.GITHUB_STATE, 'remembered=from-main\\n');\nconsole.log('main ran');\n",
    );
    write(&node, "post.js", "console.log('post saw ' + process.env.STATE_remembered);\n");
    git(&node, &["init", "-q"]);
    git(&node, &["add", "-A"]);
    git(&node, &["commit", "-q", "-m", "v1"]);
    git(&node, &["branch", "release"]);

    let js_steps = if have("node") {
        "      - id: js\n        uses: acme/js@release\n        with:\n          value: given\n      - run: test \"${{ steps.js.outputs.echoed }}\" = given\n"
    } else {
        ""
    };
    let mut repo = Repo::with_workflow(&format!(
        "{HEADER}jobs:\n  job:\n    runs-on: ubuntu-latest\n    steps:\n      - id: hello\n        uses: acme/hello@v1\n        with:\n          who: tests\n      - run: test \"${{{{ steps.hello.outputs.greeting }}}}\" = \"hello tests from v1\"\n{js_steps}"
    ));
    repo.actions = Some(actions.path().to_path_buf());

    let output = repo.run(&["--logs"]);
    assert_eq!(output.code, 0, "{}\n{}", output.stdout, output.stderr);
    if have("node") {
        assert!(output.stdout.contains("main ran"));
        assert!(output.stdout.contains("post saw from-main"), "the post step gets the state main saved");
        assert_eq!(output.step("Post Run acme/js@release")["conclusion"], "success");
    }

    // A second run must not need the source any more.
    repo.actions = Some(actions.path().join("gone"));
    assert_eq!(repo.run(&["--offline"]).code, 0);
}

#[test]
fn mcp_server_runs_a_workflow() {
    let repo = Repo::with_workflow(&format!(
        "{HEADER}jobs:\n  job:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo from-mcp; exit 4\n"
    ));
    let mut child = repo
        .command(&["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut request = |message: Value| -> Value {
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
        loop {
            let mut line = String::new();
            assert!(stdout.read_line(&mut line).unwrap() > 0, "the server closed its output");
            let reply: Value = serde_json::from_str(&line).unwrap();
            if reply["id"] == message["id"] {
                return reply;
            }
        }
    };

    let init = request(
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "greenci");

    let run = request(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "greenci_run", "arguments": {"host": true}, "_meta": {"progressToken": "p"}}}));
    let summary = &run["result"]["structuredContent"];
    assert_eq!(summary["status"], "failure", "{run:#}");
    assert_eq!(summary["failures"][0]["exit_code"], 4);
    assert!(summary["failures"][0]["excerpt"].to_string().contains("from-mcp"));

    let exec = request(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {"name": "greenci_exec", "arguments": {"command": "echo job=$GITHUB_JOB"}}}));
    assert_eq!(exec["result"]["structuredContent"]["exit_code"], 0, "{exec:#}");
    assert!(exec["result"]["structuredContent"]["output"].as_str().unwrap().contains("job=job"));

    let logs = request(
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "greenci_logs", "arguments": {}}}),
    );
    assert!(logs["result"]["content"][0]["text"].as_str().unwrap().contains("from-mcp"));

    drop(stdin);
    assert!(child.wait().unwrap().success());
}

/// Runs only where `GREENCI_TEST_DOCKER=1` says a Docker daemon is there
/// (the Linux CI job). Everything else in this file runs on the host.
#[test]
fn linux_jobs_run_in_containers() {
    if std::env::var("GREENCI_TEST_DOCKER").as_deref() != Ok("1") {
        return;
    }
    let repo = Repo::new(&[
        (
            ".github/workflows/ci.yml",
            &format!(
                r#"{HEADER}jobs:
  plain:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
      - id: os
        run: |
          test "$RUNNER_OS" = Linux
          test "$(cat hello.txt)" = "from the host"
          test "$GITHUB_WORKSPACE" = "$PWD"
          echo "kernel=$(uname -s)" >> "$GITHUB_OUTPUT"
          echo made-in-container > out.txt
      - run: test "${{{{ steps.os.outputs.kernel }}}}" = Linux
      - uses: actions/upload-artifact@v4
        with:
          name: out
          path: out.txt
  in-container:
    needs: plain
    runs-on: ubuntu-latest
    container: alpine:3.20
    services:
      cache:
        image: redis:7-alpine
    steps:
      - shell: sh
        run: |
          grep -q Alpine /etc/os-release
          ping -c 1 -W 5 cache
          wget -q -O - --header "Authorization: Bearer $ACTIONS_RUNTIME_TOKEN" "${{ACTIONS_CACHE_URL}}_apis/artifactcache/caches?key=x" | grep -q totalCount
"#
            ),
        ),
        ("hello.txt", "from the host\n"),
    ]);
    let mut command = repo.command(&["run", "--docker", "--json", "-P", "ubuntu-latest=debian:stable-slim"]);
    command.env_remove("GREENCI_DOCKER");
    let output = command.stdin(Stdio::null()).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stdout}\n{stderr}");
    let summary: Value = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|e| e["event"] == "run_finished")
        .map(|e| e["summary"].clone())
        .unwrap();
    assert_eq!(summary["passed"], 2, "{summary:#}");
    assert!(summary["jobs"][0]["backend"].as_str().unwrap().starts_with("docker "));
    eprintln!("docker backend ran: {}", summary["jobs"]);
}

/// Runs only where `GREENCI_TEST_WSL` names a WSL distribution that has
/// `bash` and `git`.
#[test]
fn linux_jobs_run_in_wsl() {
    let Ok(distro) = std::env::var("GREENCI_TEST_WSL") else { return };
    let repo = Repo::new(&[
        (
            ".github/workflows/ci.yml",
            &format!(
                r#"{HEADER}jobs:
  linux:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
      - id: os
        run: |
          test "$RUNNER_OS" = Linux
          test "$(uname -s)" = Linux
          test "$(cat hello.txt)" = "from windows"
          test "$GITHUB_WORKSPACE" = "$PWD"
          echo "kernel=$(uname -s)" >> "$GITHUB_OUTPUT"
          echo "CARRIED=yes" >> "$GITHUB_ENV"
          echo made-in-wsl > out.txt
      - env:
          TRICKY: "a'b c"
        run: |
          test "${{{{ steps.os.outputs.kernel }}}}" = Linux
          test "$CARRIED" = yes
          test "$TRICKY" = "a'b c"
      - uses: actions/upload-artifact@v4
        with:
          name: out
          path: out.txt
      - name: Too slow
        timeout-minutes: 0.03
        run: sleep 60
"#
            ),
        ),
        ("hello.txt", "from windows\n"),
    ]);
    let run = |args: &[&str]| {
        let output = repo.command(args).env("GREENCI_WSL", &distro).stdin(Stdio::null()).output().unwrap();
        Output {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    };
    let started = std::time::Instant::now();
    let output = run(&["run", "--json"]);
    let summary = output.summary();
    assert_eq!(output.code, 1, "{}\n{}", output.stdout, output.stderr);
    assert!(started.elapsed().as_secs() < 50, "the timeout must stop the step inside WSL");
    assert!(summary["jobs"][0]["backend"].as_str().unwrap().starts_with("wsl "), "{summary:#}");
    assert_eq!(summary["failures"][0]["step"], "Too slow", "{summary:#}");
    assert_eq!(output.step("Run actions/upload-artifact@v4")["conclusion"], "success");

    let exec = run(&["exec", "--", "uname", "-s"]);
    assert!(exec.stdout.contains("Linux"), "{}\n{}", exec.stdout, exec.stderr);
}
