use std::borrow::Cow;
use std::cmp::Ordering;
use std::path::PathBuf;

use indexmap::IndexMap;
use serde_json::{Map, Value};

use super::ExprError;
use super::lexer::parse_number;
use super::parser::{BinOp, Expr};

/// What `success()`, `failure()` and `cancelled()` report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Status {
    #[default]
    Success,
    Failure,
    Cancelled,
}

/// The named values an expression can read, plus the bits of runner state
/// that functions need.
#[derive(Debug, Clone, Default)]
pub struct Contexts {
    pub roots: IndexMap<String, Value>,
    pub status: Status,
    /// Where `hashFiles` resolves its patterns. `None` makes it an error.
    pub workspace: Option<PathBuf>,
}

impl Contexts {
    pub fn set(&mut self, name: &str, value: Value) {
        self.roots.insert(name.to_string(), value);
    }

    pub fn get(&self, name: &str) -> Option<&Value> {
        self.roots
            .get(name)
            .or_else(|| self.roots.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v))
    }

    pub fn with(mut self, name: &str, value: Value) -> Self {
        self.set(name, value);
        self
    }
}

static NULL: Value = Value::Null;

pub fn evaluate(expr: &Expr, ctx: &Contexts) -> Result<Value, ExprError> {
    Ok(eval(expr, ctx)?.0.into_owned())
}

/// The second field says the value came out of a `.*` filter, so the next
/// property access maps over its items instead of indexing it.
type Evaluated<'a> = (Cow<'a, Value>, bool);

fn eval<'a>(expr: &Expr, ctx: &'a Contexts) -> Result<Evaluated<'a>, ExprError> {
    Ok(match expr {
        Expr::Null => (Cow::Owned(Value::Null), false),
        Expr::Bool(b) => (Cow::Owned(Value::Bool(*b)), false),
        Expr::Num(n) => (Cow::Owned(num(*n)), false),
        Expr::Str(s) => (Cow::Owned(Value::String(s.clone())), false),
        Expr::Context(name, pos) => match ctx.get(name) {
            Some(v) => (Cow::Borrowed(v), false),
            None => {
                return Err(ExprError::new(format!("unrecognized named-value: '{name}'"), *pos));
            }
        },
        Expr::Prop(base, name) => {
            let (base, filtered) = eval(base, ctx)?;
            (access(base, filtered, &Value::String(name.clone())), filtered)
        }
        Expr::Index(base, index) => {
            let (base, filtered) = eval(base, ctx)?;
            let index = eval(index, ctx)?.0;
            (access(base, filtered, &index), filtered)
        }
        Expr::Star(base) => {
            let (base, _) = eval(base, ctx)?;
            let items = match base {
                Cow::Borrowed(Value::Array(_)) | Cow::Owned(Value::Array(_)) => base,
                Cow::Borrowed(Value::Object(m)) => Cow::Owned(Value::Array(m.values().cloned().collect())),
                Cow::Owned(Value::Object(m)) => {
                    Cow::Owned(Value::Array(m.into_iter().map(|(_, v)| v).collect()))
                }
                _ => Cow::Owned(Value::Array(Vec::new())),
            };
            (items, true)
        }
        Expr::Not(inner) => (Cow::Owned(Value::Bool(!is_truthy(&eval(inner, ctx)?.0))), false),
        Expr::Bin(BinOp::And, left, right) => {
            let left = eval(left, ctx)?;
            if is_truthy(&left.0) { (eval(right, ctx)?.0, false) } else { (left.0, false) }
        }
        Expr::Bin(BinOp::Or, left, right) => {
            let left = eval(left, ctx)?;
            if is_truthy(&left.0) { (left.0, false) } else { (eval(right, ctx)?.0, false) }
        }
        Expr::Bin(op, left, right) => {
            let left = eval(left, ctx)?.0;
            let right = eval(right, ctx)?.0;
            let result = match op {
                BinOp::Eq => loose_eq(&left, &right),
                BinOp::Ne => !loose_eq(&left, &right),
                BinOp::Lt => compare(&left, &right) == Some(Ordering::Less),
                BinOp::Le => {
                    matches!(compare(&left, &right), Some(Ordering::Less | Ordering::Equal))
                }
                BinOp::Gt => compare(&left, &right) == Some(Ordering::Greater),
                BinOp::Ge => {
                    matches!(compare(&left, &right), Some(Ordering::Greater | Ordering::Equal))
                }
                BinOp::And | BinOp::Or => unreachable!("handled above"),
            };
            (Cow::Owned(Value::Bool(result)), false)
        }
        Expr::Call(name, args, pos) => (Cow::Owned(call(name, args, *pos, ctx)?), false),
    })
}

