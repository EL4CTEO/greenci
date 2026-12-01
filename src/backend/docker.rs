use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use indexmap::IndexMap;

use super::{Backend, Exec};
use crate::env::EnvMap;
use crate::proc;
use crate::util::{self, Os};

/// `docker`, or `podman` when that is what is installed.
pub fn docker_program() -> Option<&'static str> {
    static PROGRAM: OnceLock<Option<&'static str>> = OnceLock::new();
    *PROGRAM.get_or_init(|| {
        if let Ok(forced) = std::env::var("GREENCI_DOCKER") {
            return match forced.as_str() {
                "" | "0" | "off" | "none" => None,
                other => Some(Box::leak(other.to_string().into_boxed_str())),
            };
        }
        ["docker", "podman"].into_iter().find(|name| util::which(name).is_some())
    })
}

/// True when a container engine is installed and its daemon answers.
pub fn docker_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        docker_program().is_some_and(|program| {
            Command::new(program)
                .args(["version", "--format", "{{.Server.Version}}"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        })
    })
}

/// The address containers use to reach this machine on Linux: the
/// gateway of Docker's default bridge network.
pub fn bridge_gateway() -> Option<std::net::IpAddr> {
    if !docker_available() {
        return None;
    }
    proc::capture(docker().args([
        "network",
        "inspect",
        "bridge",
        "--format",
        "{{(index .IPAM.Config 0).Gateway}}",
    ]))
    .and_then(|text| text.trim().parse().ok())
}

fn docker() -> Command {
    let mut command = Command::new(docker_program().unwrap_or("docker"));
    command.stdin(Stdio::null());
    command
}

