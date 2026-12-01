//! Actions: what `uses:` refers to, how it is fetched and what its
//! `action.yml` says.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow, bail};
use indexmap::IndexMap;
use serde_json::Value;

use crate::expr;
use crate::util;
use crate::workflow::{self, Step};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionRef {
    /// `./path`, relative to the workspace.
    Local { path: String },
    /// `docker://image`
    Docker { image: String },
    /// `owner/repo[/path]@ref`
    Remote { owner: String, repo: String, path: String, git_ref: String },
}

impl ActionRef {
    pub fn parse(uses: &str) -> Result<Self, String> {
        let uses = uses.trim();
        if let Some(image) = uses.strip_prefix("docker://") {
            return Ok(ActionRef::Docker { image: image.to_string() });
        }
        if uses.starts_with("./") || uses.starts_with(".\\") || uses == "." {
            return Ok(ActionRef::Local { path: uses.to_string() });
        }
        let invalid = || format!("'uses: {uses}' is not 'owner/repo@ref', './path' or 'docker://image'");
        let (name, git_ref) = uses.rsplit_once('@').ok_or_else(invalid)?;
        let mut parts = name.splitn(3, '/');
        let (Some(owner), Some(repo)) = (parts.next(), parts.next()) else {
            return Err(invalid());
        };
        if owner.is_empty() || repo.is_empty() || git_ref.is_empty() {
            return Err(invalid());
        }
        Ok(ActionRef::Remote {
            owner: owner.to_string(),
            repo: repo.to_string(),
            path: parts.next().unwrap_or("").trim_matches('/').to_string(),
            git_ref: git_ref.to_string(),
        })
    }

