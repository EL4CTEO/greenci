//! Environment variables for a step.
//!
//! Windows treats `Path` and `PATH` as the same variable, Linux does not.
//! [`EnvMap`] follows the OS the step runs on, so a workflow that sets
//! `path` on Windows changes the real one instead of adding a second.

use indexmap::IndexMap;

use crate::util::Os;

#[derive(Debug, Clone)]
pub struct EnvMap {
    ignore_case: bool,
    /// Lookup key to (name as first written, value).
    vars: IndexMap<String, (String, String)>,
}

impl EnvMap {
    pub fn new(os: Os) -> Self {
        Self { ignore_case: os == Os::Windows, vars: IndexMap::new() }
    }

    pub fn from_process(os: Os) -> Self {
        let mut map = Self::new(os);
        for (name, value) in std::env::vars_os() {
            if let (Some(name), Some(value)) = (name.to_str(), value.to_str()) {
                map.set(name, value);
            }
        }
        map
    }

    fn key(&self, name: &str) -> String {
        if self.ignore_case { name.to_uppercase() } else { name.to_string() }
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.vars.get(&self.key(name)).map(|(_, value)| value.as_str())
    }

    pub fn set(&mut self, name: &str, value: &str) {
        let key = self.key(name);
        match self.vars.get_mut(&key) {
            Some(entry) => entry.1 = value.to_string(),
            None => {
                self.vars.insert(key, (name.to_string(), value.to_string()));
            }
        }
    }

    pub fn remove(&mut self, name: &str) {
        let key = self.key(name);
        self.vars.shift_remove(&key);
    }

    pub fn extend<'a>(&mut self, vars: impl IntoIterator<Item = (&'a str, &'a str)>) {
        for (name, value) in vars {
            self.set(name, value);
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.vars.values().map(|(name, value)| (name.as_str(), value.as_str()))
    }

    pub fn len(&self) -> usize {
        self.vars.len()
    }

    pub fn is_empty(&self) -> bool {
        self.vars.is_empty()
    }

    /// Puts `dirs` in front of `PATH`, first entry first.
    pub fn prepend_path(&mut self, dirs: &[String]) {
        if dirs.is_empty() {
            return;
        }
        let separator = if self.ignore_case { ";" } else { ":" };
        let mut parts: Vec<&str> = dirs.iter().map(String::as_str).collect();
        let current = self.get("PATH").unwrap_or("").to_string();
        if !current.is_empty() {
            parts.push(&current);
        }
        let joined = parts.join(separator);
        self.set("PATH", &joined);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_ignores_case_and_keeps_the_first_spelling() {
        let mut env = EnvMap::new(Os::Windows);
        env.set("Path", "a");
        env.set("PATH", "b");
        assert_eq!(env.len(), 1);
        assert_eq!(env.get("path"), Some("b"));
        assert_eq!(env.iter().next(), Some(("Path", "b")));
        env.prepend_path(&["x".into(), "y".into()]);
        assert_eq!(env.get("PATH"), Some("x;y;b"));
    }

    #[test]
    fn linux_is_case_sensitive() {
        let mut env = EnvMap::new(Os::Linux);
        env.set("Path", "a");
        env.set("PATH", "b");
        assert_eq!(env.len(), 2);
        env.prepend_path(&["x".into()]);
        assert_eq!(env.get("PATH"), Some("x:b"));
        env.remove("Path");
        assert_eq!(env.get("Path"), None);
    }
}
