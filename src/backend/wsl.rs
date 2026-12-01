//! Linux jobs on Windows without Docker: steps run inside a WSL
//! distribution, with the workspace shared through `/mnt/c`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Result, bail};

use super::{Backend, Exec};
use crate::env::EnvMap;
use crate::proc;
use crate::util::Os;

fn wsl() -> Command {
    let mut command = Command::new("wsl.exe");
    // Without this wsl.exe prints UTF-16.
    command.env("WSL_UTF8", "1").stdin(Stdio::null());
    command
}

fn capture(command: &mut Command) -> Option<String> {
    // Older builds ignore WSL_UTF8; dropping NULs reads their UTF-16 too.
    proc::capture(command).map(|text| text.replace('\0', "").trim().to_string())
}

/// The WSL distributions that can run a job. Docker Desktop's own
/// distributions are not general-purpose and are left out.
pub fn distros() -> &'static [String] {
    static DISTROS: OnceLock<Vec<String>> = OnceLock::new();
    DISTROS.get_or_init(|| {
        if !cfg!(windows) {
            return Vec::new();
        }
        capture(wsl().args(["--list", "--quiet"]))
            .unwrap_or_default()
            .lines()
            .map(|line| line.trim().to_string())
            .filter(|name| !name.is_empty() && !name.starts_with("docker-desktop"))
            .collect()
    })
}

/// The distribution jobs run in: `GREENCI_WSL` if set (`off` disables
/// WSL), otherwise the first one `wsl --list` shows, which is the default.
pub fn default_distro() -> Option<String> {
    match std::env::var("GREENCI_WSL") {
        Ok(value) if matches!(value.as_str(), "off" | "0" | "none") => None,
        Ok(value) if !value.is_empty() => Some(value),
        _ => distros().first().cloned(),
    }
}

/// Quotes a string for `sh`: single quotes, with embedded ones escaped.
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn is_variable_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub struct Wsl {
    distro: String,
    base: EnvMap,
    arch: String,
    /// Where Windows drives are mounted, normally `/mnt/`.
    mount_root: String,
    /// A folder on this machine for the launcher scripts.
    scratch: PathBuf,
    counter: AtomicUsize,
}

impl Wsl {
    pub fn start(distro: &str, scratch: &Path) -> Result<Self> {
        let run = |args: &[&str]| capture(wsl().args(["--distribution", distro, "--exec"]).args(args));
        let Some(machine) = run(&["uname", "-m"]) else {
            bail!("the WSL distribution '{distro}' does not start");
        };
        // "/mnt/c/" for the default configuration; wsl.conf can change it.
        let mount_root = run(&["wslpath", "-u", "C:\\"])
            .and_then(|path| path.trim_end_matches('/').strip_suffix('c').map(str::to_string))
            .unwrap_or_else(|| "/mnt/".to_string());
        let mut base = EnvMap::new(Os::Linux);
        for line in run(&["env"]).unwrap_or_default().lines() {
            if let Some((name, value)) = line.split_once('=')
                && is_variable_name(name)
            {
                base.set(name, value);
            }
        }
        fs::create_dir_all(scratch)?;
        Ok(Self {
            distro: distro.to_string(),
            base,
            arch: match machine.as_str() {
                "aarch64" | "arm64" => "ARM64",
                _ => "X64",
            }
            .to_string(),
            mount_root,
            scratch: scratch.to_path_buf(),
            counter: AtomicUsize::new(0),
        })
    }

    fn translate(&self, path: &str) -> String {
        let bytes = path.as_bytes();
        if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
            let rest = path[2..].replace('\\', "/");
            format!("{}{}{}", self.mount_root, (bytes[0] as char).to_ascii_lowercase(), rest)
        } else {
            path.replace('\\', "/")
        }
    }
}

impl Backend for Wsl {
    fn os(&self) -> Os {
        Os::Linux
    }

    fn arch(&self) -> String {
        self.arch.clone()
    }

    fn describe(&self) -> String {
        format!("wsl {}", self.distro)
    }

    fn base_env(&self) -> &EnvMap {
        &self.base
    }

    fn guest_path(&self, host: &Path) -> String {
        self.translate(&host.to_string_lossy())
    }

