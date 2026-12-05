//! GitHub's filter patterns, used by `branches`, `tags` and `paths`.
//!
//! They look like globs but are not quite: `*` stops at `/`, `**` does
//! not, `?` and `+` are quantifiers on the character before them, and in
//! a list a pattern starting with `!` takes back earlier matches.

use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
enum Atom {
    Literal(char),
    /// `[a-z0-9]`: inclusive ranges.
    Set(Vec<(char, char)>),
    /// `*`
    Segment,
    /// `**`
    Anything,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Count {
    One,
    /// `?`: zero or one of the atom before.
    Optional,
    /// `+`: one or more of the atom before.
    Many,
}

fn parse(pattern: &str) -> Vec<(Atom, Count)> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut atoms: Vec<(Atom, Count)> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' if i + 1 < chars.len() => {
                atoms.push((Atom::Literal(chars[i + 1]), Count::One));
                i += 2;
            }
            '*' if chars.get(i + 1) == Some(&'*') => {
                atoms.push((Atom::Anything, Count::One));
                i += 2;
            }
            '*' => {
                atoms.push((Atom::Segment, Count::One));
                i += 1;
            }
            '?' | '+' if matches!(atoms.last(), Some((Atom::Literal(_) | Atom::Set(_), Count::One))) => {
                let count = if chars[i] == '?' { Count::Optional } else { Count::Many };
                if let Some(last) = atoms.last_mut() {
                    last.1 = count;
                }
                i += 1;
            }
            '[' => match chars[i..].iter().position(|c| *c == ']') {
                Some(close) if close > 1 => {
                    let body = &chars[i + 1..i + close];
                    let mut ranges = Vec::new();
                    let mut j = 0;
                    while j < body.len() {
                        if j + 2 < body.len() && body[j + 1] == '-' {
                            ranges.push((body[j], body[j + 2]));
                            j += 3;
                        } else {
                            ranges.push((body[j], body[j]));
                            j += 1;
                        }
                    }
                    atoms.push((Atom::Set(ranges), Count::One));
                    i += close + 1;
                }
                _ => {
                    atoms.push((Atom::Literal('['), Count::One));
                    i += 1;
                }
            },
            c => {
                atoms.push((Atom::Literal(c), Count::One));
                i += 1;
            }
        }
    }
    atoms
}

fn single(atom: &Atom, c: char) -> bool {
    match atom {
        Atom::Literal(literal) => *literal == c,
        Atom::Set(ranges) => ranges.iter().any(|(low, high)| *low <= c && c <= *high),
        Atom::Segment | Atom::Anything => false,
    }
}

fn matches(mut atoms: &[(Atom, Count)], mut text: &str) -> bool {
    while let Some(((Atom::Literal(literal), Count::One), rest)) = atoms.split_first() {
        let Some(suffix) = text.strip_prefix(*literal) else { return false };
        text = suffix;
        atoms = rest;
    }
    match atoms {
        [] => return text.is_empty(),
        [(Atom::Anything, _)] => return true,
        [(Atom::Segment, _)] => return !text.contains('/'),
        _ => {}
    }
    let text: Vec<char> = text.chars().collect();
    let end = text.len();
    // Each row describes which suffixes match starting at a given atom.
    let mut current = vec![false; end + 1];
    let mut next = current.clone();
    let mut after_next = current.clone();
    next[end] = true;
    for (index, (atom, count)) in atoms.iter().enumerate().rev() {
        let directories =
            *atom == Atom::Anything && atoms.get(index + 1) == Some(&(Atom::Literal('/'), Count::One));
        current[end] = match atom {
            Atom::Anything | Atom::Segment => next[end],
            _ => *count == Count::Optional && next[end],
        };
        for i in (0..end).rev() {
            current[i] = match atom {
                // Only skip the slash before consuming any characters.
                Atom::Anything => next[i] || current[i + 1],
                Atom::Segment => next[i] || (text[i] != '/' && current[i + 1]),
                _ => match count {
                    Count::One => single(atom, text[i]) && next[i + 1],
                    Count::Optional => next[i] || (single(atom, text[i]) && next[i + 1]),
                    Count::Many => single(atom, text[i]) && (next[i + 1] || current[i + 1]),
                },
            };
        }
        if directories {
            for (matched, skip) in current.iter_mut().zip(&after_next) {
                *matched |= *skip;
            }
        }
        std::mem::swap(&mut next, &mut after_next);
        std::mem::swap(&mut current, &mut next);
    }
    next[0]
}

/// True when `text` matches one filter pattern.
pub fn pattern_matches(pattern: &str, text: &str) -> bool {
    Pattern::new(pattern).matches(text)
}

enum Pattern {
    Literal(String),
    Dynamic(Vec<(Atom, Count)>),
}

