//! The `github` context, built from the local repository instead of from
//! GitHub's servers.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Map, Value, json};

use crate::proc;

#[derive(Debug, Clone)]
pub struct RepoInfo {
    pub root: PathBuf,
    /// Folder name; also the name of the workspace directory.
    pub name: String,
    pub is_git: bool,
    pub sha: String,
    pub branch: Option<String>,
    pub owner: String,
    /// `owner/name`
    pub repository: String,
    pub server_url: String,
    pub remote_url: Option<String>,
    pub default_branch: String,
    pub head_message: String,
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    proc::capture(Command::new("git").arg("-C").arg(root).args(args)).filter(|s| !s.is_empty())
}

/// `https://github.com/o/r.git` and `git@github.com:o/r.git` both give
/// `("https://github.com", "o", "r")`.
pub fn parse_remote(url: &str) -> Option<(String, String, String)> {
    let trimmed = url.trim().trim_end_matches('/').trim_end_matches(".git");
    let (host, path) = if let Some(rest) = trimmed.strip_prefix("git@") {
        rest.split_once(':')?
    } else {
        let rest = trimmed.split_once("://")?.1;
        let rest = rest.rsplit_once('@').map_or(rest, |(_, host)| host);
        rest.split_once('/')?
    };
    let mut parts = path.rsplitn(2, '/');
    let repo = parts.next()?;
    let owner = parts.next()?.rsplit('/').next()?;
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    let host = host.split(':').next().unwrap_or(host);
    Some((format!("https://{host}"), owner.to_string(), repo.to_string()))
}

impl RepoInfo {
    /// Reads what it can from git. A folder that is not a repository still
    /// works: it gets placeholder values.
    pub fn discover(dir: &Path) -> Self {
        let toplevel = git(dir, &["rev-parse", "--show-toplevel"]).map(PathBuf::from);
        let is_git = toplevel.is_some();
        let root = toplevel.unwrap_or_else(|| dir.to_path_buf());
        let root = std::fs::canonicalize(&root).map(strip_verbatim).unwrap_or(root);
        let name = root.file_name().map_or_else(|| "repo".to_string(), |n| n.to_string_lossy().into_owned());
        let remote_url = git(&root, &["remote", "get-url", "origin"]);
        let (server_url, owner, repo) = remote_url
            .as_deref()
            .and_then(parse_remote)
            .unwrap_or_else(|| ("https://github.com".to_string(), "local".to_string(), name.clone()));
        let default_branch = git(&root, &["symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"])
            .and_then(|s| s.strip_prefix("origin/").map(str::to_string))
            .unwrap_or_else(|| "main".to_string());
        Self {
            sha: git(&root, &["rev-parse", "--verify", "-q", "HEAD"]).unwrap_or_else(|| "0".repeat(40)),
            branch: git(&root, &["symbolic-ref", "--short", "-q", "HEAD"]),
            head_message: git(&root, &["log", "-1", "--format=%B"]).unwrap_or_default(),
            repository: format!("{owner}/{repo}"),
            root,
            name,
            is_git,
            owner,
            server_url,
            remote_url,
            default_branch,
        }
    }
}

/// Windows canonical paths start with `\\?`, which many tools reject.
fn strip_verbatim(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC") => PathBuf::from(rest),
        _ => path,
    }
}

/// The pieces of a run the `github` context needs besides the repository.
#[derive(Debug, Clone)]
pub struct RunMeta {
    pub run_id: u64,
    pub attempt: u32,
    pub workflow: String,
    pub workflow_file: String,
    pub event: String,
    pub actor: String,
    pub token: String,
    /// Overrides `github.ref`, e.g. `refs/tags/v1.0.0` to rehearse a release.
    pub git_ref: Option<String>,
}

