//! The actions greenci implements itself.
//!
//! `checkout`, `cache` and the artifact actions talk to GitHub's servers.
//! Locally there is nothing to talk to, so they are replaced with versions
//! that do the same job against this machine: the working tree, a cache
//! folder, the run's artifact folder.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, anyhow, bail};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use globset::GlobBuilder;
use indexmap::IndexMap;
use serde_json::{Map, Value, json};

use super::job::{Checkout, Completed, JobRunner, PostAction, PostKind};
use crate::action::ActionRef;
use crate::backend::Exec;
use crate::glob;
use crate::util::{self, Os};
use crate::workflow::Step;

struct Inputs<'a>(&'a IndexMap<String, String>);

impl Inputs<'_> {
    fn get(&self, name: &str) -> Option<String> {
        self.0
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim().to_string())
            .filter(|value| !value.is_empty())
    }

    fn flag(&self, name: &str) -> bool {
        self.get(name).is_some_and(|v| v.eq_ignore_ascii_case("true"))
    }

    fn lines(&self, name: &str) -> Vec<String> {
        self.get(name).map(|v| glob::lines(&[v])).unwrap_or_default()
    }
}

fn git(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "advice.detachedHead=false", "-c", "core.quotepath=false"])
        .args(args)
        .envs(envs.iter().copied())
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .context("could not start git")?;
    if !output.status.success() {
        bail!("git {}: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn file_url(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    if text.starts_with('/') { format!("file://{text}") } else { format!("file:///{text}") }
}

fn outputs(pairs: &[(&str, String)]) -> Map<String, Value> {
    pairs.iter().map(|(k, v)| ((*k).to_string(), Value::String(v.clone()))).collect()
}

impl JobRunner {
    /// Runs `reference` natively if it is one of the built-in actions.
    pub(super) fn run_builtin(
        &mut self,
        reference: &ActionRef,
        with: &IndexMap<String, String>,
        step: &Step,
    ) -> Result<Option<Completed>> {
        let inputs = Inputs(with);
        let done = match reference.name().to_ascii_lowercase().as_str() {
            "actions/checkout" => self.checkout(&inputs)?,
            "actions/cache" => {
                let (key, paths) = cache_inputs(&inputs)?;
                let restored = self.cache_restore(
                    &key,
                    &inputs.lines("restore-keys"),
                    &paths,
                    inputs.flag("lookup-only"),
                )?;
                let exact = restored.as_deref() == Some(key.as_str());
                if !exact {
                    if inputs.flag("fail-on-cache-miss") {
                        bail!("no cache found for key '{key}'");
                    }
                    self.posts.push(PostAction {
                        name: format!("Post {}", step.default_name()),
                        kind: PostKind::CacheSave { key: key.clone(), paths },
                        with: Value::Null,
                        state: IndexMap::new(),
                        condition: Some("success()".to_string()),
                        env: None,
                    });
                }
                cache_outputs(&key, restored)
            }
            "actions/cache/restore" => {
                let (key, paths) = cache_inputs(&inputs)?;
                let restored = self.cache_restore(
                    &key,
                    &inputs.lines("restore-keys"),
                    &paths,
                    inputs.flag("lookup-only"),
                )?;
                if restored.is_none() && inputs.flag("fail-on-cache-miss") {
                    bail!("no cache found for key '{key}'");
                }
                cache_outputs(&key, restored)
            }
            "actions/cache/save" => {
                let (key, paths) = cache_inputs(&inputs)?;
                self.cache_save(&key, &paths)?;
                Completed::ok(Map::new())
            }
            "actions/upload-artifact" => self.upload_artifact(&inputs)?,
            "actions/download-artifact" => self.download_artifact(&inputs)?,
            _ => return Ok(None),
        };
        Ok(Some(done))
    }

    // ---- checkout -------------------------------------------------------------

    fn checkout(&mut self, inputs: &Inputs) -> Result<Completed> {
        let path = inputs.get("path").unwrap_or_default();
        let target = self.workspace().join(&path);
        let git_ref = inputs.get("ref");
        let depth: u32 = inputs.get("fetch-depth").and_then(|d| d.parse().ok()).unwrap_or(1);
        let own = inputs.get("repository").is_none_or(|r| r.eq_ignore_ascii_case(&self.repo().repository));

        let commit = if own {
            let commit = self.sync_local(&target, git_ref.as_deref(), depth)?;
            self.checkouts.retain(|c| c.path != path);
            self.checkouts.push(Checkout { path, git_ref: git_ref.clone(), depth });
            commit
        } else {
            let repository = inputs.get("repository").unwrap_or_default();
            self.clone_remote(&target, &repository, git_ref.as_deref(), depth, inputs.get("token"))?
        };

        if let Some(mode) = inputs.get("submodules").filter(|m| m != "false") {
            let mut args = vec!["submodule", "update", "--init", "--depth", "1"];
            if mode == "recursive" {
                args.push("--recursive");
            }
            git(&target, &args, &[])?;
            self.log("submodules updated");
        }
        if !self.on_host() {
            // Inside the container the files belong to another user; git
            // refuses to touch them unless told the directory is safe.
            let guest = self.backend.guest_path(&target);
            let exec = Exec {
                argv: vec![
                    "git".into(),
                    "config".into(),
                    "--global".into(),
                    "--add".into(),
                    "safe.directory".into(),
                    guest,
                ],
                raw_tail: None,
                env: self.backend.base_env().clone(),
                cwd: self.workspace().to_path_buf(),
                interactive: false,
            };
            let _ = self
                .backend
                .command(&exec)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let reference = git_ref.unwrap_or_else(|| {
            self.ctx
                .get("github")
                .and_then(|g| g.get("ref"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        });
        Ok(Completed::ok(outputs(&[("ref", reference), ("commit", commit)])))
    }

    /// Brings every checkout of this job up to date with the working tree.
    /// Build outputs and other untracked files in the workspace stay, which
    /// is what makes a re-run from a step fast.
    pub(super) fn refresh_checkouts(&mut self) -> Result<()> {
        for checkout in self.checkouts.clone() {
            let target = self.workspace().join(&checkout.path);
            self.sync_local(&target, checkout.git_ref.as_deref(), checkout.depth)?;
        }
        Ok(())
    }

    /// Makes `target` a checkout of this repository as it is right now:
    /// `HEAD`, plus every uncommitted change that is not ignored.
    fn sync_local(&mut self, target: &Path, git_ref: Option<&str>, depth: u32) -> Result<String> {
        let repo = self.repo().clone();
        fs::create_dir_all(target)?;
        if !repo.is_git {
            let mut copied = 0;
            for entry in
                walkdir::WalkDir::new(&repo.root).into_iter().filter_entry(|e| e.file_name() != ".git")
            {
                let entry = entry?;
                let relative = entry.path().strip_prefix(&repo.root)?;
                if entry.file_type().is_dir() {
                    fs::create_dir_all(target.join(relative))?;
                } else if entry.file_type().is_file() {
                    fs::copy(entry.path(), target.join(relative))?;
                    copied += 1;
                }
            }
            self.log(&format!("copied {copied} files (this folder is not a git repository)"));
            return Ok(String::new());
        }

        let has_head = repo.sha.chars().any(|c| c != '0');
        let snapshot_ref = format!("refs/greenci/{}-{}", self.shared.run_id, self.spec.number);
        let snapshot = match git_ref {
            None if !self.shared.options.committed => {
                self.snapshot_working_tree(&repo.root, has_head, &snapshot_ref)?
            }
            _ => None,
        };
        if !has_head && snapshot.is_none() {
            bail!("the repository has no commits and no files to check out");
        }

        if !target.join(".git").exists() {
            git(target, &["init", "-q"], &[])?;
            git(target, &["config", "gc.auto", "0"], &[])?;
            if let Some(url) = &repo.remote_url {
                git(target, &["remote", "add", "origin", url], &[])?;
            }
        }
        if self.backend.os() == Os::Linux && cfg!(windows) {
            // A Windows git would write CRLF into files a Linux container
            // is about to execute.
            git(target, &["config", "core.autocrlf", "false"], &[])?;
        }

        let url = file_url(&repo.root);
        let depth_arg = format!("--depth={depth}");
        let mut fetch = vec!["fetch", "-q", "--no-tags", "--force"];
        if depth > 0 {
            fetch.push(&depth_arg);
        }
        fetch.push(&url);
        let head_spec = format!("+{}:refs/greenci/head", git_ref.unwrap_or("HEAD"));
        let snapshot_spec = format!("+{snapshot_ref}:refs/greenci/snapshot");
        if has_head || git_ref.is_some() {
            fetch.push(&head_spec);
        }
        if snapshot.is_some() {
            fetch.push(&snapshot_spec);
        }
        let fetched = git(target, &fetch, &[]);
        if snapshot.is_some() {
            let _ = git(&repo.root, &["update-ref", "-d", &snapshot_ref], &[]);
        }
        fetched?;

        let base = if has_head || git_ref.is_some() { "refs/greenci/head" } else { "refs/greenci/snapshot" };
        match (&repo.branch, git_ref) {
            (Some(branch), None) if has_head => {
                git(target, &["checkout", "-q", "--force", "-B", branch, base], &[])?;
                let _ = git(target, &["update-ref", &format!("refs/remotes/origin/{branch}"), base], &[]);
            }
            _ => {
                git(target, &["checkout", "-q", "--force", "--detach", base], &[])?;
            }
        }

        // Files the last sync added that are not in the tree any more.
        let added_list = target.join(".git").join("greenci-added");
        let before: Vec<String> =
            fs::read_to_string(&added_list).unwrap_or_default().lines().map(str::to_string).collect();
        let mut now = Vec::new();
        let mut changed = 0;
        if snapshot.is_some() && has_head {
            git(target, &["restore", "--source=refs/greenci/snapshot", "--worktree", "--", "."], &[])?;
            now = git(
                target,
                &["diff", "--name-only", "--diff-filter=A", "refs/greenci/head", "refs/greenci/snapshot"],
                &[],
            )?
            .lines()
            .map(str::to_string)
            .collect();
            changed =
                git(target, &["diff", "--name-only", "refs/greenci/head", "refs/greenci/snapshot"], &[])?
                    .lines()
                    .count();
        }
        for stale in before.iter().filter(|f| !now.contains(f)) {
            let _ = fs::remove_file(target.join(stale));
        }
        fs::write(&added_list, now.join("\n"))?;

        let commit = git(target, &["rev-parse", "HEAD"], &[]).unwrap_or_default();
        let short: String = commit.chars().take(7).collect();
        self.log(&match changed {
            0 => format!("checked out {short}"),
            n => format!("checked out {short} with {n} uncommitted file(s) from your working tree"),
        });
        Ok(commit)
    }

    /// Records the working tree as a commit without touching the index,
    /// the branch or any file. Returns `None` when there is nothing
    /// uncommitted.
    fn snapshot_working_tree(
        &mut self,
        root: &Path,
        has_head: bool,
        snapshot_ref: &str,
    ) -> Result<Option<String>> {
        let git_dir = PathBuf::from(git(root, &["rev-parse", "--absolute-git-dir"], &[])?);
        let index =
            std::env::temp_dir().join(format!("greenci-index-{}-{}", std::process::id(), self.spec.number));
        // Starting from the real index keeps git's stat cache, so only
        // files that changed are read again.
        if git_dir.join("index").is_file() {
            fs::copy(git_dir.join("index"), &index)?;
        } else {
            let _ = fs::remove_file(&index);
        }
        let index_text = index.to_string_lossy().into_owned();
        let env = [("GIT_INDEX_FILE", index_text.as_str())];
        let result = (|| -> Result<Option<String>> {
            git(root, &["add", "-A"], &env)?;
            let tree = git(root, &["write-tree"], &env)?;
            if has_head
                && git(root, &["rev-parse", "-q", "--verify", "HEAD^{tree}"], &[]).ok().as_deref()
                    == Some(tree.as_str())
            {
                return Ok(None);
            }
            let identity = [
                ("GIT_AUTHOR_NAME", "greenci"),
                ("GIT_AUTHOR_EMAIL", "greenci@localhost"),
                ("GIT_COMMITTER_NAME", "greenci"),
                ("GIT_COMMITTER_EMAIL", "greenci@localhost"),
            ];
            let mut args = vec!["commit-tree", tree.as_str(), "-m", "greenci: working tree"];
            if has_head {
                args.extend(["-p", "HEAD"]);
            }
            let commit = git(root, &args, &identity)?;
            git(root, &["update-ref", snapshot_ref, &commit], &[])?;
            Ok(Some(commit))
        })();
        let _ = fs::remove_file(&index);
        result
    }

    fn clone_remote(
        &mut self,
        target: &Path,
        repository: &str,
        git_ref: Option<&str>,
        depth: u32,
        token: Option<String>,
    ) -> Result<String> {
        let url = format!("{}/{repository}.git", self.repo().server_url);
        self.log(&format!("cloning {repository}"));
        fs::create_dir_all(target)?;
        if !target.join(".git").exists() {
            git(target, &["init", "-q"], &[])?;
            git(target, &["remote", "add", "origin", &url], &[])?;
        }
        let header = token.map(|t| {
            format!(
                "http.extraheader=AUTHORIZATION: basic {}",
                base64(format!("x-access-token:{t}").as_bytes())
            )
        });
        let depth_arg = format!("--depth={depth}");
        let mut args: Vec<&str> = Vec::new();
        if let Some(header) = &header {
            args.extend(["-c", header.as_str()]);
        }
        args.extend(["fetch", "-q", "--no-tags"]);
        if depth > 0 {
            args.push(&depth_arg);
        }
        args.extend(["origin", git_ref.unwrap_or("HEAD")]);
        git(target, &args, &[]).with_context(|| format!("fetching {repository}"))?;
        git(target, &["checkout", "-q", "--force", "--detach", "FETCH_HEAD"], &[])?;
        git(target, &["rev-parse", "HEAD"], &[])
    }

    // ---- cache ------------------------------------------------------------------

    fn cache_root(&self) -> PathBuf {
        self.store().cache_dir().join(self.backend.os().label())
    }

    /// Resolves cache `path:` lines to files, each with the portable name
    /// it gets inside the archive.
    fn cache_files(&mut self, paths: &[String]) -> Result<Vec<(PathBuf, String)>> {
        let home = util::home_dir();
        let workspace = self.workspace().to_path_buf();
        let usable: Vec<String> = if self.on_host() {
            paths.to_vec()
        } else {
            // Only the workspace is shared with the container.
            let (inside, outside): (Vec<_>, Vec<_>) = paths.iter().cloned().partition(|p| {
                !(p.trim_start_matches('!').starts_with('~') || p.trim_start_matches('!').starts_with('/'))
            });
            if !outside.is_empty() {
                self.log(&format!(
                    "not cached (outside the workspace of a container job): {}",
                    outside.join(", ")
                ));
            }
            inside
        };
        let mut files = Vec::new();
        for file in glob::expand(&workspace, &usable)? {
            let name = if let Ok(relative) = file.strip_prefix(&workspace) {
                format!("w/{}", relative.to_string_lossy().replace('\\', "/"))
            } else if let Ok(relative) = file.strip_prefix(&home) {
                format!("h/{}", relative.to_string_lossy().replace('\\', "/"))
            } else {
                continue;
            };
            files.push((file, name));
        }
        Ok(files)
    }

    fn cache_entries(&self) -> Vec<(String, u64, PathBuf)> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(self.cache_root()).into_iter().flatten().filter_map(Result::ok) {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "json")
                && let Ok(meta) = fs::read_to_string(&path)
                    .map_err(drop)
                    .and_then(|t| serde_json::from_str::<Value>(&t).map_err(drop))
                && let (Some(key), Some(created)) = (meta["key"].as_str(), meta["created"].as_u64())
            {
                entries.push((key.to_string(), created, path.with_extension("tgz")));
            }
        }
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.1));
        entries
    }

    /// Restores the best matching cache. Returns the key that matched.
    fn cache_restore(
        &mut self,
        key: &str,
        restore_keys: &[String],
        paths: &[String],
        lookup_only: bool,
    ) -> Result<Option<String>> {
        let entries = self.cache_entries();
        let found = entries.iter().find(|(k, _, _)| k == key).or_else(|| {
            restore_keys
                .iter()
                .find_map(|prefix| entries.iter().find(|(k, _, _)| k.starts_with(prefix.as_str())))
        });
        let Some((matched, _, archive)) = found else {
            self.log(&format!("cache not found for key '{key}'"));
            return Ok(None);
        };
        if lookup_only {
            self.log(&format!("cache exists for key '{matched}' (lookup only)"));
            return Ok(Some(matched.clone()));
        }
        let _ = paths;
        let home = util::home_dir();
        let workspace = self.workspace().to_path_buf();
        let mut tar = tar::Archive::new(GzDecoder::new(File::open(archive)?));
        let mut restored = 0;
        for entry in tar.entries()? {
            let mut entry = entry?;
            let name = entry.path()?.to_string_lossy().replace('\\', "/");
            let target = match name.split_once('/') {
                Some(("w", rest)) => workspace.join(rest),
                Some(("h", rest)) => home.join(rest),
                _ => continue,
            };
            if name.split('/').any(|part| part == "..") {
                continue;
            }
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            if entry.unpack(&target).is_ok() {
                restored += 1;
            }
        }
        self.log(&format!("cache restored from key '{matched}' ({restored} files)"));
        Ok(Some(matched.clone()))
    }

    pub(super) fn cache_save(&mut self, key: &str, paths: &[String]) -> Result<()> {
        if self.cache_entries().iter().any(|(k, _, _)| k == key) {
            self.log(&format!("cache already exists for key '{key}', not saving"));
            return Ok(());
        }
        let files = self.cache_files(paths)?;
        if files.is_empty() {
            self.log("nothing to cache: the paths do not exist");
            return Ok(());
        }
        let root = self.cache_root();
        fs::create_dir_all(&root)?;
        let base = root.join(util::short_hash(key));
        let staging = base.with_extension(format!("tmp{}", std::process::id()));
        let mut builder = tar::Builder::new(GzEncoder::new(File::create(&staging)?, Compression::fast()));
        builder.follow_symlinks(false);
        for (file, name) in &files {
            builder
                .append_path_with_name(file, name)
                .with_context(|| format!("archiving {}", file.display()))?;
        }
        builder.into_inner()?.finish()?;
        fs::rename(&staging, base.with_extension("tgz"))?;
        util::write_atomic(
            &base.with_extension("json"),
            json!({"key": key, "created": util::now_ms()}).to_string().as_bytes(),
        )?;
        self.log(&format!("cache saved with key '{key}' ({} files)", files.len()));
        Ok(())
    }

    // ---- artifacts ----------------------------------------------------------------

    fn upload_artifact(&mut self, inputs: &Inputs) -> Result<Completed> {
        let name = inputs.get("name").unwrap_or_else(|| "artifact".to_string());
        if name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|']) {
            bail!("artifact name '{name}' contains characters that are not allowed");
        }
        let patterns = inputs.lines("path");
        if patterns.is_empty() {
            bail!("'path' is required");
        }
        let workspace = self.workspace().to_path_buf();
        let root = search_root(&workspace, &patterns);
        let hidden = inputs.flag("include-hidden-files");
        let files: Vec<PathBuf> = glob::expand(&workspace, &patterns)?
            .into_iter()
            .filter(|file| {
                hidden
                    || !file
                        .strip_prefix(&root)
                        .unwrap_or(file)
                        .components()
                        .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
            })
            .collect();
        if files.is_empty() {
            let message = format!("no files were found with the provided path: {}", patterns.join(", "));
            match inputs.get("if-no-files-found").as_deref() {
                Some("error") => bail!("{message}"),
                Some("ignore") => {}
                _ => self.log(&format!("warning: {message}")),
            }
            return Ok(Completed::ok(Map::new()));
        }

        let artifacts = self.store().artifacts_dir(&self.shared.run_id);
        let destination = artifacts.join(&name);
        let owner_file = artifacts.join(".owners").join(&name);
        if destination.exists() {
            let ours = fs::read_to_string(&owner_file).is_ok_and(|owner| owner == self.spec.key);
            if !ours && !inputs.flag("overwrite") {
                bail!("an artifact named '{name}' already exists in this run; names must be unique");
            }
            util::remove_tree(&destination)?;
        }
        for file in &files {
            let relative =
                file.strip_prefix(&root).unwrap_or_else(|_| Path::new(file.file_name().unwrap_or_default()));
            let target = destination.join(relative);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(file, &target).with_context(|| format!("copying {}", file.display()))?;
        }
        util::write_atomic(&owner_file, self.spec.key.as_bytes())?;
        self.log(&format!("artifact '{name}': {} file(s) stored in {}", files.len(), destination.display()));
        let id = u32::from_str_radix(&util::short_hash(&name), 16).unwrap_or(1);
        Ok(Completed::ok(outputs(&[
            ("artifact-id", id.to_string()),
            ("artifact-url", file_url(&destination)),
        ])))
    }

    fn download_artifact(&mut self, inputs: &Inputs) -> Result<Completed> {
        let destination = match inputs.get("path") {
            Some(path) => self.workspace().join(path.replace('~', &util::home_dir().to_string_lossy())),
            None => self.workspace().to_path_buf(),
        };
        let artifacts = self.store().artifacts_dir(&self.shared.run_id);
        let mut available: Vec<String> = fs::read_dir(&artifacts)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|e| e.path().is_dir() && e.file_name() != ".owners")
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        available.sort();

        if let Some(name) = inputs.get("name") {
            if !available.contains(&name) {
                let listing = if available.is_empty() { "none".to_string() } else { available.join(", ") };
                bail!("artifact '{name}' was not uploaded in this run (available: {listing})");
            }
            let files = util::copy_tree(&artifacts.join(&name), &destination)?;
            self.log(&format!("artifact '{name}': {files} file(s) downloaded"));
        } else {
            let pattern = inputs
                .get("pattern")
                .map(|p| GlobBuilder::new(&p).build().map(|g| g.compile_matcher()))
                .transpose()
                .map_err(|e| anyhow!("invalid 'pattern': {e}"))?;
            let merge = inputs.flag("merge-multiple");
            let mut count = 0;
            for name in available.iter().filter(|n| pattern.as_ref().is_none_or(|p| p.is_match(n.as_str()))) {
                let target = if merge { destination.clone() } else { destination.join(name) };
                util::copy_tree(&artifacts.join(name), &target)?;
                count += 1;
            }
            self.log(&format!("{count} artifact(s) downloaded"));
        }
        let guest = self.backend.guest_path(&destination);
        Ok(Completed::ok(outputs(&[("download-path", guest)])))
    }
}

