//! Bounded parsing of client-supplied YAML/JSON manifests.
//!
//! YAML aliases can expand a small document into a very large value, so the size of the
//! result is limited while it is being built rather than after parsing. The same applies to
//! nesting, which only the parser can measure reliably (quotes, comments, block scalars).

use std::cell::Cell;
use std::fmt;

use serde::de::{DeserializeSeed, Deserializer, Error, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

/// Maximum nesting of lists and mappings, counting the document itself as one level.
const MAX_DEPTH: usize = 32;
/// Maximum number of scalars, lists and mappings in a parsed manifest.
const MAX_NODES: usize = 50_000;
/// Maximum total size of the strings and keys in a parsed manifest.
const MAX_STRING_BYTES: usize = 1024 * 1024;

/// Parses one manifest, refusing documents that expand beyond the limits.
pub(crate) fn parse(text: &str) -> Result<Value, String> {
    let budget = Budget {
        nodes: Cell::new(MAX_NODES),
        bytes: Cell::new(MAX_STRING_BYTES),
    };
    BoundedValue {
        budget: &budget,
        depth: 1,
    }
    .deserialize(serde_yaml::Deserializer::from_str(text))
    .map_err(|error| error.to_string())
}

struct Budget {
    nodes: Cell<usize>,
    bytes: Cell<usize>,
}

impl Budget {
    fn take_node<E: Error>(&self) -> Result<(), E> {
        take(&self.nodes, 1, "manifest has too many values")
    }

    fn take_bytes<E: Error>(&self, count: usize) -> Result<(), E> {
        take(&self.bytes, count, "manifest strings are too large")
    }
}

fn take<E: Error>(remaining: &Cell<usize>, count: usize, message: &str) -> Result<(), E> {
    let left = remaining
        .get()
        .checked_sub(count)
        .ok_or_else(|| E::custom(message))?;
    remaining.set(left);
    Ok(())
}

#[derive(Clone, Copy)]
struct BoundedValue<'a> {
    budget: &'a Budget,
    depth: usize,
}

impl BoundedValue<'_> {
    fn child(self) -> Self {
        Self {
            depth: self.depth + 1,
            ..self
        }
    }
}

impl<'de> DeserializeSeed<'de> for BoundedValue<'_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        if self.depth > MAX_DEPTH {
            return Err(D::Error::custom(format!(
                "manifest nesting exceeds {MAX_DEPTH} levels"
            )));
        }
        self.budget.take_node()?;
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for BoundedValue<'_> {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a YAML or JSON value")
    }

    fn visit_bool<E: Error>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E: Error>(self, value: i64) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_u64<E: Error>(self, value: u64) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_f64<E: Error>(self, value: f64) -> Result<Value, E> {
        Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| E::custom("manifest numbers must be finite"))
    }

    fn visit_str<E: Error>(self, value: &str) -> Result<Value, E> {
        self.budget.take_bytes(value.len())?;
        Ok(Value::String(value.to_owned()))
    }

    fn visit_unit<E: Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_none<E: Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        deserializer.deserialize_any(self)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut access: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = access.next_element_seed(self.child())? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Value, A::Error> {
        let mut map = Map::new();
        while let Some(key) = access.next_key::<String>()? {
            self.budget.take_bytes(key.len())?;
            map.insert(key, access.next_value_seed(self.child())?);
        }
        Ok(Value::Object(map))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifests_parse_like_plain_yaml() {
        let text = "kind: ConfigMap\ndata:\n  1: \"x\"\n  on: 'true'\nlist: [1, -2, 1.5, true, null, a]\nbase: &b {k: v}\ncopy: *b\n";
        let expected: Value = serde_yaml::from_str(text).expect("yaml");
        assert_eq!(parse(text).expect("bounded"), expected);
        assert_eq!(
            parse(r#"{"spec":{"replicas":3}}"#).expect("json"),
            serde_json::json!({"spec": {"replicas": 3}})
        );
        assert!(parse("a: [").is_err());
    }

    #[test]
    fn nesting_is_measured_on_the_document_structure() {
        let nested = |levels: usize| format!("{}0{}", "[".repeat(levels), "]".repeat(levels));
        assert!(parse(&nested(MAX_DEPTH - 1)).is_ok());
        // An apostrophe in a comment or plain scalar does not hide the nesting after it.
        for prefix in ["# don't\n", "note: don't\nvalue: "] {
            let error = parse(&format!("{prefix}{}", nested(MAX_DEPTH + 1))).expect_err("deep");
            assert!(error.contains("nesting exceeds"), "{error}");
        }
        assert!(parse(&"[".repeat(128 * 1024)).is_err());
        // Brackets inside text are data, not nesting.
        let block = format!("data:\n  config.json: |\n    {}\n", nested(64));
        assert!(parse(&block).is_ok());
    }

    #[test]
    fn non_finite_numbers_are_rejected() {
        for number in [".nan", ".inf", "-.inf"] {
            assert!(parse(&format!("value: {number}")).is_err());
        }
    }

    #[test]
    fn alias_expansion_is_bounded() {
        let mut nodes = "a0: &a0 [x, x, x, x, x, x, x, x, x, x]\n".to_owned();
        for level in 1..6 {
            let previous = vec![format!("*a{}", level - 1); 10].join(", ");
            nodes.push_str(&format!("a{level}: &a{level} [{previous}]\n"));
        }
        assert!(parse(&nodes).is_err());

        let text = format!(
            "a: &a {}\nb: [{}]\n",
            "x".repeat(60_000),
            vec!["*a"; 100].join(", ")
        );
        assert!(
            parse(&text)
                .expect_err("oversized strings")
                .contains("manifest strings are too large")
        );
    }
}
