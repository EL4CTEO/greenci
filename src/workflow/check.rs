//! Checks that need no runner: every problem found here would also fail on
//! GitHub, so it is cheaper to hear about it before anything runs.

use serde_json::Value;

use super::model::{Diagnostic, Step, Workflow};
use crate::expr;

pub fn check(workflow: &Workflow) -> Vec<Diagnostic> {
    let mut found = Vec::new();
    let mut report = |line: usize, message: String| {
        found.push(Diagnostic { file: workflow.path.clone(), line, message });
    };

    check_value(&workflow.env, 0, "env", &mut report);
    for (id, job) in &workflow.jobs {
        for need in &job.needs {
            if !workflow.jobs.contains_key(need) {
                report(job.line, format!("job '{id}' needs '{need}', which does not exist"));
            } else if need == id {
                report(job.line, format!("job '{id}' needs itself"));
            }
        }
        if let Some(condition) = &job.condition {
            check_condition(condition, job.line, &mut report);
        }
        for (what, value) in [
            ("runs-on", &job.runs_on),
            ("env", &job.env),
            ("with", &job.with),
            ("container", &job.container),
            ("services", &job.services),
        ] {
            check_value(value, job.line, what, &mut report);
        }
        if let Some(strategy) = &job.strategy {
            check_value(&strategy.matrix, job.line, "matrix", &mut report);
        }
        for (name, template) in &job.outputs {
            check_template(template, job.line, &format!("output '{name}'"), &mut report);
        }
        check_steps(&job.steps, &mut report);
    }

    let ordered = workflow.job_order();
    for (id, job) in &workflow.jobs {
        let known = job.needs.iter().all(|n| workflow.jobs.contains_key(n));
        if known && !ordered.contains(&id.as_str()) {
            report(job.line, format!("job '{id}' is part of a 'needs' cycle"));
        }
    }
    found
}

pub(crate) fn check_steps(steps: &[Step], report: &mut impl FnMut(usize, String)) {
    let mut ids: Vec<&str> = Vec::new();
    for step in steps {
        if let Some(id) = &step.id {
            if ids.contains(&id.as_str()) {
                report(step.line, format!("step id '{id}' is used twice"));
            }
            ids.push(id);
        }
        if let Some(condition) = &step.condition {
            check_condition(condition, step.line, report);
        }
        for (what, text) in [
            ("name", &step.name),
            ("run", &step.run),
            ("working-directory", &step.working_directory),
            ("shell", &step.shell),
        ] {
            if let Some(text) = text {
                check_template(text, step.line, what, report);
            }
        }
        check_value(&step.with, step.line, "with", report);
        check_value(&step.env, step.line, "env", report);
    }
}

fn check_condition(condition: &str, line: usize, report: &mut impl FnMut(usize, String)) {
    let trimmed = condition.trim();
    if expr::has_expression(trimmed) {
        let wrapped = trimmed.starts_with("${{") && trimmed.ends_with("}}");
        let single = trimmed.matches("${{").count() == 1;
        if !(wrapped && single) {
            report(line, format!("'if: {trimmed}' mixes text and ${{{{ }}}}, so it is always true"));
        }
        check_template(trimmed, line, "if", report);
    } else if !trimmed.is_empty()
        && let Err(e) = expr::parse(trimmed)
    {
        report(line, format!("in 'if': {e}"));
    }
}

fn check_template(text: &str, line: usize, what: &str, report: &mut impl FnMut(usize, String)) {
    let mut rest = text;
    while let Some(open) = rest.find("${{") {
        let body = &rest[open + 3..];
        let Some(close) = closing(body) else {
            report(line, format!("in '{what}': '${{{{' is never closed with '}}}}'"));
            return;
        };
        if let Err(e) = expr::parse(&body[..close]) {
            report(line, format!("in '{what}': {e}"));
        }
        rest = &body[close + 2..];
    }
}

fn closing(body: &str) -> Option<usize> {
    let bytes = body.as_bytes();
    let mut in_string = false;
    for (i, byte) in bytes.iter().enumerate() {
        match byte {
            b'\'' => in_string = !in_string,
            b'}' if !in_string && bytes.get(i + 1) == Some(&b'}') => return Some(i),
            _ => {}
        }
    }
    None
}

fn check_value(value: &Value, line: usize, what: &str, report: &mut impl FnMut(usize, String)) {
    match value {
        Value::String(text) => check_template(text, line, what, report),
        Value::Array(items) => items.iter().for_each(|v| check_value(v, line, what, report)),
        Value::Object(map) => map.values().for_each(|v| check_value(v, line, what, report)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::super::parse_str;
    use super::*;
    use std::path::Path;

    fn messages(source: &str) -> Vec<String> {
        let workflow = parse_str(Path::new("w.yml"), source).unwrap();
        check(&workflow).into_iter().map(|d| d.to_string()).collect()
    }

    #[test]
    fn clean_workflow() {
        assert!(
            messages(
                "on: push\njobs:\n  a:\n    runs-on: x\n    steps:\n      - run: echo ${{ github.sha }}\n"
            )
            .is_empty()
        );
    }

    #[test]
    fn finds_problems() {
        let found = messages(
            "on: push\njobs:\n  a:\n    runs-on: x\n    needs: [ghost]\n    steps:\n      - id: s\n        run: echo ${{ github. }}\n      - id: s\n        run: x\n        if: ${{ true }} && false\n  b:\n    runs-on: x\n    needs: c\n    steps:\n      - run: x\n  c:\n    runs-on: x\n    needs: b\n    steps:\n      - run: x\n        if: a ==\n",
        );
        let all = found.join("\n");
        assert!(all.contains("needs 'ghost', which does not exist"), "{all}");
        assert!(all.contains("w.yml:7: in 'run'"), "{all}");
        assert!(all.contains("step id 's' is used twice"), "{all}");
        assert!(all.contains("always true"), "{all}");
        assert!(all.contains("job 'b' is part of a 'needs' cycle"), "{all}");
        assert!(all.contains("job 'c' is part of a 'needs' cycle"), "{all}");
        assert!(all.contains("in 'if'"), "{all}");
    }
}