fn cache_inputs(inputs: &Inputs) -> Result<(String, Vec<String>)> {
    let key = inputs.get("key").ok_or_else(|| anyhow!("'key' is required"))?;
    let paths = inputs.lines("path");
    if paths.is_empty() {
        bail!("'path' is required");
    }
    Ok((key, paths))
}

fn cache_outputs(key: &str, restored: Option<String>) -> Completed {
    let hit = match &restored {
        Some(matched) if matched == key => "true",
        Some(_) => "false",
        None => "",
    };
    Completed::ok(outputs(&[
        ("cache-hit", hit.to_string()),
        ("cache-primary-key", key.to_string()),
        ("cache-matched-key", restored.unwrap_or_default()),
    ]))
}

/// The directory uploaded files are stored relative to: the deepest
/// directory that contains every search path, as `upload-artifact` does.
fn search_root(workspace: &Path, patterns: &[String]) -> PathBuf {
    let mut roots = Vec::new();
    for pattern in patterns.iter().filter(|p| !p.starts_with('!')) {
        let normalized = pattern.replace('\\', "/");
        let literal: Vec<&str> =
            normalized.split('/').take_while(|part| !part.contains(['*', '?', '[', '{'])).collect();
        let has_wildcard = literal.len() < normalized.split('/').count();
        let base = workspace.join(literal.join("/"));
        // A marker file keeps the directory itself as the common parent.
        roots.push(if has_wildcard || base.is_dir() { base.join("_") } else { base });
    }
    glob::common_root(&roots).unwrap_or_else(|| workspace.to_path_buf())
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = u32::from(chunk[0]) << 16
            | u32::from(*chunk.get(1).unwrap_or(&0)) << 8
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(TABLE[(n >> shift & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_standard() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"x-access-token:abc"), "eC1hY2Nlc3MtdG9rZW46YWJj");
    }

    #[test]
    fn artifact_root() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        fs::create_dir_all(ws.join("dist/sub")).unwrap();
        fs::write(ws.join("dist/sub/a.txt"), "a").unwrap();
        fs::write(ws.join("top.txt"), "t").unwrap();
        assert_eq!(search_root(ws, &["dist".to_string()]), ws.join("dist"));
        assert_eq!(search_root(ws, &["dist/**/*.txt".to_string()]), ws.join("dist"));
        assert_eq!(search_root(ws, &["top.txt".to_string()]), ws.to_path_buf());
        assert_eq!(search_root(ws, &["dist/sub/a.txt".to_string(), "top.txt".to_string()]), ws.to_path_buf());
        assert_eq!(
            search_root(ws, &["dist/sub".to_string(), "!dist/**/*.tmp".to_string()]),
            ws.join("dist/sub")
        );
    }

    #[test]
    fn urls() {
        assert_eq!(file_url(Path::new("/home/u/repo")), "file:///home/u/repo");
        assert_eq!(file_url(Path::new("C:\\Users\\u\\repo")), "file:///C:/Users/u/repo");
    }
}
