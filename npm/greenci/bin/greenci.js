#!/usr/bin/env node
// Runs the prebuilt greenci binary for this platform (installed as an optional dependency).
"use strict";
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");

const pkg = `@el4cteo/greenci-${process.platform}-${process.arch}`;
const exe = process.platform === "win32" ? "greenci.exe" : "greenci";
let bin;
try {
  bin = require.resolve(`${pkg}/bin/${exe}`);
} catch {
  console.error(
    `greenci: no prebuilt binary for ${process.platform}-${process.arch} (${pkg} isn't installed).\n` +
      "Reinstall without --omit=optional, or build it: cargo install greenci",
  );
  process.exit(1);
}
// npm can unpack the binary without its execute bit.
if (process.platform !== "win32") {
  try {
    fs.chmodSync(bin, 0o755);
  } catch {
    // spawnSync reports EACCES if the file still isn't executable
  }
}
const run = spawnSync(bin, process.argv.slice(2), { stdio: "inherit" });
if (run.error) {
  console.error(`greenci: ${run.error.message}`);
  process.exit(1);
}
process.exit(run.status ?? 1);
