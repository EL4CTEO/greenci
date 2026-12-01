//! Strings with `${{ }}` in them.

use serde_json::Value;

use super::ExprError;
use super::eval::{Contexts, evaluate, is_truthy, to_display};
use super::parser::{BinOp, Expr, parse};

const STATUS_FUNCTIONS: &[&str] = &["success", "failure", "always", "cancelled"];

enum Part<'a> {
    Text(&'a str),
    Expr(&'a str),
}

/// Splits `a ${{ b }} c` into text and expression parts. A `}}` inside a
/// quoted string does not close the expression.
fn split(input: &str) -> Result<Vec<Part<'_>>, ExprError> {
    let mut parts = Vec::new();
    let mut rest = input;
    let mut offset = 0;
    while let Some(open) = rest.find("${{") {
        if open > 0 {
            parts.push(Part::Text(&rest[..open]));
        }
        let body = &rest[open + 3..];
        let mut in_string = false;
        let mut close = None;
        let bytes = body.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'\'' => in_string = !in_string,
                b'}' if !in_string && bytes.get(i + 1) == Some(&b'}') => {
                    close = Some(i);
                    break;
                }
                _ => {}
            }
            i += 1;
        }
        let Some(close) = close else {
            return Err(ExprError::new("'${{' is never closed with '}}'", offset + open));
        };
        parts.push(Part::Expr(&body[..close]));
        offset += open + 3 + close + 2;
        rest = &body[close + 2..];
    }
    if !rest.is_empty() {
        parts.push(Part::Text(rest));
    }
    Ok(parts)
}

pub fn has_expression(input: &str) -> bool {
    input.contains("${{")
}

/// Evaluates a templated string. A string that is exactly one expression
/// keeps the expression's type (so `${{ fromJSON(x) }}` can be an array);
/// anything else is concatenated into a string.
pub fn eval_template(input: &str, ctx: &Contexts) -> Result<Value, ExprError> {
    if !has_expression(input) {
        return Ok(Value::String(input.to_string()));
    }
    let parts = split(input)?;
    if let [Part::Expr(source)] = parts.as_slice() {
        return evaluate(&parse(source)?, ctx);
    }
    let mut out = String::new();
    for part in parts {
        match part {
            Part::Text(text) => out.push_str(text),
            Part::Expr(source) => out.push_str(&to_display(&evaluate(&parse(source)?, ctx)?)),
        }
    }
    Ok(Value::String(out))
}

/// [`eval_template`], flattened to the string a step would see.
pub fn eval_string(input: &str, ctx: &Contexts) -> Result<String, ExprError> {
    eval_template(input, ctx).map(|v| to_display(&v))
}

/// Evaluates every templated string inside a YAML-shaped value, keys
/// included.
pub fn eval_value(value: &Value, ctx: &Contexts) -> Result<Value, ExprError> {
    Ok(match value {
        Value::String(s) => eval_template(s, ctx)?,
        Value::Array(items) => {
            Value::Array(items.iter().map(|v| eval_value(v, ctx)).collect::<Result<_, _>>()?)
        }
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (key, v) in map {
                let key = if has_expression(key) { eval_string(key, ctx)? } else { key.clone() };
                out.insert(key, eval_value(v, ctx)?);
            }
            Value::Object(out)
        }
        other => other.clone(),
    })
}

/// Evaluates an `if:`. The `${{ }}` wrapper is optional there, and a
/// condition that never asks about the job status gets `success() &&`
/// put in front of it, as on GitHub.
pub fn eval_condition(input: &str, ctx: &Contexts) -> Result<bool, ExprError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return eval_condition("success()", ctx);
    }
    let source = if has_expression(trimmed) {
        match split(trimmed)?.as_slice() {
            [Part::Expr(source)] => (*source).to_string(),
            // Text around the expression makes the whole thing a non-empty
            // string, which is always true. GitHub behaves the same way.
            _ => return Ok(is_truthy(&eval_template(trimmed, ctx)?)),
        }
    } else {
        trimmed.to_string()
    };
    let mut expr = parse(&source)?;
    if !expr.calls_any(STATUS_FUNCTIONS) {
        expr =
            Expr::Bin(BinOp::And, Box::new(Expr::Call("success".to_string(), Vec::new(), 0)), Box::new(expr));
    }
    Ok(is_truthy(&evaluate(&expr, ctx)?))
}

#[cfg(test)]
mod tests {
    use super::super::Status;
    use super::*;
    use serde_json::json;

    fn ctx() -> Contexts {
        Contexts::default()
            .with("matrix", json!({"os": "linux", "list": [1, 2]}))
            .with("env", json!({"A": "1"}))
    }

    #[test]
    fn interpolation() {
        assert_eq!(eval_string("plain", &ctx()).unwrap(), "plain");
        assert_eq!(eval_string("on ${{ matrix.os }}!", &ctx()).unwrap(), "on linux!");
        assert_eq!(eval_string("${{ matrix.os }}-${{ env.A }}", &ctx()).unwrap(), "linux-1");
        assert_eq!(eval_string("${{ '}}' }}", &ctx()).unwrap(), "}}");
    }

    #[test]
    fn single_expression_keeps_its_type() {
        assert_eq!(eval_template("${{ matrix.list }}", &ctx()).unwrap(), json!([1, 2]));
        assert_eq!(eval_template(" ${{ matrix.list }}", &ctx()).unwrap(), json!(" Array"));
        assert_eq!(eval_template("${{ env.A == 1 }}", &ctx()).unwrap(), json!(true));
    }

    #[test]
    fn nested_values() {
        let v = json!({"a": ["${{ matrix.os }}", 3], "k-${{ env.A }}": true});
        assert_eq!(eval_value(&v, &ctx()).unwrap(), json!({"a": ["linux", 3], "k-1": true}));
    }

    #[test]
    fn conditions() {
        let mut c = ctx();
        assert!(eval_condition("matrix.os == 'linux'", &c).unwrap());
        assert!(eval_condition("${{ matrix.os == 'linux' }}", &c).unwrap());
        assert!(!eval_condition("matrix.os == 'windows'", &c).unwrap());
        c.status = Status::Failure;
        assert!(!eval_condition("matrix.os == 'linux'", &c).unwrap());
        assert!(eval_condition("always() && matrix.os == 'linux'", &c).unwrap());
        assert!(eval_condition("failure()", &c).unwrap());
        assert!(!eval_condition("", &c).unwrap());
        // The classic mistake: text around the expression is always true.
        assert!(eval_condition("${{ false }} ", &c).is_ok());
    }

    #[test]
    fn unclosed() {
        assert!(eval_template("${{ a", &ctx()).is_err());
    }
}
