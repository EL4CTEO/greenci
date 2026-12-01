//! File patterns as Actions understands them: `**`, `!exclusions`, `~`,
//! one pattern per line, a matched directory meaning everything under it.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use globset::{GlobBuilder, GlobMatcher};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::util;

/// Forward slashes, so one pattern works on every OS.
fn unix(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn has_meta(pattern: &str) -> bool {
    pattern.contains(['*', '?', '[', '{'])
}

fn matcher(pattern: &str) -> Result<GlobMatcher> {
    Ok(GlobBuilder::new(pattern)
        .literal_separator(true)
        .case_insensitive(cfg!(windows))
        .backslash_escape(false)
        .build()
        .with_context(|| format!("invalid pattern '{pattern}'"))?
        .compile_matcher())
}

fn absolute(root: &Path, pattern: &str) -> String {
    let pattern = pattern.replace('\\', "/");
    let expanded = match pattern.strip_prefix("~/") {
        Some(rest) => format!("{}/{rest}", unix(&util::home_dir())),
        None if pattern == "~" => unix(&util::home_dir()),
        None => pattern,
    };
    let path = if Path::new(&expanded).is_absolute() {
        expanded
    } else {
        format!("{}/{}", unix(root), expanded.trim_start_matches("./"))
    };
    path.trim_end_matches('/').to_string()
}

/// Splits arguments on newlines and drops blanks and comments, the way
/// multi-line `path:` inputs are read.
pub fn lines(patterns: &[String]) -> Vec<String> {
    patterns
        .iter()
        .flat_map(|p| p.lines())
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect()
}

/// Every file selected by `patterns`, sorted. Relative patterns start at
/// `root`.
pub fn expand(root: &Path, patterns: &[String]) -> Result<Vec<PathBuf>> {
    let patterns = lines(patterns);
    let mut excludes = Vec::new();
    for pattern in patterns.iter().filter_map(|p| p.strip_prefix('!')) {
        let pattern = absolute(root, pattern);
        excludes.push(matcher(&pattern)?);
        excludes.push(matcher(&format!("{pattern}/**"))?);
    }
    let excluded = |path: &Path| {
        let text = unix(path);
        excludes.iter().any(|m| m.is_match(&text))
    };

    let mut found = BTreeSet::new();
    let add_tree = |start: &Path, found: &mut BTreeSet<PathBuf>| {
        for entry in WalkDir::new(start).into_iter().filter_map(Result::ok) {
            let kind = entry.file_type();
            if (kind.is_file() || kind.is_symlink()) && !excluded(entry.path()) {
                found.insert(entry.into_path());
            }
        }
    };

    for pattern in patterns.iter().filter(|p| !p.starts_with('!')) {
        let pattern = absolute(root, pattern);
        if !has_meta(&pattern) {
            add_tree(Path::new(&pattern), &mut found);
            continue;
        }
        // Only walk below the part of the pattern that has no wildcard.
        let literal: Vec<&str> = pattern.split('/').take_while(|part| !has_meta(part)).collect();
        let base = PathBuf::from(format!("{}/", literal.join("/")));
        let matches = matcher(&pattern)?;
        let mut walker = WalkDir::new(&base).into_iter();
        while let Some(entry) = walker.next() {
            let Ok(entry) = entry else { continue };
            if !matches.is_match(unix(entry.path()).trim_end_matches('/')) {
                continue;
            }
            if entry.file_type().is_dir() {
                add_tree(entry.path(), &mut found);
                walker.skip_current_dir();
            } else if (entry.file_type().is_file() || entry.file_type().is_symlink())
                && !excluded(entry.path())
            {
                found.insert(entry.into_path());
            }
        }
    }
    Ok(found.into_iter().collect())
}

/// The longest directory every path shares. Artifacts are stored relative
/// to it, as `upload-artifact` does.
pub fn common_root(paths: &[PathBuf]) -> Option<PathBuf> {
    let mut root = paths.first()?.parent()?.to_path_buf();
    for path in &paths[1..] {
        while !path.starts_with(&root) {
            root = root.parent()?.to_path_buf();
        }
    }
    Some(root)
}

/// `hashFiles()`: SHA-256 over the SHA-256 of every matching file, in
/// path order. No match gives an empty string.
pub fn hash_files(root: &Path, patterns: &[String]) -> Result<String> {
    let files = expand(root, patterns)?;
    if files.is_empty() {
        return Ok(String::new());
    }
    let mut outer = Sha256::new();
    for path in files.into_iter().filter(|p| p.is_file()) {
        let mut inner = Sha256::new();
        let mut file = File::open(&path).with_context(|| format!("reading {}", path.display()))?;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            inner.update(&buffer[..read]);
        }
        outer.update(inner.finalize());
    }
    Ok(util::hex(&outer.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (path, body) in [
            ("Cargo.lock", "lock"),
            ("src/main.rs", "fn main() {}"),
            ("src/deep/mod.rs", "mod x;"),
            ("target/debug/app", "bin"),
            ("docs/a.md", "a"),
        ] {
            let full = dir.path().join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, body).unwrap();
        }
        dir
    }

    fn names(root: &Path, patterns: &[&str]) -> Vec<String> {
        let patterns: Vec<String> = patterns.iter().map(|s| s.to_string()).collect();
        expand(root, &patterns).unwrap().iter().map(|p| unix(p.strip_prefix(root).unwrap())).collect()
    }

    #[test]
    fn patterns() {
        let dir = tree();
        let root = dir.path();
        assert_eq!(names(root, &["**/*.rs"]), ["src/deep/mod.rs", "src/main.rs"]);
        assert_eq!(names(root, &["src"]), ["src/deep/mod.rs", "src/main.rs"]);
        assert_eq!(names(root, &["src/*.rs"]), ["src/main.rs"]);
        assert_eq!(names(root, &["Cargo.lock\ndocs/"]), ["Cargo.lock", "docs/a.md"]);
        assert_eq!(names(root, &["**", "!target", "!**/*.rs"]), ["Cargo.lock", "docs/a.md"]);
        assert_eq!(names(root, &["s*"]), ["src/deep/mod.rs", "src/main.rs"]);
        assert!(names(root, &["missing/**"]).is_empty());
    }

    #[test]
    fn hashing_is_stable_and_content_sensitive() {
        let dir = tree();
        let one = hash_files(dir.path(), &["**/Cargo.lock".to_string()]).unwrap();
        assert_eq!(one.len(), 64);
        assert_eq!(one, hash_files(dir.path(), &["Cargo.lock".to_string()]).unwrap());
        fs::write(dir.path().join("Cargo.lock"), "changed").unwrap();
        assert_ne!(one, hash_files(dir.path(), &["Cargo.lock".to_string()]).unwrap());
        assert_eq!(hash_files(dir.path(), &["nope".to_string()]).unwrap(), "");
    }

    #[test]
    fn shared_root() {
        let paths = [PathBuf::from("/a/b/c.txt"), PathBuf::from("/a/b/d/e.txt")];
        assert_eq!(common_root(&paths), Some(PathBuf::from("/a/b")));
        assert_eq!(common_root(&[]), None);
    }
}
