use serde_json::{Map, Value};

use crate::expr;

pub type Combination = Map<String, Value>;

/// Expands an evaluated `strategy.matrix` into its combinations, applying
/// `exclude` and `include` the way GitHub documents them.
pub fn expand(matrix: &Value) -> Result<Vec<Combination>, String> {
    let map = match matrix {
        Value::Null => return Ok(vec![Combination::new()]),
        Value::Object(map) => map,
        _ => return Err("'matrix' must be a mapping".to_string()),
    };

    let list = |key: &str| -> Result<Vec<&Combination>, String> {
        match map.get(key) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| item.as_object().ok_or(format!("every 'matrix.{key}' entry must be a mapping")))
                .collect(),
            Some(_) => Err(format!("'matrix.{key}' must be a list")),
        }
    };
    let includes = list("include")?;
    let excludes = list("exclude")?;

    let mut combinations: Vec<Combination> = Vec::new();
    let mut has_keys = false;
    for (key, values) in map.iter().filter(|(k, _)| *k != "include" && *k != "exclude") {
        let Value::Array(values) = values else {
            return Err(format!("'matrix.{key}' must be a list"));
        };
        if !has_keys {
            combinations.push(Combination::new());
            has_keys = true;
        }
        let mut next = Vec::with_capacity(combinations.len() * values.len());
        for base in &combinations {
            for value in values {
                let mut combination = base.clone();
                combination.insert(key.clone(), value.clone());
                next.push(combination);
            }
        }
        combinations = next;
    }

    combinations.retain(|combination| {
        !excludes
            .iter()
            .any(|exclude| exclude.iter().all(|(k, v)| combination.get(k).is_some_and(|c| same(c, v))))
    });

    // Includes only ever match against the values the matrix started with.
    let originals = combinations.clone();
    let mut added = Vec::new();
    for include in includes {
        let mut matched = false;
        for (combination, original) in combinations.iter_mut().zip(&originals) {
            let fits = include.iter().all(|(k, v)| original.get(k).is_none_or(|existing| same(existing, v)));
            if fits {
                matched = true;
                for (k, v) in include {
                    if !original.contains_key(k) {
                        combination.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        if !matched {
            added.push(include.clone());
        }
    }
    combinations.extend(added);

    if combinations.is_empty() && !has_keys {
        combinations.push(Combination::new());
    }
    Ok(combinations)
}

fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(a, b)| same(a, b)),
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same(v, w)))
        }
        _ => a == b,
    }
}

/// `build (ubuntu-latest, 20)`: the name GitHub gives a matrix job that
/// has no `name:` of its own.
pub fn combination_name(job: &str, combination: &Combination) -> String {
    fn leaves(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Array(items) => items.iter().for_each(|v| leaves(v, out)),
            Value::Object(map) => map.values().for_each(|v| leaves(v, out)),
            other => out.push(expr::to_display(other)),
        }
    }
    let mut values = Vec::new();
    combination.values().for_each(|v| leaves(v, &mut values));
    if values.is_empty() { job.to_string() } else { format!("{job} ({})", values.join(", ")) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(matrix: Value) -> Vec<Value> {
        expand(&matrix).unwrap().into_iter().map(Value::Object).collect()
    }

    #[test]
    fn product_in_definition_order() {
        assert_eq!(
            run(json!({"os": ["linux", "windows"], "node": [18, 20]})),
            vec![
                json!({"os": "linux", "node": 18}),
                json!({"os": "linux", "node": 20}),
                json!({"os": "windows", "node": 18}),
                json!({"os": "windows", "node": 20}),
            ]
        );
    }

    #[test]
    fn exclude_matches_partially() {
        assert_eq!(
            run(
                json!({"os": ["linux", "windows"], "node": [18, 20], "exclude": [{"os": "windows"}, {"os": "linux", "node": 18}]})
            ),
            vec![json!({"os": "linux", "node": 20})]
        );
    }

    /// The example from GitHub's documentation, with its documented result.
    #[test]
    fn include_follows_the_documented_example() {
        let result = run(json!({
            "fruit": ["apple", "pear"],
            "animal": ["cat", "dog"],
            "include": [
                {"color": "green"},
                {"color": "pink", "animal": "cat"},
                {"fruit": "apple", "shape": "circle"},
                {"fruit": "banana"},
                {"fruit": "banana", "animal": "cat"},
            ],
        }));
        assert_eq!(
            result,
            vec![
                json!({"fruit": "apple", "animal": "cat", "color": "pink", "shape": "circle"}),
                json!({"fruit": "apple", "animal": "dog", "color": "green", "shape": "circle"}),
                json!({"fruit": "pear", "animal": "cat", "color": "pink"}),
                json!({"fruit": "pear", "animal": "dog", "color": "green"}),
                json!({"fruit": "banana"}),
                json!({"fruit": "banana", "animal": "cat"}),
            ]
        );
    }

    #[test]
    fn include_only() {
        assert_eq!(
            run(json!({"include": [{"os": "linux", "target": "x"}, {"os": "mac"}]})),
            vec![json!({"os": "linux", "target": "x"}), json!({"os": "mac"})]
        );
    }

    #[test]
    fn edge_cases() {
        assert_eq!(run(Value::Null), vec![json!({})]);
        assert_eq!(run(json!({})), vec![json!({})]);
        assert!(run(json!({"os": []})).is_empty());
        assert!(expand(&json!({"os": "linux"})).is_err());
        assert!(expand(&json!([1])).is_err());
        assert!(expand(&json!({"include": [1]})).is_err());
    }

    #[test]
    fn names() {
        let combination = json!({"os": "linux", "node": 20, "cfg": {"a": true}});
        assert_eq!(combination_name("build", combination.as_object().unwrap()), "build (linux, 20, true)");
        assert_eq!(combination_name("build", &Combination::new()), "build");
    }
}
