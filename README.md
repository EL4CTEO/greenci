# greenci

**Run your GitHub Actions workflows on your own machine. When a step fails, fix it and re-run from that step.**

No more pushing "fix ci" five times and waiting ten minutes each time. Built for people and for coding agents.

```console
$ greenci run
greenci CI (.github/workflows/ci.yml)  on push  run 891ttg8

test (windows-latest)  [host]
  ok    Run actions/checkout@v6  1.2s
  ok    Run dtolnay/rust-toolchain@stable  2.9s
  ok    Run Swatinem/rust-cache@v2  2.0s
  ok    Format  1.2s
  FAIL  Lint  13.1s  exit 1
  skip  Test
FAIL  test (windows-latest)  20.3s

N/A   test (macos-latest)  needs macOS (macos-latest); this machine runs Windows

$ # fix the code, then:
$ greenci rerun
greenci CI (.github/workflows/ci.yml)  on push  run 891ttg8  attempt 2

test (windows-latest)  [host]
  ok    Lint  3.1s
  ok    Test  16.9s
  ok    Post Run Swatinem/rust-cache@v2  151ms
PASS  test (windows-latest)  20.9s
```

That is greenci running its own CI. `rerun` did not check out, install or rebuild from zero: it put the new code into the same workspace and continued at `Lint`.

## Install

```sh
cargo install greenci
```

You need `git`. JavaScript actions need `node`. Linux jobs need Docker on macOS, and Docker or a WSL distribution on Windows.

## Use

```sh
greenci run                 # everything a push of this branch would start
greenci run ci.yml -j test  # one workflow, one job (and the jobs it needs)
greenci rerun               # after a fix: continue from the failed step
greenci exec -- cargo test  # run a command inside the failed step
greenci shell               # or open a shell there
greenci logs                # the log of the steps that failed
greenci list                # workflows, jobs, and which can run here
greenci check               # find workflow errors without running anything
greenci hook install        # stop a `git push` when CI fails locally
```

It reads the workflows you already have. There is no config file, and nothing is written inside your repository.

## What makes it different

- **Re-run from the step that broke.** Every step leaves a snapshot (environment, `PATH`, outputs, post-steps). `rerun` restores it, brings your uncommitted changes into the workspace and continues. Build outputs stay, so the rebuild is incremental.
- **It tests the code you have, not the code you pushed.** `actions/checkout` gives the job `HEAD` plus your uncommitted changes, minus ignored files. Your index, branch and files are not touched.
- **A command in the failed step's environment.** `greenci exec -- <command>` has the same workspace, variables and `PATH` the step had.
- **It does not pretend.** A job that needs an OS this machine cannot provide is reported as `N/A`, with the reason, and the exit code is not 0 if nothing ran. `--host` forces it onto this machine when you want to try anyway.
- **Real actions.** Composite, JavaScript (with `pre` and `post`) and Docker actions are downloaded and run as they are.

## For coding agents

`greenci run --json` prints one JSON object per line and ends with a summary. For each failure it gives the step, the exit code, the workflow line and the log lines that explain it, instead of thousands of lines of build output.

`greenci mcp` is an MCP server with the same operations: `greenci_run`, `greenci_rerun`, `greenci_status`, `greenci_logs`, `greenci_exec`, `greenci_list`.

```json
{ "mcpServers": { "greenci": { "command": "greenci", "args": ["mcp"] } } }
```

For Claude Code, this repository is also a plugin: `/plugin marketplace add EL4CTEO/greenci`.

Exit codes: `0` passed, `1` failed, `2` bad usage or a broken workflow, `3` no job could run here.

## Where jobs run

| `runs-on` | On Linux | On macOS | On Windows |
| --- | --- | --- | --- |
| `ubuntu-*` | host | Docker | Docker, or WSL |
| `macos-*` | N/A | host | N/A |
| `windows-*` | N/A | N/A | host |

**"Host" means the steps run directly on your machine, like a self-hosted runner.** A step that installs or deletes something does it for real, and actions written for throwaway runners behave as if yours were one. Use `--docker` to put Linux jobs in containers on Linux too, and `--wsl` to prefer WSL over Docker on Windows. Images come from `-P ubuntu-latest=image`; the default is `ghcr.io/catthehacker/ubuntu:act-latest`.

## How faithful it is

Works: `run` steps in every shell GitHub documents, the whole expression language (`hashFiles`, `fromJSON`, `case`, status functions), every context, matrices with `include`/`exclude` and dynamic matrices, `needs`, outputs, `if`, `continue-on-error`, `timeout-minutes`, reusable workflows, `GITHUB_ENV`/`GITHUB_OUTPUT`/`GITHUB_PATH`/`GITHUB_STATE`, workflow commands, secret masking, job containers and services.

Replaced with local versions, because the real ones talk to GitHub's servers: `actions/checkout`, `actions/cache`, `actions/upload-artifact`, `actions/download-artifact`.

Not yet:

- Actions that cache through GitHub's cache service (`Swatinem/rust-cache`, `setup-node` with `cache:`) get a local cache service in Docker jobs only. On the host and in WSL they run but skip the caching, on purpose: such actions also clean up what they cache (`rust-cache` empties `~/.cargo/bin` and deletes your crates.io token), which is fine on a runner and not on your machine.
- `permissions`, `concurrency`, environments and OIDC tokens are ignored.
- The Docker and WSL backends are new and have had much less use than host mode. In WSL the workspace is on the Windows disk (`/mnt/c`), so builds are slower than on Linux.

`greenci run` with no workflow starts what a push (or a pull request) of the current branch would start on GitHub: `branches`, `tags` and `paths` filters are applied, so a release workflow never starts by accident. Naming a workflow always runs it.

`greenci rerun` skips the steps that already passed. Before you push, finish with a full `greenci run`, or let the hook do it: `greenci hook install` adds a pre-push hook that runs `greenci run --committed` (the commit, without uncommitted changes) and stops the push if it fails.

## Secrets and variables

```sh
greenci run -s NPM_TOKEN             # value taken from your environment
greenci run -s GITHUB_TOKEN="$(gh auth token)"
greenci run --var REGION=eu --input version=1.2.3 -e workflow_dispatch
```

`.secrets` and `.vars` files in the repository (`NAME=value` lines) are read automatically. Secrets are masked in output and never written to disk.

## Data

Runs, logs, workspaces and downloaded actions live in the user cache directory (`%LOCALAPPDATA%\greenci`, `~/.cache/greenci`, `~/Library/Caches/greenci`), or in `GREENCI_HOME`. `greenci clean` removes this repository's runs; `greenci clean --all` removes everything.

## License

MIT
