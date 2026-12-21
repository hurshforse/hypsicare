//! Tool parameters: one declaration produces both the JSON Schema advertised in `tools/list` and the
//! validation applied to `tools/call`, so the two cannot drift apart.
//!
//! Every schema is a closed object (`additionalProperties: false`). Unknown keys, wrong types, values out
//! of range and over-long strings are refused before any tool code runs.

use serde_json::{Map, Value, json};

/// The type of one parameter.
#[derive(Debug, Clone, Copy)]
pub enum Kind {
    /// A string of at most `max` characters.
    Text {
        /// Maximum length in characters.
        max: usize,
    },
    /// An integer within `min..=max`.
    Int {
        /// Smallest accepted value.
        min: i64,
        /// Largest accepted value.
        max: i64,
    },
    /// A boolean.
    Flag,
    /// One of a fixed set of strings (case-insensitive on input, normalised to the listed spelling).
    Choice(&'static [&'static str]),
    /// A list of strings, optionally each from a fixed set.
    List {
        /// Maximum number of items.
        max_items: usize,
        /// Allowed values, or any short string when `None`.
        choices: Option<&'static [&'static str]>,
    },
    /// A nested closed object.
    Object(&'static [Param]),
}

/// One declared parameter.
#[derive(Debug, Clone, Copy)]
pub struct Param {
    /// Name.
    pub name: &'static str,
    /// Type.
    pub kind: Kind,
    /// Must be present.
    pub required: bool,
    /// Description shown to the model.
    pub doc: &'static str,
}

impl Param {
    /// An optional parameter.
    #[must_use]
    pub const fn opt(name: &'static str, kind: Kind, doc: &'static str) -> Self {
        Self { name, kind, required: false, doc }
    }

    /// A required parameter.
    #[must_use]
    pub const fn req(name: &'static str, kind: Kind, doc: &'static str) -> Self {
        Self { name, kind, required: true, doc }
    }
}

/// Longest string accepted for a [`Kind::List`] item.
pub const MAX_ITEM_CHARS: usize = 200;

/// The JSON Schema of a parameter list.
#[must_use]
pub fn schema(params: &[Param]) -> Value {
    let mut props = Map::new();
    let mut required = Vec::new();
    for p in params {
        let mut s = kind_schema(&p.kind);
        if let Value::Object(o) = &mut s {
            o.insert("description".into(), Value::String(p.doc.into()));
        }
        props.insert(p.name.into(), s);
        if p.required {
            required.push(Value::String(p.name.into()));
        }
    }
    json!({"type": "object", "properties": props, "required": required, "additionalProperties": false})
}

fn kind_schema(k: &Kind) -> Value {
    match k {
        Kind::Text { max } => json!({"type": "string", "maxLength": max}),
        Kind::Int { min, max } => json!({"type": "integer", "minimum": min, "maximum": max}),
        Kind::Flag => json!({"type": "boolean"}),
        Kind::Choice(c) => json!({"type": "string", "enum": c}),
        Kind::List { max_items, choices } => {
            let items = match choices {
                Some(c) => json!({"type": "string", "enum": c}),
                None => json!({"type": "string", "maxLength": MAX_ITEM_CHARS}),
            };
            json!({"type": "array", "items": items, "maxItems": max_items})
        }
        Kind::Object(params) => schema(params),
    }
}

/// Validated arguments with typed getters.
#[derive(Debug, Clone, Default)]
pub struct Args(Map<String, Value>);

impl Args {
    /// Text value.
    #[must_use]
    pub fn str(&self, k: &str) -> Option<&str> {
        self.0.get(k).and_then(Value::as_str)
    }
    /// Integer value.
    #[must_use]
    pub fn int(&self, k: &str) -> Option<i64> {
        self.0.get(k).and_then(Value::as_i64)
    }
    /// Boolean value.
    #[must_use]
    pub fn flag(&self, k: &str) -> Option<bool> {
        self.0.get(k).and_then(Value::as_bool)
    }
    /// String list (empty when absent).
    #[must_use]
    pub fn list(&self, k: &str) -> Vec<&str> {
        self.0
            .get(k)
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default()
    }
    /// Nested object.
    #[must_use]
    pub fn object(&self, k: &str) -> Option<Args> {
        self.0.get(k).and_then(Value::as_object).map(|o| Args(o.clone()))
    }
    /// Canonical text of the arguments without the pagination fields (what a cursor is bound to).
    #[must_use]
    pub fn digest_text(&self) -> String {
        let mut m = self.0.clone();
        m.remove("cursor");
        m.remove("limit");
        Value::Object(m).to_string()
    }
    /// The raw map (for audit summaries).
    #[must_use]
    pub fn raw(&self) -> &Map<String, Value> {
        &self.0
    }
}

