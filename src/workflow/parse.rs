use std::fs;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use saphyr::{LoadableYamlNode, MarkedYaml, Scalar, YamlData};
use serde_json::{Map, Value};

use super::model::{Defaults, Diagnostic, Job, Step, Strategy, Workflow};
use crate::expr;

type Node<'a> = MarkedYaml<'a>;

struct Reader<'p> {
    file: &'p Path,
}

impl Reader<'_> {
    fn error(&self, node: &Node, message: impl Into<String>) -> Diagnostic {
        Diagnostic { file: self.file.to_path_buf(), line: line(node), message: message.into() }
    }

    fn mapping<'n, 'a>(
        &self,
        node: &'n Node<'a>,
        what: &str,
    ) -> Result<Vec<(String, &'n Node<'a>)>, Diagnostic> {
        match &node.data {
            YamlData::Mapping(map) => Ok(map.iter().map(|(k, v)| (key_text(k), v)).collect()),
            _ => Err(self.error(node, format!("{what} must be a mapping"))),
        }
    }

    fn string(&self, node: &Node, what: &str) -> Result<String, Diagnostic> {
        scalar_text(node).ok_or_else(|| self.error(node, format!("{what} must be a string")))
    }

    fn string_list(&self, node: &Node, what: &str) -> Result<Vec<String>, Diagnostic> {
        match &node.data {
            YamlData::Sequence(items) => items.iter().map(|n| self.string(n, what)).collect(),
            _ => Ok(vec![self.string(node, what)?]),
        }
    }

    fn string_map(&self, node: &Node, what: &str) -> Result<IndexMap<String, String>, Diagnostic> {
        if is_null(node) {
            return Ok(IndexMap::new());
        }
        self.mapping(node, what)?.into_iter().map(|(k, v)| Ok((k, self.string(v, what)?))).collect()
    }

    fn defaults(&self, node: &Node) -> Result<Defaults, Diagnostic> {
        let mut defaults = Defaults::default();
        if is_null(node) {
            return Ok(defaults);
        }
        for (key, value) in self.mapping(node, "'defaults'")? {
            if key != "run" {
                continue;
            }
            for (key, value) in self.mapping(value, "'defaults.run'")? {
                match key.as_str() {
                    "shell" => defaults.shell = Some(self.string(value, "'shell'")?),
                    "working-directory" => {
                        defaults.working_directory = Some(self.string(value, "'working-directory'")?);
                    }
                    _ => return Err(self.error(value, format!("unexpected key '{key}' in 'defaults.run'"))),
                }
            }
        }
        Ok(defaults)
    }

    fn workflow(&self, root: &Node) -> Result<Workflow, Diagnostic> {
        let mut workflow = Workflow { path: self.file.to_path_buf(), ..Workflow::default() };
        let mut has_on = false;
        for (key, value) in self.mapping(root, "a workflow")? {
            match key.as_str() {
                "name" => workflow.name = Some(self.string(value, "'name'")?),
                // YAML 1.1 readers turn a bare `on` into `true`.
                "on" | "true" => {
                    has_on = true;
                    workflow.events = self.events(value)?;
                }
                "env" => workflow.env = self.env(value)?,
                "defaults" => workflow.defaults = self.defaults(value)?,
                "jobs" => {
                    for (id, job) in self.mapping(value, "'jobs'")? {
                        if !is_identifier(&id) {
                            return Err(self.error(
                                job,
                                format!("job id '{id}' may only contain letters, digits, '-' and '_', and must not start with a digit or '-'"),
                            ));
                        }
                        let job = self.job(&id, job)?;
                        workflow.jobs.insert(id, job);
                    }
                }
                "run-name" | "permissions" | "concurrency" => {}
                _ => {
                    return Err(
                        self.error(value, format!("unexpected key '{key}' at the top of the workflow"))
                    );
                }
            }
        }
        if !has_on {
            return Err(self.error(root, "the workflow has no 'on:'"));
        }
        if workflow.jobs.is_empty() {
            return Err(self.error(root, "the workflow has no jobs"));
        }
        Ok(workflow)
    }

    fn events(&self, node: &Node) -> Result<IndexMap<String, Value>, Diagnostic> {
        Ok(match &node.data {
            YamlData::Sequence(items) => items
                .iter()
                .map(|n| Ok((self.string(n, "an event name")?, Value::Null)))
                .collect::<Result<_, Diagnostic>>()?,
            YamlData::Mapping(_) => {
                self.mapping(node, "'on'")?.into_iter().map(|(k, v)| (k, yaml_to_value(v))).collect()
            }
            _ => IndexMap::from([(self.string(node, "'on'")?, Value::Null)]),
        })
    }

    fn env(&self, node: &Node) -> Result<Value, Diagnostic> {
        match &node.data {
            YamlData::Mapping(_) => Ok(yaml_to_value(node)),
            _ if is_null(node) => Ok(Value::Null),
            // `env: ${{ fromJSON(...) }}` is allowed.
            _ => match scalar_text(node) {
                Some(text) if expr::has_expression(&text) => Ok(Value::String(text)),
                _ => Err(self.error(node, "'env' must be a mapping")),
            },
        }
    }

    fn job(&self, id: &str, node: &Node) -> Result<Job, Diagnostic> {
        let mut job = Job { id: id.to_string(), line: line(node), ..Job::default() };
        for (key, value) in self.mapping(node, &format!("job '{id}'"))? {
            match key.as_str() {
                "name" => job.name = Some(self.string(value, "'name'")?),
                "needs" => job.needs = self.string_list(value, "'needs'")?,
                "runs-on" => job.runs_on = yaml_to_value(value),
                "if" => job.condition = Some(self.string(value, "'if'")?),
                "env" => job.env = self.env(value)?,
                "defaults" => job.defaults = self.defaults(value)?,
                "steps" => job.steps = self.steps(value)?,
                "strategy" => job.strategy = Some(self.strategy(value)?),
                "outputs" => job.outputs = self.string_map(value, "'outputs'")?,
                "continue-on-error" => job.continue_on_error = yaml_to_value(value),
                "timeout-minutes" => job.timeout_minutes = yaml_to_value(value),
                "container" => job.container = yaml_to_value(value),
                "services" => job.services = yaml_to_value(value),
                "uses" => job.uses = Some(self.string(value, "'uses'")?),
                "with" => job.with = yaml_to_value(value),
                "secrets" => job.secrets = yaml_to_value(value),
                "permissions" | "concurrency" | "environment" | "snapshot" => {}
                _ => return Err(self.error(value, format!("unexpected key '{key}' in job '{id}'"))),
            }
        }
        if job.uses.is_some() {
            if !job.steps.is_empty() {
                return Err(self.error(node, format!("job '{id}' has both 'uses' and 'steps'")));
            }
        } else {
            if job.runs_on.is_null() {
                return Err(self.error(node, format!("job '{id}' has no 'runs-on'")));
            }
            if job.steps.is_empty() {
                return Err(self.error(node, format!("job '{id}' has no steps")));
            }
        }
        Ok(job)
    }

    fn strategy(&self, node: &Node) -> Result<Strategy, Diagnostic> {
        let mut strategy = Strategy::default();
        for (key, value) in self.mapping(node, "'strategy'")? {
            match key.as_str() {
                "matrix" => strategy.matrix = yaml_to_value(value),
                "fail-fast" => strategy.fail_fast = yaml_to_value(value),
                "max-parallel" => strategy.max_parallel = yaml_to_value(value),
                _ => return Err(self.error(value, format!("unexpected key '{key}' in 'strategy'"))),
            }
        }
        Ok(strategy)
    }

    fn steps(&self, node: &Node) -> Result<Vec<Step>, Diagnostic> {
        let YamlData::Sequence(items) = &node.data else {
            return Err(self.error(node, "'steps' must be a list"));
        };
        items.iter().map(|item| self.step(item)).collect()
    }

    fn step(&self, node: &Node) -> Result<Step, Diagnostic> {
        let mut step = Step { line: line(node), ..Step::default() };
        for (key, value) in self.mapping(node, "a step")? {
            match key.as_str() {
                "id" => step.id = Some(self.string(value, "'id'")?),
                "name" => step.name = Some(self.string(value, "'name'")?),
                "if" => step.condition = Some(self.string(value, "'if'")?),
                "uses" => step.uses = Some(self.string(value, "'uses'")?),
                "run" => step.run = Some(self.string(value, "'run'")?),
                "shell" => step.shell = Some(self.string(value, "'shell'")?),
                "with" => {
                    if !is_null(value) {
                        self.mapping(value, "'with'")?;
                    }
                    step.with = yaml_to_value(value);
                }
                "env" => step.env = self.env(value)?,
                "continue-on-error" => step.continue_on_error = yaml_to_value(value),
                "timeout-minutes" => step.timeout_minutes = yaml_to_value(value),
                "working-directory" => {
                    step.working_directory = Some(self.string(value, "'working-directory'")?);
                }
                _ => return Err(self.error(value, format!("unexpected key '{key}' in a step"))),
            }
        }
        match (&step.run, &step.uses) {
            (Some(_), Some(_)) => Err(self.error(node, "a step cannot have both 'run' and 'uses'")),
            (None, None) => Err(self.error(node, "a step needs either 'run' or 'uses'")),
            _ => Ok(step),
        }
    }
}