    /// `actions/cache/restore` for `actions/cache/restore@v4`.
    pub fn name(&self) -> String {
        match self {
            ActionRef::Remote { owner, repo, path, .. } if path.is_empty() => format!("{owner}/{repo}"),
            ActionRef::Remote { owner, repo, path, .. } => format!("{owner}/{repo}/{path}"),
            ActionRef::Local { path } => path.clone(),
            ActionRef::Docker { image } => format!("docker://{image}"),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Input {
    pub default: Option<String>,
    pub required: bool,
}

#[derive(Debug, Clone)]
pub enum Runs {
    Composite {
        steps: Vec<Step>,
    },
    Node {
        main: String,
        pre: Option<String>,
        post: Option<String>,
        post_if: Option<String>,
    },
    Docker {
        image: String,
        entrypoint: Option<String>,
        args: Vec<String>,
        env: Value,
        post_entrypoint: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct Metadata {
    pub file: PathBuf,
    pub name: String,
    pub inputs: IndexMap<String, Input>,
    /// Output name to its `value:` template (composite actions only).
    pub outputs: IndexMap<String, Option<String>>,
    pub runs: Runs,
}

fn text(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        other => Some(expr::to_display(other)),
    }
}

/// Reads `action.yml` (or `action.yaml`) in `dir`. A directory with only a
/// `Dockerfile` is a Docker action with no inputs.
pub fn load_metadata(dir: &Path) -> Result<Metadata> {
    let file = ["action.yml", "action.yaml"].iter().map(|n| dir.join(n)).find(|p| p.is_file());
    let Some(file) = file else {
        if dir.join("Dockerfile").is_file() {
            return Ok(Metadata {
                file: dir.join("Dockerfile"),
                name: String::new(),
                inputs: IndexMap::new(),
                outputs: IndexMap::new(),
                runs: Runs::Docker {
                    image: "Dockerfile".into(),
                    entrypoint: None,
                    args: Vec::new(),
                    env: Value::Null,
                    post_entrypoint: None,
                },
            });
        }
        bail!("no action.yml in {}", dir.display());
    };
    let root = workflow::load_yaml(&file).map_err(|d| anyhow!("{d}"))?;
    let mut inputs = IndexMap::new();
    if let Some(map) = root.get("inputs").and_then(Value::as_object) {
        for (name, definition) in map {
            inputs.insert(
                name.clone(),
                Input {
                    default: definition.get("default").and_then(text),
                    required: definition.get("required").is_some_and(expr::is_truthy),
                },
            );
        }
    }
    let mut outputs = IndexMap::new();
    if let Some(map) = root.get("outputs").and_then(Value::as_object) {
        for (name, definition) in map {
            outputs.insert(name.clone(), definition.get("value").and_then(text));
        }
    }
    let runs = root.get("runs").ok_or_else(|| anyhow!("{}: no 'runs:'", file.display()))?;
    let get = |key: &str| runs.get(key).and_then(text);
    let using = get("using").ok_or_else(|| anyhow!("{}: no 'runs.using'", file.display()))?;
    let runs = match using.to_ascii_lowercase().as_str() {
        "composite" => {
            Runs::Composite { steps: workflow::parse_action_steps(&file).map_err(|d| anyhow!("{d}"))? }
        }
        "docker" => Runs::Docker {
            image: get("image").ok_or_else(|| anyhow!("{}: no 'runs.image'", file.display()))?,
            entrypoint: get("entrypoint"),
            args: runs
                .get("args")
                .and_then(Value::as_array)
                .map(|items| items.iter().map(expr::to_display).collect())
                .unwrap_or_default(),
            env: runs.get("env").cloned().unwrap_or(Value::Null),
            post_entrypoint: get("post-entrypoint"),
        },
        node if node.starts_with("node") => Runs::Node {
            main: get("main").ok_or_else(|| anyhow!("{}: no 'runs.main'", file.display()))?,
            pre: get("pre"),
            post: get("post"),
            post_if: get("post-if"),
        },
        other => bail!("{}: 'runs.using: {other}' is not supported", file.display()),
    };
    Ok(Metadata { name: root.get("name").and_then(text).unwrap_or_default(), file, inputs, outputs, runs })
}

/// One fetch at a time: two jobs asking for the same action must not
/// write the same directory together.
static FETCH: Mutex<()> = Mutex::new(());

/// Tags and branches can move; a copy older than this is fetched again.
const REFRESH_AFTER_MS: u64 = 24 * 60 * 60 * 1000;

fn git(args: &[&str], cwd: Option<&Path>) -> Result<()> {
    let mut command = Command::new("git");
    if let Some(cwd) = cwd {
        command.arg("-C").arg(cwd);
    }
    let output = command
        .args(["-c", "advice.detachedHead=false", "-c", "core.autocrlf=false"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .context("could not start git")?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

/// Where repositories of actions are cloned from. `GREENCI_ACTIONS_URL`
/// replaces it, for mirrors and for tests.
fn actions_base() -> String {
    std::env::var("GREENCI_ACTIONS_URL")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "https://github.com".to_string())
}

/// Makes `owner/repo@ref` available locally and returns its directory.
/// `note` is told when a download actually happens.
pub fn fetch(
    actions_dir: &Path,
    owner: &str,
    repo: &str,
    git_ref: &str,
    offline: bool,
    note: &dyn Fn(String),
) -> Result<PathBuf> {
    let _guard = FETCH.lock().unwrap_or_else(|e| e.into_inner());
    let dir = actions_dir.join(util::slug(owner)).join(util::slug(repo)).join(safe_ref(git_ref));
    let marker = dir.join(".greenci-fetched");
    let pinned = git_ref.len() == 40 && git_ref.chars().all(|c| c.is_ascii_hexdigit());
    if let Ok(stamp) = fs::read_to_string(&marker) {
        let age = util::now_ms().saturating_sub(stamp.trim().parse().unwrap_or(0));
        if pinned || offline || age < REFRESH_AFTER_MS {
            return Ok(dir);
        }
    }
    if offline {
        bail!("{owner}/{repo}@{git_ref} is not downloaded yet and --offline is set");
    }
    note(format!("downloading {owner}/{repo}@{git_ref}"));
    let url = format!("{}/{owner}/{repo}", actions_base().trim_end_matches('/'));
    let staging = dir.with_extension(format!("tmp{}", std::process::id()));
    util::remove_tree(&staging)?;
    fs::create_dir_all(&staging)?;
    let staging_text = staging.to_string_lossy().into_owned();

    let by_name = if pinned {
        Err(anyhow!("pinned"))
    } else {
        git(&["clone", "-q", "--depth", "1", "--branch", git_ref, &url, &staging_text], None)
    };
    if by_name.is_err() {
        // A commit SHA cannot be cloned by name; fetch it directly.
        util::remove_tree(&staging)?;
        fs::create_dir_all(&staging)?;
        let fetched = git(&["init", "-q"], Some(&staging))
            .and_then(|()| git(&["fetch", "-q", "--depth", "1", &url, git_ref], Some(&staging)))
            .and_then(|()| git(&["checkout", "-q", "FETCH_HEAD"], Some(&staging)));
        if let Err(error) = fetched {
            let _ = util::remove_tree(&staging);
            if dir.join(".greenci-fetched").is_file() {
                note(format!("could not refresh {owner}/{repo}@{git_ref}, using the copy already here"));
                return Ok(dir);
            }
            bail!("could not download {owner}/{repo}@{git_ref}: {error}");
        }
    }
    let _ = util::remove_tree(&staging.join(".git"));
    fs::write(staging.join(".greenci-fetched"), util::now_ms().to_string())?;
    util::remove_tree(&dir)?;
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(&staging, &dir).with_context(|| format!("moving the action into {}", dir.display()))?;
    Ok(dir)
}

fn safe_ref(git_ref: &str) -> String {
    git_ref
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '-' })
        .collect()
}

/// The environment variable an action reads an input from.
pub fn input_env_name(input: &str) -> String {
    format!("INPUT_{}", input.replace(' ', "_").to_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references() {
        assert_eq!(
            ActionRef::parse("actions/checkout@v6").unwrap(),
            ActionRef::Remote {
                owner: "actions".into(),
                repo: "checkout".into(),
                path: String::new(),
                git_ref: "v6".into()
            }
        );
        let nested = ActionRef::parse("actions/cache/restore@v4").unwrap();
        assert_eq!(nested.name(), "actions/cache/restore");
        assert_eq!(
            ActionRef::parse("./.github/actions/x").unwrap(),
            ActionRef::Local { path: "./.github/actions/x".into() }
        );
        assert_eq!(
            ActionRef::parse("docker://alpine:3.20").unwrap(),
            ActionRef::Docker { image: "alpine:3.20".into() }
        );
        assert!(ActionRef::parse("actions/checkout").is_err());
        assert!(ActionRef::parse("checkout@v4").is_err());
        assert!(ActionRef::parse("a/b@").is_err());
    }

    #[test]
    fn metadata() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("action.yml"),
            "name: Demo\ninputs:\n  who:\n    default: world\n  count:\n    default: 3\n    required: true\n  bare:\noutputs:\n  out:\n    value: ${{ steps.s.outputs.x }}\nruns:\n  using: composite\n  steps:\n    - id: s\n      run: echo hi\n      shell: bash\n",
        )
        .unwrap();
        let meta = load_metadata(dir.path()).unwrap();
        assert_eq!(meta.name, "Demo");
        assert_eq!(meta.inputs["who"].default.as_deref(), Some("world"));
        assert_eq!(meta.inputs["count"], Input { default: Some("3".into()), required: true });
        assert_eq!(meta.inputs["bare"], Input::default());
        assert_eq!(meta.outputs["out"].as_deref(), Some("${{ steps.s.outputs.x }}"));
        assert!(matches!(meta.runs, Runs::Composite { ref steps } if steps.len() == 1));

        fs::write(
            dir.path().join("action.yml"),
            "name: N\nruns:\n  using: node24\n  main: dist/index.js\n  post: dist/post.js\n",
        )
        .unwrap();
        assert!(
            matches!(load_metadata(dir.path()).unwrap().runs, Runs::Node { ref post, .. } if post.as_deref() == Some("dist/post.js"))
        );

        fs::write(dir.path().join("action.yml"), "runs:\n  using: rocket\n").unwrap();
        assert!(load_metadata(dir.path()).is_err());
        assert!(load_metadata(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn input_names() {
        assert_eq!(input_env_name("fetch-depth"), "INPUT_FETCH-DEPTH");
        assert_eq!(input_env_name("my input"), "INPUT_MY_INPUT");
    }
}