fn access<'a>(base: Cow<'a, Value>, filtered: bool, key: &Value) -> Cow<'a, Value> {
    if filtered {
        let items = match base {
            Cow::Borrowed(Value::Array(items)) => {
                items.iter().map(|v| index_ref(v, key)).filter(|v| !v.is_null()).cloned().collect()
            }
            Cow::Owned(Value::Array(items)) => {
                items.into_iter().map(|v| index_ref(&v, key).clone()).filter(|v| !v.is_null()).collect()
            }
            _ => Vec::new(),
        };
        return Cow::Owned(Value::Array(items));
    }
    match base {
        Cow::Borrowed(v) => Cow::Borrowed(index_ref(v, key)),
        Cow::Owned(v) => Cow::Owned(index_ref(&v, key).clone()),
    }
}

/// `value[key]`, with the runner's rules: property names ignore case and a
/// missing member is null, never an error.
fn index_ref<'a>(value: &'a Value, key: &Value) -> &'a Value {
    match (value, key) {
        (Value::Object(map), Value::String(name)) => lookup(map, name),
        (Value::Object(map), other) if !other.is_null() => lookup(map, &to_display(other)),
        (Value::Array(items), key) => match to_number(key) {
            n if n >= 0.0 && n.fract() == 0.0 => items.get(n as usize).unwrap_or(&NULL),
            _ => &NULL,
        },
        _ => &NULL,
    }
}

fn lookup<'a>(map: &'a Map<String, Value>, name: &str) -> &'a Value {
    map.get(name)
        .or_else(|| map.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v))
        .unwrap_or(&NULL)
}

/// A JSON number that prints as `3` rather than `3.0` when it is whole.
pub fn num(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        Value::from(n as i64)
    } else {
        serde_json::Number::from_f64(n).map_or(Value::Null, Value::Number)
    }
}

pub fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn to_number(v: &Value) -> f64 {
    match v {
        Value::Null => 0.0,
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) if s.trim().is_empty() => 0.0,
        Value::String(s) => parse_number(s).unwrap_or(f64::NAN),
        Value::Array(_) | Value::Object(_) => f64::NAN,
    }
}

/// How a value reads when it lands in a string: `format`, `join`, an
/// interpolated `${{ }}`.
pub fn to_display(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => format_number(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => s.clone(),
        Value::Array(_) => "Array".to_string(),
        Value::Object(_) => "Object".to_string(),
    }
}

fn format_number(n: f64) -> String {
    if n.is_nan() {
        "NaN".to_string()
    } else if n.is_infinite() {
        if n > 0.0 { "Infinity".to_string() } else { "-Infinity".to_string() }
    } else if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        // 15 significant digits, like the runner's "G15".
        let s = format!("{n:.15e}");
        let parsed: f64 = s.parse().unwrap_or(n);
        format!("{parsed}")
    }
}

/// `==` as the runner defines it: same types compare directly (strings
/// ignoring case), different types are coerced to numbers first.
pub fn loose_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::String(x), Value::String(y)) => eq_ignore_case(x, y),
        (Value::Number(_), Value::Number(_)) => to_number(a) == to_number(b),
        // Objects and arrays are only equal to themselves.
        (Value::Array(_), Value::Array(_)) | (Value::Object(_), Value::Object(_)) => std::ptr::eq(a, b),
        (Value::Array(_) | Value::Object(_), _) | (_, Value::Array(_) | Value::Object(_)) => false,
        _ => to_number(a) == to_number(b),
    }
}

fn compare(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::String(x), Value::String(y)) => Some(x.to_uppercase().cmp(&y.to_uppercase())),
        (Value::Array(_) | Value::Object(_), _) | (_, Value::Array(_) | Value::Object(_)) => None,
        _ => to_number(a).partial_cmp(&to_number(b)),
    }
}

fn eq_ignore_case(a: &str, b: &str) -> bool {
    a == b || a.to_uppercase() == b.to_uppercase()
}