fn line(node: &Node) -> usize {
    node.span.start.line()
}

fn is_null(node: &Node) -> bool {
    matches!(&node.data, YamlData::Value(Scalar::Null))
}

fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn key_text(node: &Node) -> String {
    scalar_text(node).unwrap_or_default()
}

/// A scalar as the text a string field would hold. `null` is not a string.
fn scalar_text(node: &Node) -> Option<String> {
    match &node.data {
        YamlData::Value(Scalar::String(s)) => Some(s.to_string()),
        YamlData::Value(Scalar::Boolean(b)) => Some(b.to_string()),
        YamlData::Value(Scalar::Integer(i)) => Some(i.to_string()),
        YamlData::Value(Scalar::FloatingPoint(f)) => Some(expr::to_display(&expr::num(f.0))),
        YamlData::Representation(text, _, _) => Some(text.to_string()),
        YamlData::Tagged(_, inner) => scalar_text(inner),
        _ => None,
    }
}

/// Converts any YAML node to JSON. Mapping keys become strings.
pub fn yaml_to_value(node: &Node) -> Value {
    match &node.data {
        YamlData::Value(Scalar::Null) | YamlData::BadValue | YamlData::Alias(_) => Value::Null,
        YamlData::Value(Scalar::Boolean(b)) => Value::Bool(*b),
        YamlData::Value(Scalar::Integer(i)) => Value::from(*i),
        YamlData::Value(Scalar::FloatingPoint(f)) => expr::num(f.0),
        YamlData::Value(Scalar::String(s)) => Value::String(s.to_string()),
        YamlData::Representation(text, _, _) => Value::String(text.to_string()),
        YamlData::Sequence(items) => Value::Array(items.iter().map(yaml_to_value).collect()),
        YamlData::Mapping(map) => {
            let mut out = Map::with_capacity(map.len());
            for (key, value) in map {
                out.insert(key_text(key), yaml_to_value(value));
            }
            Value::Object(out)
        }
        YamlData::Tagged(_, inner) => yaml_to_value(inner),
    }
}

