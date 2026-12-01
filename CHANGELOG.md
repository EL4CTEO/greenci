# Changelog

## 0.1.0

First release.

- Run GitHub Actions workflows locally: on the host for jobs of this OS, in Docker for Linux jobs.
- `rerun`: continue a run from the step that failed, with the current working tree.
- `exec` and `shell`: a command or a shell inside a step's environment.
- Reusable workflows, job containers and services.
- Composite, JavaScript and Docker actions; local versions of `checkout`, `cache` and the artifact actions.
- `--json` output and an MCP server for coding agents.