fn call(name: &str, args: &[Expr], pos: usize, ctx: &Contexts) -> Result<Value, ExprError> {
    let lower = name.to_ascii_lowercase();
    let arity = |min: usize, max: usize| {
        if args.len() < min || args.len() > max {
            let expected = if min == max {
                format!("{min}")
            } else if max == usize::MAX {
                format!("at least {min}")
            } else {
                format!("{min} to {max}")
            };
            Err(ExprError::new(format!("{name}() takes {expected} argument(s), got {}", args.len()), pos))
        } else {
            Ok(())
        }
    };
    let arg = |i: usize| evaluate(&args[i], ctx);

    Ok(match lower.as_str() {
        "success" => {
            arity(0, 0)?;
            Value::Bool(ctx.status == Status::Success)
        }
        "failure" => {
            arity(0, 0)?;
            Value::Bool(ctx.status == Status::Failure)
        }
        "cancelled" => {
            arity(0, 0)?;
            Value::Bool(ctx.status == Status::Cancelled)
        }
        "always" => {
            arity(0, 0)?;
            Value::Bool(true)
        }
        "contains" => {
            arity(2, 2)?;
            let (haystack, needle) = (arg(0)?, arg(1)?);
            Value::Bool(match &haystack {
                Value::Array(items) => items.iter().any(|item| loose_eq(item, &needle)),
                Value::Object(_) => false,
                other => to_display(other).to_uppercase().contains(&to_display(&needle).to_uppercase()),
            })
        }
        "startswith" => {
            arity(2, 2)?;
            let (text, prefix) = (to_display(&arg(0)?), to_display(&arg(1)?));
            Value::Bool(text.to_uppercase().starts_with(&prefix.to_uppercase()))
        }
        "endswith" => {
            arity(2, 2)?;
            let (text, suffix) = (to_display(&arg(0)?), to_display(&arg(1)?));
            Value::Bool(text.to_uppercase().ends_with(&suffix.to_uppercase()))
        }
        "format" => {
            arity(1, usize::MAX)?;
            let template = to_display(&arg(0)?);
            let values =
                (1..args.len()).map(|i| arg(i).map(|v| to_display(&v))).collect::<Result<Vec<_>, _>>()?;
            Value::String(format(&template, &values).map_err(|m| ExprError::new(m, pos))?)
        }
        "join" => {
            arity(1, 2)?;
            let separator = if args.len() == 2 { to_display(&arg(1)?) } else { ",".to_string() };
            Value::String(match arg(0)? {
                Value::Array(items) => items.iter().map(to_display).collect::<Vec<_>>().join(&separator),
                other => to_display(&other),
            })
        }
        "tojson" => {
            arity(1, 1)?;
            Value::String(serde_json::to_string_pretty(&arg(0)?).unwrap_or_default())
        }
        "fromjson" => {
            arity(1, 1)?;
            let text = to_display(&arg(0)?);
            if text.trim().is_empty() {
                return Err(ExprError::new("fromJSON() got an empty string", pos));
            }
            serde_json::from_str(&text)
                .map_err(|e| ExprError::new(format!("fromJSON() got invalid JSON: {e}"), pos))?
        }
        "hashfiles" => {
            arity(1, usize::MAX)?;
            let Some(root) = &ctx.workspace else {
                return Err(ExprError::new("hashFiles() is not available here", pos));
            };
            let patterns =
                (0..args.len()).map(|i| arg(i).map(|v| to_display(&v))).collect::<Result<Vec<_>, _>>()?;
            Value::String(
                crate::glob::hash_files(root, &patterns)
                    .map_err(|e| ExprError::new(format!("hashFiles() failed: {e}"), pos))?,
            )
        }
        "case" => {
            // case(pred1, value1, pred2, value2, ..., default)
            if args.len() < 3 || args.len().is_multiple_of(2) {
                return Err(ExprError::new("case() takes predicate/value pairs followed by a default", pos));
            }
            for pair in args[..args.len() - 1].chunks(2) {
                if is_truthy(&evaluate(&pair[0], ctx)?) {
                    return evaluate(&pair[1], ctx);
                }
            }
            arg(args.len() - 1)?
        }
        _ => return Err(ExprError::new(format!("unrecognized function: '{name}'"), pos)),
    })
}