fn refs(repo: &RepoInfo, meta: &RunMeta) -> (String, String, String) {
    let branch = repo.branch.clone().unwrap_or_else(|| repo.default_branch.clone());
    match (&meta.git_ref, meta.event.as_str()) {
        (Some(explicit), _) => (explicit.clone(), String::new(), String::new()),
        (None, "pull_request" | "pull_request_target") => {
            ("refs/pull/1/merge".to_string(), branch, repo.default_branch.clone())
        }
        (None, _) => (format!("refs/heads/{branch}"), String::new(), String::new()),
    }
}

/// A payload shaped like the real one for the common events. Anything
/// more specific comes from `--event-file`.
pub fn event_payload(repo: &RepoInfo, meta: &RunMeta, inputs: &Map<String, Value>) -> Value {
    let (git_ref, head_ref, base_ref) = refs(repo, meta);
    let repository = json!({
        "name": repo.repository.rsplit('/').next().unwrap_or(&repo.name),
        "full_name": repo.repository,
        "owner": {"login": repo.owner, "name": repo.owner},
        "default_branch": repo.default_branch,
        "html_url": format!("{}/{}", repo.server_url, repo.repository),
        "clone_url": format!("{}/{}.git", repo.server_url, repo.repository),
        "private": false,
    });
    let sender = json!({"login": meta.actor});
    match meta.event.as_str() {
        "push" => json!({
            "ref": git_ref,
            "before": "0".repeat(40),
            "after": repo.sha,
            "created": false,
            "deleted": false,
            "forced": false,
            "head_commit": {"id": repo.sha, "message": repo.head_message},
            "commits": [{"id": repo.sha, "message": repo.head_message}],
            "pusher": {"name": meta.actor},
            "repository": repository,
            "sender": sender,
        }),
        "pull_request" | "pull_request_target" => json!({
            "action": "synchronize",
            "number": 1,
            "pull_request": {
                "number": 1,
                "title": repo.head_message.lines().next().unwrap_or(""),
                "body": "",
                "draft": false,
                "state": "open",
                "merged": false,
                "labels": [],
                "user": {"login": meta.actor},
                "head": {"ref": head_ref, "sha": repo.sha, "repo": repository},
                "base": {"ref": base_ref, "sha": repo.sha, "repo": repository},
            },
            "repository": repository,
            "sender": sender,
        }),
        "workflow_dispatch" => json!({
            "inputs": inputs,
            "ref": git_ref,
            "repository": repository,
            "sender": sender,
            "workflow": meta.workflow_file,
        }),
        "release" => json!({
            "action": "published",
            "release": {"tag_name": git_ref.rsplit('/').next().unwrap_or(""), "draft": false, "prerelease": false},
            "repository": repository,
            "sender": sender,
        }),
        "schedule" => json!({"schedule": "", "repository": repository}),
        _ => json!({"repository": repository, "sender": sender}),
    }
}

