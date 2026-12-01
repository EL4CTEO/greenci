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

fn matches_from(atoms: &[(Atom, Count)], text: &[char]) -> bool {
    let Some(((atom, count), rest)) = atoms.split_first() else {
        return text.is_empty();
    };
    match atom {
        Atom::Anything => {
            // `**/` also matches no directory at all: `**/a.md` matches `a.md`.
            if let Some(((Atom::Literal('/'), Count::One), after)) = rest.split_first()
                && matches_from(after, text)
            {
                return true;
            }
            (0..=text.len()).any(|taken| matches_from(rest, &text[taken..]))
        }
        Atom::Segment => {
            let limit = text.iter().position(|c| *c == '/').unwrap_or(text.len());
            (0..=limit).any(|taken| matches_from(rest, &text[taken..]))
        }
        _ => match count {
            Count::One => text.first().is_some_and(|c| single(atom, *c)) && matches_from(rest, &text[1..]),
            Count::Optional => {
                matches_from(rest, text)
                    || (text.first().is_some_and(|c| single(atom, *c)) && matches_from(rest, &text[1..]))
            }
            Count::Many => {
                let run = text.iter().take_while(|c| single(atom, **c)).count();
                (1..=run).any(|taken| matches_from(rest, &text[taken..]))
            }
        },
    }
}

/// True when `text` matches one filter pattern.
pub fn pattern_matches(pattern: &str, text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    matches_from(&parse(pattern), &chars)
}

/// True when `text` is selected by a list of patterns: the last pattern
/// that matches decides, and a `!pattern` un-selects.
pub fn list_matches(patterns: &Value, text: &str) -> bool {
    let patterns: Vec<String> = match patterns {
        Value::String(one) => vec![one.clone()],
        Value::Array(items) => items.iter().map(crate::expr::to_display).collect(),
        _ => return false,
    };
    let mut selected = false;
    for pattern in &patterns {
        match pattern.strip_prefix('!') {
            Some(negated) if pattern_matches(negated, text) => selected = false,
            None if pattern_matches(pattern, text) => selected = true,
            _ => {}
        }
    }
    selected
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
}
