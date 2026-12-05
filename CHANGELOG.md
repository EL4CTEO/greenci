# Changelog

## 0.2.0

- Fail the run when a reusable workflow cannot load or initialize, show the setup error in status, and clear it after a successful retry.
- Point failure summaries to the called workflow file and line.
- Enforce step deadlines and cancellation after output closes, and bound the queue of process output.
- Stream log excerpts and filtered tails with memory proportional to the lines retained, and seek directly to the end of large logs for unfiltered tails.
- Match workflow filters without recursive backtracking, reuse parsed path patterns, and consult Git only for events with path filters.
- Use local changes for path filters in repositories without an upstream, and read Git paths without relying on filename quoting.
- Start the cache service on demand for Docker jobs and release its listeners when the run ends.
- Share the previous run record across workers during reruns.

## 0.1.1

- Licensed under Apache-2.0 (0.1.0 was MIT or Apache-2.0).
- First release with prebuilt binaries.

## 0.1.0

First release.

- Run GitHub Actions workflows locally: on the host for jobs of this OS, in Docker for Linux jobs.
- `rerun`: continue a run from the step that failed, with the current working tree.
- `exec` and `shell`: a command or a shell inside a step's environment.
- Reusable workflows, job containers and services.
- Composite, JavaScript and Docker actions; local versions of `checkout`, `cache` and the artifact actions.
- `--json` output and an MCP server for coding agents.
- Linux jobs on Windows through WSL when Docker is not there.
- `hook install`: a pre-push hook that stops a push when CI fails locally.
- A local cache service for actions built on `@actions/cache`, in container jobs.
- `branches`, `tags` and `paths` filters decide what `greenci run` starts.
