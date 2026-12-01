---
description: Run the repository's CI locally and fix it until it is green
---

Use the greenci skill. Run `greenci run --json`, fix every failure, `greenci rerun --json` until it passes, then
finish with one full `greenci run --json`. Report which jobs passed and which could not run on this machine.
$ARGUMENTS
