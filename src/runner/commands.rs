//! The two ways a step talks back to the runner: `::command::` lines on
//! its output, and the files behind `GITHUB_ENV`, `GITHUB_OUTPUT` & co.

use indexmap::IndexMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowCommand {
    pub name: String,
    pub properties: IndexMap<String, String>,
    pub message: String,
}

fn unescape_data(text: &str) -> String {
    text.replace("%0D", "\r").replace("%0A", "\n").replace("%25", "%")
}

fn unescape_property(text: &str) -> String {
    text.replace("%0D", "\r").replace("%0A", "\n").replace("%3A", ":").replace("%2C", ",").replace("%25", "%")
}

/// Parses `::name key=value,key=value::message`, and the older
/// `##[name]message` form. Anything else is ordinary output.
pub fn parse(line: &str) -> Option<WorkflowCommand> {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed.strip_prefix("##[") {
        let (name, message) = rest.split_once(']')?;
        if name.is_empty() || name.contains(' ') {
            return None;
        }
        return Some(WorkflowCommand {
            name: name.to_ascii_lowercase(),
            properties: IndexMap::new(),
            message: message.to_string(),
        });
    }
    let rest = trimmed.strip_prefix("::")?;
    let (head, message) = rest.split_once("::")?;
    let (name, properties_text) = match head.split_once(' ') {
        Some((name, properties)) => (name, properties.trim()),
        None => (head, ""),
    };
    if name.is_empty() {
        return None;
    }
    let mut properties = IndexMap::new();
    for pair in properties_text.split(',').filter(|p| !p.is_empty()) {
        if let Some((key, value)) = pair.split_once('=') {
            properties.insert(key.trim().to_string(), unescape_property(value));
        }
    }
    Some(WorkflowCommand { name: name.to_ascii_lowercase(), properties, message: unescape_data(message) })
}

/// Parses a `GITHUB_ENV`-style file: `NAME=value` lines and
/// `NAME<<DELIMITER` blocks.
pub fn parse_env_file(content: &str) -> Result<Vec<(String, String)>, String> {
    let mut pairs = Vec::new();
    let mut lines = content.lines();
    while let Some(line) = lines.next() {
        if line.trim().is_empty() {
            continue;
        }
        let equals = line.find('=');
        let heredoc = line.find("<<");
        match (equals, heredoc) {
            (Some(eq), Some(here)) if eq < here => pairs.push(pair(line, eq)?),
            (Some(eq), None) => pairs.push(pair(line, eq)?),
            (_, Some(here)) => {
                let name = line[..here].trim();
                let delimiter = line[here + 2..].trim();
                if name.is_empty() || delimiter.is_empty() {
                    return Err(format!("invalid line '{line}': expected NAME<<DELIMITER"));
                }
                let mut value: Vec<&str> = Vec::new();
                let mut closed = false;
                for inner in lines.by_ref() {
                    if inner.trim_end_matches('\r') == delimiter {
                        closed = true;
                        break;
                    }
                    value.push(inner);
                }
                if !closed {
                    return Err(format!("the value of '{name}' never reaches its delimiter '{delimiter}'"));
                }
                pairs.push((name.to_string(), value.join("\n")));
            }
            (None, None) => {
                return Err(format!("invalid line '{line}': expected NAME=value or NAME<<DELIMITER"));
            }
        }
    }
    Ok(pairs)
}

fn pair(line: &str, equals: usize) -> Result<(String, String), String> {
    let name = &line[..equals];
    if name.is_empty() {
        return Err(format!("invalid line '{line}': the name is empty"));
    }
    Ok((name.to_string(), line[equals + 1..].to_string()))
}

/// `GITHUB_PATH`: one directory per line.
pub fn parse_path_file(content: &str) -> Vec<String> {
    content.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands() {
        let c = parse("::error file=src/a.rs,line=3,title=Oh%2C no::broke%0Ahere").unwrap();
        assert_eq!(c.name, "error");
        assert_eq!(c.properties["file"], "src/a.rs");
        assert_eq!(c.properties["line"], "3");
        assert_eq!(c.properties["title"], "Oh, no");
        assert_eq!(c.message, "broke\nhere");

        let c = parse("  ::set-output name=version::1.2.3").unwrap();
        assert_eq!(
            (c.name.as_str(), c.properties["name"].as_str(), c.message.as_str()),
            ("set-output", "version", "1.2.3")
        );
        assert_eq!(parse("::group::Build").unwrap().message, "Build");
        assert_eq!(parse("::endgroup::").unwrap().name, "endgroup");
        assert_eq!(parse("::add-mask::s3cr3t").unwrap().message, "s3cr3t");
        assert_eq!(parse("##[warning]careful").unwrap().name, "warning");
    }

    #[test]
    fn ordinary_output_is_not_a_command() {
        assert_eq!(parse("hello"), None);
        assert_eq!(parse("std::io::Error"), None);
        assert_eq!(parse(":: ::"), None);
        assert_eq!(parse("::incomplete"), None);
        assert_eq!(parse("##[not a command] x"), None);
    }

    #[test]
    fn env_files() {
        let parsed =
            parse_env_file("A=1\n\nB=x=y\nC<<EOF\nline one\nline two\nEOF\nD<<__X\n__X\nE=a<<b\n").unwrap();
        assert_eq!(
            parsed,
            [
                ("A".to_string(), "1".to_string()),
                ("B".to_string(), "x=y".to_string()),
                ("C".to_string(), "line one\nline two".to_string()),
                ("D".to_string(), String::new()),
                ("E".to_string(), "a<<b".to_string()),
            ]
        );
        assert!(parse_env_file("C<<EOF\nnever closed\n").unwrap_err().contains("never reaches"));
        assert!(parse_env_file("garbage\n").is_err());
        assert!(parse_env_file("=x\n").is_err());
        assert_eq!(parse_env_file("A=1\r\nB<<E\r\nv\r\nE\r\n").unwrap()[1].1, "v");
    }

    #[test]
    fn path_file() {
        assert_eq!(parse_path_file("/a/bin\n\n  /b/bin  \n"), ["/a/bin", "/b/bin"]);
    }
}