/// Validates `args` against `params`.
///
/// # Errors
/// A short message naming the offending parameter.
pub fn validate(params: &[Param], args: &Value) -> Result<Args, String> {
    let obj = match args {
        Value::Null => Map::new(),
        Value::Object(o) => o.clone(),
        _ => return Err("arguments must be an object".into()),
    };
    let mut out = Map::new();
    for (k, v) in &obj {
        let Some(p) = params.iter().find(|p| p.name == k) else {
            // The client's own string is deliberately not echoed: error text passes through redaction, and an
            // echoed value would let a client test guesses against a placeholder.
            return Err(format!(
                "unknown argument; accepted arguments: {}",
                params.iter().map(|p| p.name).collect::<Vec<_>>().join(", ")
            ));
        };
        out.insert(k.clone(), check(p, v)?);
    }
    for p in params {
        if p.required && !out.contains_key(p.name) {
            return Err(format!("missing required argument `{}`", p.name));
        }
    }
    Ok(Args(out))
}

fn check(p: &Param, v: &Value) -> Result<Value, String> {
    let bad = |why: &str| Err(format!("argument `{}` {why}", p.name));
    match (&p.kind, v) {
        (Kind::Text { max }, Value::String(s)) => {
            if s.chars().count() > *max {
                return bad("is too long");
            }
            Ok(v.clone())
        }
        (Kind::Int { min, max }, Value::Number(n)) => match n.as_i64() {
            Some(i) if i >= *min && i <= *max => Ok(v.clone()),
            Some(_) => bad(&format!("must be between {min} and {max}")),
            None => bad("must be an integer"),
        },
        (Kind::Flag, Value::Bool(_)) => Ok(v.clone()),
        (Kind::Choice(choices), Value::String(s)) => match choices.iter().find(|c| c.eq_ignore_ascii_case(s)) {
            Some(c) => Ok(Value::String((*c).to_string())),
            None => bad(&format!("must be one of: {}", choices.join(", "))),
        },
        (Kind::List { max_items, choices }, Value::Array(items)) => {
            if items.len() > *max_items {
                return bad("has too many items");
            }
            let mut out = Vec::new();
            for it in items {
                let Value::String(s) = it else { return bad("must contain only strings") };
                match choices {
                    Some(c) => match c.iter().find(|x| x.eq_ignore_ascii_case(s)) {
                        Some(x) => out.push(Value::String((*x).to_string())),
                        None => return bad(&format!("items must be one of: {}", c.join(", "))),
                    },
                    None => {
                        if s.chars().count() > MAX_ITEM_CHARS {
                            return bad("has an over-long item");
                        }
                        out.push(it.clone());
                    }
                }
            }
            Ok(Value::Array(out))
        }
        (Kind::Object(inner), Value::Object(_)) => {
            let a = validate(inner, v).map_err(|e| format!("argument `{}`: {e}", p.name))?;
            Ok(Value::Object(a.0))
        }
        _ => bad("has the wrong type"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &[Param] = &[
        Param::req("n", Kind::Int { min: 1, max: 5 }, "n"),
        Param::opt("s", Kind::Text { max: 3 }, "s"),
        Param::opt("c", Kind::Choice(&["Error", "Warning"]), "c"),
        Param::opt("l", Kind::List { max_items: 2, choices: Some(&["a", "b"]) }, "l"),
    ];

    #[test]
    fn validation() {
        assert!(validate(P, &json!({"n": 3})).is_ok());
        assert!(validate(P, &json!({})).is_err());
        assert!(validate(P, &json!({"n": 9})).is_err());
        assert!(validate(P, &json!({"n": 1.5})).is_err());
        assert!(validate(P, &json!({"n": 1, "x": 1})).is_err());
        assert!(validate(P, &json!({"n": 1, "s": "abcd"})).is_err());
        assert_eq!(validate(P, &json!({"n": 1, "c": "error"})).unwrap().str("c"), Some("Error"));
        assert!(validate(P, &json!({"n": 1, "l": ["a", "z"]})).is_err());
        assert!(validate(P, &json!({"n": 1, "l": ["a", "b", "a"]})).is_err());
        assert!(validate(P, &json!([1])).is_err());
    }
}
