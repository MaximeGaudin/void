//! The shape of a response without what it says: field names, types, URN
//! kinds and constants are kept; names, texts, ids, links, sizes and dates
//! are not. Saved when a response is not understood, and used as a fixture.

use std::collections::HashMap;

use serde_json::{Map, Value};

/// Fields holding a constant of the API, whose value matters.
const CONSTANT_FIELDS: &[&str] = &[
    "$type",
    "_type",
    "_recipeType",
    "callStatus",
    "categories",
    "category",
    "disabledFeature",
    "distance",
    "messageBodyRenderFormat",
    "notificationStatus",
    "state",
];

/// Date given to the most recent time of a response.
const LATEST: i64 = 1_750_000_000_000;
const FIRST_MILLIS: i64 = 1_000_000_000_000;

pub(super) fn shape(value: &Value) -> Value {
    let mut latest = 0;
    find_latest(value, &mut latest);
    Shaper {
        latest,
        ids: HashMap::new(),
    }
    .value("", value)
}

fn find_latest(value: &Value, latest: &mut i64) {
    match value {
        Value::Number(n) => *latest = (*latest).max(n.as_i64().unwrap_or(0)),
        Value::Array(items) => items.iter().for_each(|v| find_latest(v, latest)),
        Value::Object(map) => map.values().for_each(|v| find_latest(v, latest)),
        _ => {}
    }
}

struct Shaper {
    latest: i64,
    /// The same id gets the same replacement, so links between objects stay.
    ids: HashMap<String, usize>,
}

impl Shaper {
    fn value(&mut self, field: &str, value: &Value) -> Value {
        match value {
            Value::Null | Value::Bool(_) => value.clone(),
            Value::Number(n) => match n.as_i64() {
                Some(n) if n >= FIRST_MILLIS => (LATEST - (self.latest - n)).into(),
                Some(_) => 1.into(),
                None => 1.5.into(),
            },
            Value::String(s) => self.string(field, s).into(),
            Value::Array(items) => items.iter().map(|v| self.value(field, v)).collect(),
            Value::Object(map) => {
                let mut out = Map::new();
                for (key, value) in map {
                    let key = if is_field_name(key) { key } else { "redacted" };
                    out.insert(key.to_string(), self.value(key, value));
                }
                out.into()
            }
        }
    }

    fn string(&mut self, field: &str, s: &str) -> String {
        if s.starts_with("urn:") {
            return self.urn(s);
        }
        if CONSTANT_FIELDS.contains(&field) && is_field_name(s) {
            return s.to_string();
        }
        if s.starts_with("https://") || s.starts_with("http://") {
            return "https://redacted.invalid/".to_string();
        }
        if s.is_empty() { "" } else { "redacted" }.to_string()
    }

    /// Keep `urn:li:<kind>` at every level, replace the rest.
    fn urn(&mut self, urn: &str) -> String {
        let mut out = String::new();
        let mut before = "";
        for part in urn.split_inclusive([':', ',', '(', ')']) {
            let (text, separator) = match part.char_indices().next_back() {
                Some((i, ':' | ',' | '(' | ')')) => part.split_at(i),
                _ => (part, ""),
            };
            let keep = text.is_empty()
                || text == "urn"
                || (text == "li" && before == "urn")
                || (before == "li" && is_field_name(text));
            if keep {
                out.push_str(text);
            } else {
                let next = self.ids.len() + 1;
                let id = self.ids.entry(text.to_string()).or_insert(next);
                out.push_str(&format!("ID{id}"));
            }
            out.push_str(separator);
            before = text;
        }
        out
    }
}

/// Letters only (ids have digits), or a dotted type name.
fn is_field_name(s: &str) -> bool {
    (1..=100).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphabetic() || matches!(b, b'_' | b'$' | b'.' | b'*'))
}