fn format(template: &str, values: &[String]) -> Result<String, String> {
    let chars: Vec<char> = template.chars().collect();
    let mut out = String::with_capacity(template.len());
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '{' if chars.get(i + 1) == Some(&'{') => {
                out.push('{');
                i += 2;
            }
            '}' if chars.get(i + 1) == Some(&'}') => {
                out.push('}');
                i += 2;
            }
            '{' => {
                let close = chars[i..]
                    .iter()
                    .position(|c| *c == '}')
                    .ok_or_else(|| format!("format() string is invalid: '{template}'"))?;
                let index: String = chars[i + 1..i + close].iter().collect();
                let index: usize =
                    index.trim().parse().map_err(|_| format!("format() string is invalid: '{template}'"))?;
                let value = values.get(index).ok_or_else(|| {
                    format!("format() references argument {index} but only {} given", values.len())
                })?;
                out.push_str(value);
                i += close + 1;
            }
            '}' => return Err(format!("format() string is invalid: '{template}'")),
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::super::parse;
    use super::*;
    use serde_json::json;

    fn ctx() -> Contexts {
        Contexts::default()
            .with(
                "github",
                json!({
                    "ref": "refs/heads/main",
                    "event_name": "push",
                    "event": {"commits": [{"message": "one", "id": 1}, {"message": "two"}]},
                }),
            )
            .with("matrix", json!({"os": "ubuntu-latest", "node-version": 20, "exp": true}))
            .with("env", json!({"EMPTY": "", "N": "12"}))
    }

    fn run(src: &str) -> Value {
        evaluate(&parse(src).unwrap(), &ctx()).unwrap()
    }

    #[test]
    fn property_access() {
        assert_eq!(run("github.ref"), json!("refs/heads/main"));
        assert_eq!(run("GitHub.Event_Name"), json!("push"));
        assert_eq!(run("github['ref']"), json!("refs/heads/main"));
        assert_eq!(run("github.nope.deeper"), json!(null));
        assert_eq!(run("matrix.node-version"), json!(20));
        assert_eq!(run("github.event.commits[1].message"), json!("two"));
        assert_eq!(run("github.event.commits[9]"), json!(null));
    }

    #[test]
    fn star_filter() {
        assert_eq!(run("github.event.commits.*.message"), json!(["one", "two"]));
        assert_eq!(run("github.event.commits.*.id"), json!([1]));
        assert_eq!(run("join(github.event.commits.*.message, ' | ')"), json!("one | two"));
        assert_eq!(run("contains(matrix.*, 20)"), json!(true));
    }

    #[test]
    fn comparison_coercion() {
        assert_eq!(run("'ABC' == 'abc'"), json!(true));
        assert_eq!(run("env.N == 12"), json!(true));
        assert_eq!(run("null == 0"), json!(true));
        assert_eq!(run("true == 1"), json!(true));
        assert_eq!(run("'' == 0"), json!(true));
        assert_eq!(run("'x' == 0"), json!(false));
        assert_eq!(run("'x' != 0"), json!(true));
        assert_eq!(run("env.N > 3"), json!(true));
        assert_eq!(run("'a' < 'B'"), json!(true));
        assert_eq!(run("github == github"), json!(true));
        assert_eq!(run("fromJSON('[1]') == fromJSON('[1]')"), json!(false));
    }

    #[test]
    fn logic_returns_operands() {
        assert_eq!(run("env.EMPTY || 'fallback'"), json!("fallback"));
        assert_eq!(run("matrix.exp && 'yes' || 'no'"), json!("yes"));
        assert_eq!(run("!matrix.exp && 'yes' || 'no'"), json!("no"));
        assert_eq!(run("!env.EMPTY"), json!(true));
    }

    #[test]
    fn functions() {
        assert_eq!(run("startsWith(github.ref, 'REFS/heads/')"), json!(true));
        assert_eq!(run("endsWith(github.ref, '/main')"), json!(true));
        assert_eq!(run("contains('Hello', 'ell')"), json!(true));
        assert_eq!(run("contains(fromJSON('[\"a\",\"b\"]'), 'B')"), json!(true));
        assert_eq!(run("format('{0}-{1} {{x}}', 'a', 2)"), json!("a-2 {x}"));
        assert_eq!(run("join(fromJSON('[1,2,3]'))"), json!("1,2,3"));
        assert_eq!(run("fromJSON('{\"a\": {\"b\": 2}}').a.b"), json!(2));
        assert_eq!(run("toJSON(matrix.exp)"), json!("true"));
        assert_eq!(run("toJSON(fromJSON('{\"a\":1}'))"), json!("{\n  \"a\": 1\n}"));
        assert_eq!(run("case(false, 'a', matrix.exp, 'b', 'c')"), json!("b"));
        assert_eq!(run("case(false, 'a', 'c')"), json!("c"));
    }

    #[test]
    fn status_functions() {
        let mut c = ctx();
        let eval = |c: &Contexts, s: &str| evaluate(&parse(s).unwrap(), c).unwrap();
        assert_eq!(eval(&c, "success()"), json!(true));
        c.status = Status::Failure;
        assert_eq!(eval(&c, "success()"), json!(false));
        assert_eq!(eval(&c, "failure()"), json!(true));
        assert_eq!(eval(&c, "always()"), json!(true));
        c.status = Status::Cancelled;
        assert_eq!(eval(&c, "cancelled()"), json!(true));
    }

    #[test]
    fn errors() {
        let err = |s: &str| evaluate(&parse(s).unwrap(), &ctx()).unwrap_err().message;
        assert!(err("nope.x").contains("unrecognized named-value"));
        assert!(err("nope()").contains("unrecognized function"));
        assert!(err("contains('a')").contains("argument"));
        assert!(err("fromJSON('{')").contains("invalid JSON"));
        assert!(err("format('{1}', 'a')").contains("argument 1"));
        assert!(err("hashFiles('**')").contains("not available"));
    }

    #[test]
    fn display() {
        assert_eq!(to_display(&json!(1.0)), "1");
        assert_eq!(to_display(&json!(3.5)), "3.5");
        assert_eq!(to_display(&json!(null)), "");
        assert_eq!(to_display(&json!([1])), "Array");
        assert_eq!(to_display(&num(0.1 + 0.2)), "0.3");
    }
}
