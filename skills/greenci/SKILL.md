---
name: greenci
description: Run a repository's GitHub Actions workflows on this machine before pushing, read why a step failed, fix it and re-run from that step. Use when the user asks whether CI will pass, wants CI fixed, is about to push or open a pull request, or says "check the CI", "run the workflow locally", "why is the build red".
---

# greenci

The `greenci` CLI runs `.github/workflows` locally. The same operations are MCP tools:
`greenci_run`, `greenci_rerun`, `greenci_status`, `greenci_logs`, `greenci_exec`, `greenci_list`.

## Loop

1. **Run**: `greenci run --json` (or `greenci run <workflow> -j <job> --json` for one job). The last line is the
   summary. Read `failures`: each has the job, the step, the exit code, the workflow line and an `excerpt` of the log.
2. **Look closer only if the excerpt is not enough**: `greenci logs --tail 100`, or `greenci logs --grep error`.
   `greenci exec -- <command>` runs a command inside the failed step: same workspace, variables and PATH.
3. **Fix the code** in the repository, not in the workspace greenci made. Do not commit; uncommitted changes are tested.
4. **Re-run**: `greenci rerun --json`. Jobs that passed are kept, the failed job continues at the failed step.
   Repeat from 1 until `status` is `success`.
5. **Finish with a full run**: `greenci run --json`. `rerun` skips steps that already passed, and a later fix can
   break an earlier step (a formatter check, for example).

## Report honestly

- `unsupported` jobs did not run: they need another OS, Docker, or a feature greenci lacks. Name them. A run with
  unsupported jobs is not "CI is green", it is "the jobs that can run here are green".
- Exit code `3` and status `nothing` mean no job could run. That is not a pass.
- `--host` runs a job on this machine whatever `runs-on` says. Say so when you used it: the result can differ.
- Host jobs run for real on the user's machine. Before using `--host` on a workflow you have not read, look at
  what its steps and actions install or delete.

## Don't

- Don't edit the workflow to make it pass unless the workflow is what is wrong.
- Don't pass secrets on the command line as `NAME=value`; use `-s NAME` to read it from the environment.
- Don't run a release or deploy workflow unless the user asked for it by name. `greenci run` with no workflow
  only starts what a push or a pull request would.
