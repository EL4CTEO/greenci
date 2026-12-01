use std::path::Path;
use std::process::Command;

use super::{Backend, Exec};
use crate::env::EnvMap;
use crate::util::{self, Os};

/// Runs steps directly on this machine, like a self-hosted runner.
pub struct Host {
    base: EnvMap,
}

impl Host {
    pub fn new() -> Self {
        Self { base: EnvMap::from_process(Os::host()) }
    }
}

impl Default for Host {
    fn default() -> Self {
        Self::new()
    }
}

impl Backend for Host {
    fn os(&self) -> Os {
        Os::host()
    }

    fn arch(&self) -> String {
        util::host_arch().to_string()
    }

    fn describe(&self) -> String {
        "host".to_string()
    }

    fn base_env(&self) -> &EnvMap {
        &self.base
    }

    fn guest_path(&self, host: &Path) -> String {
        host.to_string_lossy().into_owned()
    }

    fn find_program(&self, name: &str, env: &EnvMap) -> Option<String> {
        if cfg!(windows)
            && name.eq_ignore_ascii_case("bash")
            && let Some(bash) = git_bash()
        {
            return Some(bash);
        }
        let path = env.get("PATH").unwrap_or("");
        util::which_in(name, path.as_ref()).map(|p| p.to_string_lossy().into_owned())
    }

    fn command(&self, exec: &Exec) -> Command {
        let mut command = Command::new(&exec.argv[0]);
        command.args(&exec.argv[1..]);
        #[cfg(windows)]
        if let Some(tail) = &exec.raw_tail {
            use std::os::windows::process::CommandExt;
            command.raw_arg(tail);
        }
        command.env_clear();
        command.envs(exec.env.iter());
        command.current_dir(&exec.cwd);
        command
    }

    fn finish(&self, _keep: bool) {}
}

/// On Windows `bash` must mean Git Bash, as it does on GitHub's runners.
/// The `bash.exe` in System32 is the WSL launcher and runs a different OS.
fn git_bash() -> Option<String> {
    let git = util::which("git")?;
    // <root>/cmd/git.exe or <root>/bin/git.exe or <root>/mingw64/bin/git.exe
    let mut dir = git.parent();
    for _ in 0..3 {
        let current = dir?;
        for candidate in
            [current.join("bin").join("bash.exe"), current.join("usr").join("bin").join("bash.exe")]
        {
            if candidate.is_file() {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
        dir = current.parent();
    }
    None
}
