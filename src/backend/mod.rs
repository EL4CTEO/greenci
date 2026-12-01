//! Where steps actually execute: this machine, or a container on it.

mod docker;
mod host;
pub mod wsl;

use std::path::{Path, PathBuf};
use std::process::Command;

pub use docker::{
    Docker, DockerSpec, Service, ServiceSpec, bridge_gateway, docker_available, docker_program, remove_run,
    split_options, start_services, stop_services,
};
pub use host::Host;
pub use wsl::Wsl;

use crate::env::EnvMap;
use crate::util::Os;

/// One process to start inside a backend.
#[derive(Debug, Clone)]
pub struct Exec {
    /// Program and arguments, with paths as the backend sees them.
    pub argv: Vec<String>,
    /// Appended to the command line untouched. Windows only; `cmd.exe`
    /// parses quotes its own way and must not be re-quoted.
    pub raw_tail: Option<String>,
    /// The complete environment of the process.
    pub env: EnvMap,
    /// Working directory, as a path on this machine.
    pub cwd: PathBuf,
    /// Give the process our terminal instead of a pipe.
    pub interactive: bool,
}

pub trait Backend: Send + Sync {
    /// The OS steps see, which decides shells, path separators and
    /// `runner.os`.
    fn os(&self) -> Os;

    fn arch(&self) -> String;

    /// Shown next to the job: `host` or `docker <image>`.
    fn describe(&self) -> String;

    /// The environment a step starts from before the workflow adds to it.
    fn base_env(&self) -> &EnvMap;

    /// Translates a path on this machine into the path steps must use.
    fn guest_path(&self, host: &Path) -> String;

    /// Finds a program the way a step would, or `None` if it is missing.
    fn find_program(&self, name: &str, env: &EnvMap) -> Option<String>;

    fn command(&self, exec: &Exec) -> Command;

    /// Stops processes of a job that outlived their step. Backends whose
    /// processes die with them need not do anything.
    fn kill_stragglers(&self, _tracking_id: &str) {}

    /// Releases what the backend holds. `keep` asks to leave it resumable
    /// (a failed job can be re-run from a step).
    fn finish(&self, keep: bool);
}