fn first_document<'a>(file: &Path, source: &'a str) -> Result<Node<'a>, Diagnostic> {
    let mut documents = MarkedYaml::load_from_str(source).map_err(|e| Diagnostic {
        file: file.to_path_buf(),
        line: e.marker().line(),
        message: format!("invalid YAML: {}", e.info()),
    })?;
    if documents.is_empty() {
        return Err(Diagnostic { file: file.to_path_buf(), line: 0, message: "the file is empty".into() });
    }
    Ok(documents.swap_remove(0))
}

/// Reads any YAML file as JSON. Used for `action.yml`.
pub fn load_yaml(file: &Path) -> Result<Value, Diagnostic> {
    let source = read(file)?;
    Ok(yaml_to_value(&first_document(file, &source)?))
}

/// The `runs.steps` of a composite action, with the same checks and line
/// numbers workflow steps get.
pub fn parse_action_steps(file: &Path) -> Result<Vec<Step>, Diagnostic> {
    let source = read(file)?;
    let root = first_document(file, &source)?;
    let reader = Reader { file };
    for (key, value) in reader.mapping(&root, "an action")? {
        if key == "runs" {
            for (key, value) in reader.mapping(value, "'runs'")? {
                if key == "steps" {
                    return reader.steps(value);
                }
            }
        }
    }
    Ok(Vec::new())
}

fn read(file: &Path) -> Result<String, Diagnostic> {
    fs::read_to_string(file).map_err(|e| Diagnostic {
        file: file.to_path_buf(),
        line: 0,
        message: format!("cannot read the file: {e}"),
    })
}

pub fn parse_str(file: &Path, source: &str) -> Result<Workflow, Diagnostic> {
    let root = first_document(file, source)?;
    Reader { file }.workflow(&root)
}

pub fn load(file: &Path) -> Result<Workflow, Diagnostic> {
    parse_str(file, &read(file)?)
}

/// The workflow files of a repository, sorted by name.
pub fn discover(repo: &Path) -> Vec<PathBuf> {
    let dir = repo.join(".github").join("workflows");
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "yml" || ext == "yaml"))
        .collect();
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(source: &str) -> Result<Workflow, Diagnostic> {
        parse_str(Path::new("ci.yml"), source)
    }

    const FULL: &str = r#"