    fn find_program(&self, name: &str, env: &EnvMap) -> Option<String> {
        let path = env.get("PATH").unwrap_or("/usr/local/bin:/usr/bin:/bin");
        let script = format!("PATH={} command -v {}", quote(path), quote(name));
        capture(wsl().args(["--distribution", &self.distro, "--exec", "sh", "-c", &script]))
            .filter(|found| !found.is_empty())
    }

    /// The environment and the arguments go through a small script, not
    /// the command line: `wsl.exe` mangles quotes and newlines.
    fn command(&self, exec: &Exec) -> Command {
        let mut script = String::from("#!/bin/sh\n");
        for (name, value) in exec.env.iter() {
            if is_variable_name(name) {
                script.push_str(&format!("export {name}={}\n", quote(value)));
            }
        }
        script.push_str(&format!("cd {} || exit 1\n", quote(&self.guest_path(&exec.cwd))));
        let argv: Vec<String> = exec.argv.iter().map(|arg| quote(arg)).collect();
        script.push_str(&format!("exec {}\n", argv.join(" ")));

        let number = self.counter.fetch_add(1, Ordering::SeqCst);
        let file = self.scratch.join(format!("launch-{}-{number}.sh", std::process::id()));
        let _ = fs::write(&file, script);

        let mut command = Command::new("wsl.exe");
        command.env("WSL_UTF8", "1");
        command.args(["--distribution", &self.distro, "--exec", "sh", &self.guest_path(&file)]);
        command
    }

    fn kill_stragglers(&self, tracking_id: &str) {
        let script = format!(
            "for p in /proc/[0-9]*; do if tr '\\0' '\\n' < $p/environ 2>/dev/null | grep -qx {}; then kill -9 \"${{p#/proc/}}\"; fi; done",
            quote(&format!("{}={tracking_id}", proc::TRACKING_VARIABLE))
        );
        let _ = wsl()
            .args(["--distribution", &self.distro, "--exec", "sh", "-c", &script])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    fn finish(&self, _keep: bool) {
        let _ = fs::remove_dir_all(&self.scratch);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake() -> Wsl {
        Wsl {
            distro: "test".into(),
            base: EnvMap::new(Os::Linux),
            arch: "X64".into(),
            mount_root: "/mnt/".into(),
            scratch: std::env::temp_dir().join("greenci-wsl-test"),
            counter: AtomicUsize::new(0),
        }
    }

    #[test]
    fn paths() {
        let wsl = fake();
        assert_eq!(wsl.translate("C:\\Users\\me\\repo"), "/mnt/c/Users/me/repo");
        assert_eq!(wsl.translate("D:/data"), "/mnt/d/data");
        assert_eq!(wsl.translate("/already/linux"), "/already/linux");
        assert_eq!(wsl.translate("relative\\x"), "relative/x");
    }

    #[test]
    fn quoting() {
        assert_eq!(quote("plain"), "'plain'");
        assert_eq!(quote("it's"), "'it'\\''s'");
        assert_eq!(quote("two\nlines $HOME"), "'two\nlines $HOME'");
        assert!(is_variable_name("GITHUB_ENV") && is_variable_name("_x1"));
        assert!(!is_variable_name("ProgramFiles(x86)") && !is_variable_name("1a") && !is_variable_name(""));
    }

    #[test]
    fn launcher_script() {
        let wsl = fake();
        fs::create_dir_all(&wsl.scratch).unwrap();
        let mut env = EnvMap::new(Os::Linux);
        env.set("GREETING", "it's\nme");
        env.set("bad name", "skipped");
        let exec = Exec {
            argv: vec!["bash".into(), "-e".into(), "/mnt/c/x y.sh".into()],
            raw_tail: None,
            env,
            cwd: PathBuf::from("C:\\work\\repo"),
            interactive: false,
        };
        let command = wsl.command(&exec);
        let args: Vec<String> = command.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(&args[..4], ["--distribution", "test", "--exec", "sh"]);
        let script_path = wsl.scratch.join(format!("launch-{}-0.sh", std::process::id()));
        let script = fs::read_to_string(script_path).unwrap();
        assert_eq!(
            script,
            "#!/bin/sh\nexport GREETING='it'\\''s\nme'\ncd '/mnt/c/work/repo' || exit 1\nexec 'bash' '-e' '/mnt/c/x y.sh'\n"
        );
        wsl.finish(false);
    }
}
