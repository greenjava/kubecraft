//! Bounded parsing of YAML/JSON manifests.
//!
//! YAML aliases can expand a small document into a very large value, so the size of the
//! result is limited while it is being built rather than after parsing. The same applies to
//! nesting, which only the parser can measure reliably (quotes, comments, block scalars).

use std::cell::Cell;
use std::fmt;

use serde::de::{DeserializeSeed, Deserializer, Error, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

/// Bounds of a parsed manifest.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum nesting of lists and mappings, counting the document itself as one level.
    pub depth: usize,
    /// Maximum number of scalars, lists and mappings, over all documents.
    pub nodes: usize,
    /// Maximum total size of the strings and keys, over all documents.
    pub string_bytes: usize,
    /// Refuse a key set twice, where the last value would silently win, and merge keys
    /// (`<<`), which would be sent as they are.
    pub strict_keys: bool,
}

/// Parses one manifest, refusing documents that expand beyond the limits.
pub fn parse(text: &str, limits: &Limits) -> Result<Value, String> {
    BoundedValue {
        budget: &Budget::new(limits),
        depth: 1,
    }
    .deserialize(serde_yaml::Deserializer::from_str(text))
    .map_err(|error| error.to_string())
}

/// Parses a stream of documents separated by `---`. Empty documents are left out, and the
/// limits apply to the whole stream. Each value comes with its one-based position.
pub fn parse_documents(
    text: &str,
    limits: &Limits,
    max_documents: usize,
) -> Result<Vec<(usize, Value)>, String> {
    let budget = Budget::new(limits);
    let mut documents = Vec::new();
    for (index, document) in serde_yaml::Deserializer::from_str(text).enumerate() {
        let number = index + 1;
        let value = BoundedValue {
            budget: &budget,
            depth: 1,
        }
        .deserialize(document)
        .map_err(|error| format!("document {number}: {error}"))?;
        if value.is_null() {
            continue;
        }
        if documents.len() == max_documents {
            return Err(format!("more than {max_documents} documents"));
        }
        documents.push((number, value));
    }
    Ok(documents)
}

struct Budget {
    depth: usize,
    nodes: Cell<usize>,
    bytes: Cell<usize>,
    strict_keys: bool,
}

impl Budget {
    fn new(limits: &Limits) -> Self {
        Self {
            depth: limits.depth,
            nodes: Cell::new(limits.nodes),
            bytes: Cell::new(limits.string_bytes),
            strict_keys: limits.strict_keys,
        }
    }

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
        if self.depth > self.budget.depth {
            return Err(D::Error::custom(format!(
                "manifest nesting exceeds {} levels",
                self.budget.depth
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
            if self.budget.strict_keys {
                if key == "<<" {
                    return Err(A::Error::custom("YAML merge keys (`<<`) are not supported"));
                }
                if map.contains_key(&key) {
                    return Err(A::Error::custom(format!("key `{key}` is set twice")));
                }
            }
            map.insert(key, access.next_value_seed(self.child())?);
        }
        Ok(Value::Object(map))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX_DEPTH: usize = 32;
    const LIMITS: Limits = Limits {
        depth: MAX_DEPTH,
        nodes: 50_000,
        string_bytes: 1024 * 1024,
        strict_keys: false,
    };

    fn parse(text: &str) -> Result<Value, String> {
        super::parse(text, &LIMITS)
    }

    #[test]
    fn documents_are_split_outside_of_text() {
        let text =
            "# only a comment\n---\na: |\n  x\n  ---\n  y\n---\n---\nb: '--- '\n...\n---\nc: 1\n";
        let documents = parse_documents(text, &LIMITS, 3).expect("documents");
        let values: Vec<_> = documents.iter().map(|(_, value)| value.clone()).collect();
        assert_eq!(
            values,
            [
                serde_json::json!({"a": "x\n---\ny\n"}),
                serde_json::json!({"b": "--- "}),
                serde_json::json!({"c": 1}),
            ]
        );
        assert!(parse_documents(text, &LIMITS, 2).is_err());
        assert!(parse_documents("", &LIMITS, 2).expect("empty").is_empty());
        let error = parse_documents("a: 1\n---\nb: [\n", &LIMITS, 5).expect_err("invalid");
        assert!(error.starts_with("document 2:"), "{error}");
    }

    #[test]
    fn documents_share_one_budget() {
        let limits = Limits { nodes: 5, ..LIMITS };
        assert!(parse_documents("[1, 2]\n---\n[1]\n", &limits, 5).is_ok());
        assert!(parse_documents("[1, 2]\n---\n[1, 2]\n", &limits, 5).is_err());
    }

    #[test]
    fn strict_keys_refuse_duplicates_and_merges() {
        let strict = Limits {
            strict_keys: true,
            ..LIMITS
        };
        for text in ["a: 1\na: 2\n", "base: &b {x: 1}\nc:\n  <<: *b\n"] {
            assert!(parse(text).is_ok(), "{text}");
            assert!(super::parse(text, &strict).is_err(), "{text}");
        }
    }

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