/// The run-wide part of the `github` context. Each job adds its own
/// `job`, `workspace`, `event_path` and `action` fields.
pub fn github_context(repo: &RepoInfo, meta: &RunMeta, payload: &Value) -> Map<String, Value> {
    let (git_ref, head_ref, base_ref) = refs(repo, meta);
    let (ref_type, ref_name) = if let Some(tag) = git_ref.strip_prefix("refs/tags/") {
        ("tag", tag.to_string())
    } else if let Some(branch) = git_ref.strip_prefix("refs/heads/") {
        ("branch", branch.to_string())
    } else {
        ("branch", git_ref.strip_prefix("refs/pull/").unwrap_or(&git_ref).to_string())
    };
    let api = if repo.server_url == "https://github.com" {
        ("https://api.github.com".to_string(), "https://api.github.com/graphql".to_string())
    } else {
        (format!("{}/api/v3", repo.server_url), format!("{}/api/graphql", repo.server_url))
    };
    let value = json!({
        "token": meta.token,
        "job": "",
        "ref": git_ref,
        "sha": repo.sha,
        "repository": repo.repository,
        "repository_owner": repo.owner,
        "repositoryUrl": format!("git://github.com/{}.git", repo.repository),
        "run_id": meta.run_id.to_string(),
        "run_number": "1",
        "retention_days": "90",
        "run_attempt": meta.attempt.to_string(),
        "actor": meta.actor,
        "triggering_actor": meta.actor,
        "workflow": meta.workflow,
        "workflow_ref": format!("{}/{}@{}", repo.repository, meta.workflow_file, git_ref),
        "head_ref": head_ref,
        "base_ref": base_ref,
        "event_name": meta.event,
        "event": payload,
        "server_url": repo.server_url,
        "api_url": api.0,
        "graphql_url": api.1,
        "ref_name": ref_name,
        "ref_protected": false,
        "ref_type": ref_type,
        "workspace": "",
        "action": "",
        "event_path": "",
    });
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remotes() {
        let expected = Some(("https://github.com".to_string(), "octo".to_string(), "repo".to_string()));
        assert_eq!(parse_remote("https://github.com/octo/repo.git"), expected);
        assert_eq!(parse_remote("https://github.com/octo/repo"), expected);
        assert_eq!(parse_remote("git@github.com:octo/repo.git"), expected);
        assert_eq!(parse_remote("ssh://git@github.com/octo/repo.git"), expected);
        assert_eq!(parse_remote("https://user:token@github.com/octo/repo/"), expected);
        assert_eq!(
            parse_remote("https://ghe.corp.com:8443/team/octo/repo").unwrap().0,
            "https://ghe.corp.com"
        );
        assert_eq!(parse_remote("/some/local/path"), None);
    }

    fn repo() -> RepoInfo {
        RepoInfo {
            root: PathBuf::from("."),
            name: "repo".into(),
            is_git: true,
            sha: "a".repeat(40),
            branch: Some("feature".into()),
            owner: "octo".into(),
            repository: "octo/repo".into(),
            server_url: "https://github.com".into(),
            remote_url: None,
            default_branch: "main".into(),
            head_message: "fix: thing\n\nbody".into(),
        }
    }

    fn meta(event: &str, git_ref: Option<&str>) -> RunMeta {
        RunMeta {
            run_id: 42,
            attempt: 1,
            workflow: "CI".into(),
            workflow_file: ".github/workflows/ci.yml".into(),
            event: event.into(),
            actor: "octo".into(),
            token: String::new(),
            git_ref: git_ref.map(str::to_string),
        }
    }

    #[test]
    fn push_context() {
        let (repo, meta) = (repo(), meta("push", None));
        let payload = event_payload(&repo, &meta, &Map::new());
        let github = github_context(&repo, &meta, &payload);
        assert_eq!(github["ref"], "refs/heads/feature");
        assert_eq!(github["ref_name"], "feature");
        assert_eq!(github["ref_type"], "branch");
        assert_eq!(github["event"]["head_commit"]["id"], "a".repeat(40));
        assert_eq!(github["run_id"], "42");
        assert_eq!(github["api_url"], "https://api.github.com");
    }

    #[test]
    fn pull_request_and_tag_contexts() {
        let (repo, pr) = (repo(), meta("pull_request", None));
        let payload = event_payload(&repo, &pr, &Map::new());
        let github = github_context(&repo, &pr, &payload);
        assert_eq!(github["ref"], "refs/pull/1/merge");
        assert_eq!(github["head_ref"], "feature");
        assert_eq!(github["base_ref"], "main");
        assert_eq!(github["event"]["pull_request"]["head"]["ref"], "feature");
        assert_eq!(github["event"]["pull_request"]["title"], "fix: thing");

        let tag = meta("push", Some("refs/tags/v1.2.3"));
        let github = github_context(&repo, &tag, &event_payload(&repo, &tag, &Map::new()));
        assert_eq!(github["ref_type"], "tag");
        assert_eq!(github["ref_name"], "v1.2.3");
    }
}
