# Changelog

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