impl Pattern {
    fn new(pattern: &str) -> Self {
        if pattern.contains(['*', '?', '+', '[', '\\']) {
            Self::Dynamic(parse(pattern))
        } else {
            Self::Literal(pattern.to_string())
        }
    }

    fn matches(&self, text: &str) -> bool {
        match self {
            Self::Literal(literal) => literal == text,
            Self::Dynamic(atoms) => matches(atoms, text),
        }
    }
}

pub(crate) struct FilterList(Vec<(Pattern, bool)>);

impl FilterList {
    pub(crate) fn new(patterns: &Value) -> Self {
        let rule = |pattern: &str| match pattern.strip_prefix('!') {
            Some(negated) => (Pattern::new(negated), false),
            None => (Pattern::new(pattern), true),
        };
        Self(match patterns {
            Value::String(one) => vec![rule(one)],
            Value::Array(items) => items.iter().map(|item| rule(&crate::expr::to_display(item))).collect(),
            _ => Vec::new(),
        })
    }

    pub(crate) fn matches(&self, text: &str) -> bool {
        // The last matching rule decides.
        self.0.iter().rev().find(|(pattern, _)| pattern.matches(text)).is_some_and(|(_, select)| *select)
    }
}

pub fn list_matches(patterns: &Value, text: &str) -> bool {
    FilterList::new(patterns).matches(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The examples from GitHub's "filter pattern cheat sheet".
    #[test]
    fn documented_examples() {
        let cases: &[(&str, &[&str], &[&str])] = &[
            ("feature/*", &["feature/my-branch", "feature/your-branch"], &["feature/a/b", "feature"]),
            ("feature/**", &["feature/beta-a/my-branch", "feature/mona/the/octocat"], &["main"]),
            ("main", &["main"], &["mainline", "feature/main"]),
            ("*", &["main", "releases"], &["all/the/branches"]),
            ("**", &["all/the/branches", "every/tag", "main"], &[]),
            ("*feature", &["mona-feature", "feature", "ver-10-feature"], &["feature/x"]),
            ("v2*", &["v2", "v2.0", "v2.9"], &["v1", "v2/x"]),
            ("v[12].[0-9]+.[0-9]+", &["v1.10.1", "v2.0.0"], &["v3.0.0", "v1.x.0", "v1..0"]),
            ("*.jsx?", &["page.js", "page.jsx"], &["page.ts", "dir/page.js"]),
            ("**.js", &["index.js", "js/index.js", "src/js/app.js"], &["index.ts"]),
            ("docs/*", &["docs/README.md", "docs/file.txt"], &["docs/a/b.md"]),
            ("docs/**", &["docs/README.md", "docs/mona/octocat.txt"], &["README.md"]),
            (
                "docs/**/*.md",
                &["docs/README.md", "docs/mona/hello-world.md", "docs/a/markdown/file.md"],
                &["docs/x.txt"],
            ),
            (
                "**/docs/**",
                &["docs/hello.md", "dir/docs/my-file.txt", "space/docs/plan/space.doc"],
                &["doc/x"],
            ),
            ("**/README.md", &["README.md", "js/README.md"], &["README.markdown"]),
            ("**/*src/**", &["a/src/app.js", "my-src/code/js/app.js"], &["a/b.js"]),
            ("**/*-post.md", &["my-post.md", "path/their-post.md"], &["post.md"]),
            (
                "**/migrate-*.sql",
                &["migrate-10909.sql", "db/migrate-v1.0.sql", "db/sept/migrate-v1.sql"],
                &["migrate.sql"],
            ),
        ];
        for (pattern, yes, no) in cases {
            for text in *yes {
                assert!(pattern_matches(pattern, text), "'{pattern}' should match '{text}'");
            }
            for text in *no {
                assert!(!pattern_matches(pattern, text), "'{pattern}' should not match '{text}'");
            }
        }
    }

    #[test]
    fn lists_with_negation() {
        let patterns = json!(["releases/**", "!releases/**-alpha"]);
        assert!(list_matches(&patterns, "releases/10"));
        assert!(!list_matches(&patterns, "releases/beta/3-alpha"));
        assert!(!list_matches(&patterns, "main"));
        // Order matters: a later positive pattern selects again.
        let again = json!(["*.md", "!README.md", "README*"]);
        assert!(list_matches(&again, "README.md"));
        assert!(list_matches(&json!("main"), "main"));
        assert!(!list_matches(&json!(null), "main"));
    }

    #[test]
    fn wildcard_chains_and_directory_boundaries() {
        let pattern = format!("{}missing", "*a".repeat(32));
        assert!(!pattern_matches(&pattern, &"a".repeat(180)));
        assert!(pattern_matches(&pattern, &format!("{}missing", "a".repeat(180))));
        assert!(!pattern_matches("**/file", "other-file"));
        assert!(pattern_matches("**/file", "file"));
        assert!(pattern_matches("**/file", "dir/file"));
    }
}