fn run_checked(command: &mut Command, what: &str) -> Result<String> {
    let output = command.output().with_context(|| format!("could not start docker to {what}"))?;
    if !output.status.success() {
        bail!("could not {what}: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[derive(Debug, Clone, Default)]
pub struct ServiceSpec {
    pub name: String,
    pub image: String,
    pub env: IndexMap<String, String>,
    pub ports: Vec<String>,
    pub volumes: Vec<String>,
    pub options: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct DockerSpec {
    /// Unique per job; also the prefix of its network and services.
    pub name: String,
    pub image: String,
    /// Directories on this machine and where the container sees them.
    pub mounts: Vec<(PathBuf, String)>,
    pub workdir: String,
    pub env: IndexMap<String, String>,
    pub ports: Vec<String>,
    pub volumes: Vec<String>,
    pub options: Vec<String>,
    pub services: Vec<ServiceSpec>,
}

/// A started service, for the `job.services` context.
#[derive(Debug, Clone)]
pub struct Service {
    pub name: String,
    pub id: String,
    /// Container port to the port published on this machine.
    pub ports: IndexMap<String, String>,
}

/// Starts the services of a job on their own network. Used on its own when
/// the job runs on the host, and by [`Docker::start`] otherwise.
pub fn start_services(
    prefix: &str,
    services: &[ServiceSpec],
    publish_all: bool,
) -> Result<(String, Vec<Service>)> {
    let network = format!("{prefix}-net");
    let _ = docker().args(["network", "rm", &network]).stderr(Stdio::null()).stdout(Stdio::null()).status();
    run_checked(docker().args(["network", "create", &network]), "create a network")?;
    let mut started = Vec::new();
    for service in services {
        let container = format!("{prefix}-svc-{}", util::slug(&service.name));
        let _ = docker().args(["rm", "-f", &container]).stderr(Stdio::null()).stdout(Stdio::null()).status();
        let mut command = docker();
        command.args([
            "run",
            "-d",
            "--name",
            &container,
            "--network",
            &network,
            "--network-alias",
            &service.name,
        ]);
        for (name, value) in &service.env {
            command.arg("-e").arg(format!("{name}={value}"));
        }
        for port in &service.ports {
            command.arg("-p").arg(port);
        }
        if publish_all && service.ports.is_empty() {
            command.arg("-P");
        }
        for volume in &service.volumes {
            command.arg("-v").arg(volume);
        }
        command.args(&service.options).arg(&service.image);
        let id = run_checked(&mut command, &format!("start service '{}'", service.name))?;
        wait_healthy(&container, &service.name)?;
        started.push(Service { name: service.name.clone(), id, ports: published_ports(&container) });
    }
    Ok((network, started))
}

pub fn stop_services(prefix: &str, services: &[ServiceSpec]) {
    for service in services {
        let container = format!("{prefix}-svc-{}", util::slug(&service.name));
        let _ = docker()
            .args(["rm", "-f", "-v", &container])
            .stderr(Stdio::null())
            .stdout(Stdio::null())
            .status();
    }
    let _ = docker()
        .args(["network", "rm", &format!("{prefix}-net")])
        .stderr(Stdio::null())
        .stdout(Stdio::null())
        .status();
}

/// Waits for a container that declares a health check. One without a
/// health check counts as ready as soon as it runs.
fn wait_healthy(container: &str, name: &str) -> Result<()> {
    let started = Instant::now();
    loop {
        let status = proc::capture(docker().args([
            "inspect",
            "--format",
            "{{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}",
            container,
        ]))
        .unwrap_or_default();
        match status.as_str() {
            "none" | "healthy" => return Ok(()),
            "unhealthy" => bail!("service '{name}' is unhealthy"),
            _ if started.elapsed() > Duration::from_secs(180) => {
                bail!("service '{name}' did not become healthy in 3 minutes")
            }
            _ => thread::sleep(Duration::from_secs(1)),
        }
    }
}

fn published_ports(container: &str) -> IndexMap<String, String> {
    // "5432/tcp -> 0.0.0.0:32768"
    let listing = proc::capture(docker().args(["port", container])).unwrap_or_default();
    let mut ports = IndexMap::new();
    for line in listing.lines() {
        let Some((inside, outside)) = line.split_once(" -> ") else { continue };
        let inside = inside.split('/').next().unwrap_or(inside);
        if let Some((_, port)) = outside.rsplit_once(':') {
            ports.entry(inside.to_string()).or_insert_with(|| port.to_string());
        }
    }
    ports
}

/// Splits a `container.options` string into arguments, honouring quotes.
pub fn split_options(options: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    for c in options.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => current.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                started = true;
            }
            None if c.is_whitespace() => {
                if started || !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            None => current.push(c),
        }
    }
    if started || !current.is_empty() {
        out.push(current);
    }
    out
}

/// A long-lived Linux container that steps are `docker exec`-ed into.
pub struct Docker {
    spec: DockerSpec,
    base: EnvMap,
    arch: String,
    pub network: Option<String>,
    pub services: Vec<Service>,
    pub id: String,
}

impl Docker {
    /// Starts the container, or restarts the one a failed attempt left.
    pub fn start(spec: DockerSpec) -> Result<Self> {
        let existing = proc::capture(docker().args(["inspect", "--format", "{{.Id}}", &spec.name]));
        let (network, services) = if spec.services.is_empty() {
            (None, Vec::new())
        } else if existing.is_some() {
            (Some(format!("{}-net", spec.name)), Vec::new())
        } else {
            let (network, services) = start_services(&spec.name, &spec.services, false)?;
            (Some(network), services)
        };

        let id = match existing {
            Some(id) => {
                for service in &spec.services {
                    let container = format!("{}-svc-{}", spec.name, util::slug(&service.name));
                    let _ = docker()
                        .args(["start", &container])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
                run_checked(docker().args(["start", &spec.name]), "restart the job container")?;
                id
            }
            None => {
                let mut command = docker();
                command.args(["run", "-d", "--name", &spec.name, "--workdir", &spec.workdir]);
                for (host, guest) in &spec.mounts {
                    std::fs::create_dir_all(host).ok();
                    command.arg("-v").arg(format!("{}:{guest}", host.display()));
                }
                if cfg!(unix) && Path::new("/var/run/docker.sock").exists() || cfg!(windows) {
                    command.args(["-v", "/var/run/docker.sock:/var/run/docker.sock"]);
                }
                if let Some(network) = &network {
                    command.args(["--network", network]);
                }
                for (name, value) in &spec.env {
                    command.arg("-e").arg(format!("{name}={value}"));
                }
                for port in &spec.ports {
                    command.arg("-p").arg(port);
                }
                for volume in &spec.volumes {
                    command.arg("-v").arg(volume);
                }
                command.args(&spec.options);
                command.args(["--entrypoint", "tail", &spec.image, "-f", "/dev/null"]);
                run_checked(&mut command, &format!("start a container from '{}'", spec.image))?
            }
        };

        let mut base = EnvMap::new(Os::Linux);
        let listing =
            run_checked(docker().args(["exec", &spec.name, "env"]), "read the container environment")?;
        for line in listing.lines() {
            if let Some((name, value)) = line.split_once('=') {
                base.set(name, value);
            }
        }
        let machine = proc::capture(docker().args(["exec", &spec.name, "uname", "-m"])).unwrap_or_default();
        let arch = match machine.as_str() {
            "aarch64" | "arm64" => "ARM64",
            "armv7l" => "ARM",
            "i686" | "i386" => "X86",
            _ => "X64",
        }
        .to_string();
        Ok(Self { spec, base, arch, network, services, id })
    }

    pub fn name(&self) -> &str {
        &self.spec.name
    }
}

impl Backend for Docker {
    fn os(&self) -> Os {
        Os::Linux
    }

    fn arch(&self) -> String {
        self.arch.clone()
    }

    fn describe(&self) -> String {
        format!("docker {}", self.spec.image)
    }

    fn base_env(&self) -> &EnvMap {
        &self.base
    }

    fn guest_path(&self, host: &Path) -> String {
        for (mount, guest) in &self.spec.mounts {
            if let Ok(relative) = host.strip_prefix(mount) {
                let relative = relative.to_string_lossy().replace('\\', "/");
                return if relative.is_empty() { guest.clone() } else { format!("{guest}/{relative}") };
            }
        }
        host.to_string_lossy().replace('\\', "/")
    }

    fn find_program(&self, name: &str, _env: &EnvMap) -> Option<String> {
        proc::capture(docker().args(["exec", &self.spec.name, "sh", "-c", &format!("command -v {name}")]))
            .filter(|path| !path.is_empty())
    }

    fn command(&self, exec: &Exec) -> Command {
        let mut command = Command::new(docker_program().unwrap_or("docker"));
        command.arg("exec").arg(if exec.interactive { "-it" } else { "-i" });
        command.arg("--workdir").arg(self.guest_path(&exec.cwd));
        for (name, value) in exec.env.iter() {
            // Pass the name only and put the value in docker's own
            // environment: values with newlines survive that way.
            if !name.is_empty() && !name.contains('=') {
                command.arg("-e").arg(name);
                command.env(name, value);
            }
        }
        command.arg(&self.spec.name);
        command.args(&exec.argv);
        command
    }

    fn finish(&self, keep: bool) {
        let quiet = |command: &mut Command| {
            let _ = command.stdout(Stdio::null()).stderr(Stdio::null()).status();
        };
        if keep {
            quiet(docker().args(["stop", "-t", "1", &self.spec.name]));
            for service in &self.spec.services {
                let container = format!("{}-svc-{}", self.spec.name, util::slug(&service.name));
                quiet(docker().args(["stop", "-t", "1", &container]));
            }
        } else {
            quiet(docker().args(["rm", "-f", "-v", &self.spec.name]));
            stop_services(&self.spec.name, &self.spec.services);
        }
    }
}

/// Removes every container and network a run left behind.
pub fn remove_run(prefix: &str) {
    if !docker_available() {
        return;
    }
    let filter = format!("name=^{prefix}");
    if let Some(names) = proc::capture(docker().args(["ps", "-aq", "--filter", &filter])) {
        let ids: Vec<&str> = names.split_whitespace().collect();
        if !ids.is_empty() {
            let _ = docker()
                .args(["rm", "-f", "-v"])
                .args(&ids)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
    if let Some(names) = proc::capture(docker().args(["network", "ls", "-q", "--filter", &filter])) {
        for id in names.split_whitespace() {
            let _ = docker().args(["network", "rm", id]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options() {
        assert_eq!(
            split_options("--health-cmd \"pg_isready -U x\" --health-interval 10s --cpus=2 ''"),
            ["--health-cmd", "pg_isready -U x", "--health-interval", "10s", "--cpus=2", ""]
        );
        assert!(split_options("   ").is_empty());
    }
}