name: CI
on:
  push:
    branches: [main]
  pull_request:
env:
  RUST: stable
defaults:
  run:
    shell: bash
jobs:
  test:
    name: Test ${{ matrix.os }}
    runs-on: ${{ matrix.os }}
    needs: [lint]
    if: github.event_name == 'push'
    timeout-minutes: 10
    strategy:
      fail-fast: false
      matrix:
        os: [ubuntu-latest, windows-latest]
        node: [18, 20.0]
    outputs:
      version: ${{ steps.v.outputs.version }}
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - id: v
        run: |
          echo one
          echo two
        env:
          A: 1
        working-directory: sub
  lint:
    runs-on: ubuntu-latest
    steps:
      - run: true
"#;

    #[test]
    fn full_workflow() {
        let w = parse(FULL).unwrap();
        assert_eq!(w.name.as_deref(), Some("CI"));
        assert_eq!(w.events.keys().collect::<Vec<_>>(), ["push", "pull_request"]);
        assert_eq!(w.events["push"], json!({"branches": ["main"]}));
        assert_eq!(w.env, json!({"RUST": "stable"}));
        assert_eq!(w.defaults.shell.as_deref(), Some("bash"));
        assert_eq!(w.job_order(), ["lint", "test"]);

        let test = &w.jobs["test"];
        assert_eq!(test.needs, ["lint"]);
        assert_eq!(test.line, 14);
        assert_eq!(test.timeout_minutes, json!(10));
        let strategy = test.strategy.as_ref().unwrap();
        assert_eq!(strategy.fail_fast, json!(false));
        assert_eq!(strategy.matrix["node"], json!([18, 20]));
        assert_eq!(test.outputs["version"], "${{ steps.v.outputs.version }}");

        assert_eq!(test.steps[0].uses.as_deref(), Some("actions/checkout@v6"));
        assert_eq!(test.steps[0].with, json!({"fetch-depth": 0}));
        assert_eq!(test.steps[0].default_name(), "Run actions/checkout@v6");
        assert_eq!(test.steps[1].run.as_deref(), Some("echo one\necho two\n"));
        assert_eq!(test.steps[1].default_name(), "Run echo one");
        assert_eq!(test.steps[1].line, 30);
        assert_eq!(w.jobs["lint"].steps[0].run.as_deref(), Some("true"));
    }

    #[test]
    fn event_shapes() {
        let body = "\njobs:\n  a:\n    runs-on: x\n    steps:\n      - run: a\n";
        assert_eq!(parse(&format!("on: push{body}")).unwrap().events.len(), 1);
        let w = parse(&format!("on: [push, workflow_dispatch]{body}")).unwrap();
        assert_eq!(w.events.keys().collect::<Vec<_>>(), ["push", "workflow_dispatch"]);
    }

    #[test]
    fn errors_point_at_lines() {
        let err =
            parse("on: push\njobs:\n  a:\n    runs-on: x\n    steps:\n      - name: nothing\n").unwrap_err();
        assert_eq!(err.line, 6);
        assert!(err.message.contains("either 'run' or 'uses'"));
        assert_eq!(err.to_string(), "ci.yml:6: a step needs either 'run' or 'uses'");

        let err = parse("on: push\njobs:\n  a:\n    runs-on: x\n    stepz: []\n").unwrap_err();
        assert!(err.message.contains("unexpected key 'stepz'"));
        assert_eq!(err.line, 5);

        assert!(
            parse("on: push\njobs:\n  a:\n    steps:\n      - run: a\n")
                .unwrap_err()
                .message
                .contains("runs-on")
        );
        assert!(
            parse("jobs:\n  a:\n    runs-on: x\n    steps:\n      - run: a\n")
                .unwrap_err()
                .message
                .contains("no 'on:'")
        );
        assert!(parse("on: push\njobs:\n  1a:\n    runs-on: x\n    steps:\n      - run: a\n").is_err());
        assert!(parse("on: [push\n").unwrap_err().message.contains("invalid YAML"));
        assert!(parse("").is_err());
    }

    #[test]
    fn reusable_workflow_job() {
        let w = parse("on: push\njobs:\n  call:\n    uses: ./.github/workflows/x.yml\n    with:\n      a: 1\n    secrets: inherit\n").unwrap();
        assert_eq!(w.jobs["call"].uses.as_deref(), Some("./.github/workflows/x.yml"));
        assert_eq!(w.jobs["call"].secrets, json!("inherit"));
    }
}
