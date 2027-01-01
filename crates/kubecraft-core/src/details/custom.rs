//! Details of custom resources. Their shape is only known to the cluster, so `spec`,
//! `status` and the other fields are shown as they are, flattened as far as it stays
//! readable.

use super::*;
use crate::custom::CustomKind;

/// Levels of nested objects shown as dotted names before the rest becomes a YAML block.
const MAX_DEPTH: usize = 3;
/// Most fields of one section; the YAML tab has all of them.
const MAX_FIELDS: usize = 150;
/// Longest list of short values shown side by side.
const MAX_CHIPS: usize = 12;
const MAX_CHIP_CHARS: usize = 60;

pub(super) fn describe_custom(sections: &mut Vec<DetailSection>, raw: &Value) {
    sections.push(conditions(raw));
    sections.push(fields("detail-spec", raw.get("spec"), &[]));
    sections.push(fields("detail-status", raw.get("status"), &["conditions"]));
    sections.push(fields(
        "detail-other-fields",
        Some(raw),
        &["apiVersion", "kind", "metadata", "spec", "status"],
    ));
}

fn conditions(raw: &Value) -> DetailSection {
    let mut section = DetailSection::with_table(
        "detail-conditions",
        &["col-type", "col-status", "col-reason", "detail-message"],
    );
    for condition in array(raw, &["status", "conditions"]) {
        let status = text_at(condition, &["status"]).unwrap_or_else(|| "—".to_owned());
        let kind = text_at(condition, &["type"]).unwrap_or_else(|| "—".to_owned());
        // Whether another condition is good news when it holds is not known.
        let tone = match (kind.as_str(), status.as_str()) {
            ("Ready" | "Available" | "Healthy" | "Synced", "True") => Tone::Success,
            ("Ready" | "Available" | "Healthy" | "Synced", "False") => Tone::Warning,
            _ => Tone::Normal,
        };
        section.row(vec![
            text(kind),
            DetailValue::Text(toned(status, tone)),
            text_or_dash(condition, &["reason"]),
            text(clipped(
                &text_at(condition, &["message"]).unwrap_or_else(|| "—".to_owned()),
            )),
        ]);
    }
    section
}

/// Shows `value`, except the fields called `skipped`.
fn fields(title: &'static str, value: Option<&Value>, skipped: &[&str]) -> DetailSection {
    let mut section = DetailSection::new(title);
    match value {
        Some(Value::Object(fields)) => {
            let complete = fields
                .iter()
                .filter(|(name, value)| {
                    // Conditions have their own table, unless they are something else.
                    !skipped.contains(&name.as_str())
                        || (name.as_str() == "conditions" && !value.is_array())
                })
                .all(|(name, value)| add(&mut section, name, value, 1));
            if !complete {
                section.push("detail-more-fields", DetailValue::Word("detail-see-yaml"));
            }
        }
        Some(Value::Null) | None => {}
        Some(other) => section.push("col-value", value_of(other)),
    }
    section
}

/// Adds `value` under `name`. Returns false once the section is full.
fn add(section: &mut DetailSection, name: &str, value: &Value, depth: usize) -> bool {
    if section.fields.len() >= MAX_FIELDS {
        return false;
    }
    match value {
        Value::Object(fields) if !fields.is_empty() && depth < MAX_DEPTH => fields
            .iter()
            .all(|(key, value)| add(section, &format!("{name}.{key}"), value, depth + 1)),
        _ => {
            section.push_named(name, value_of(value));
            true
        }
    }
}

fn value_of(value: &Value) -> DetailValue {
    match value {
        Value::Null => text("null"),
        Value::String(value) if value.is_empty() => text("\"\""),
        Value::String(value) if is_time(value) => DetailValue::Time(value.clone()),
        Value::String(value) if value.contains('\n') || value.len() > 240 => {
            DetailValue::Block(clipped(value.trim_end()))
        }
        Value::Array(items) if items.is_empty() => text("[]"),
        Value::Object(fields) if fields.is_empty() => text("{}"),
        Value::Array(items) => {
            let short: Option<Vec<String>> = items
                .iter()
                .take(MAX_ITEMS)
                .map(|item| scalar_text(item).map(|item| clipped(&item)))
                .collect();
            match short {
                Some(items)
                    if items.len() <= MAX_CHIPS
                        && items
                            .iter()
                            .all(|item| item.len() <= MAX_CHIP_CHARS && !item.contains('\n')) =>
                {
                    DetailValue::Chips(items.into_iter().map(plain).collect())
                }
                Some(items) => DetailValue::Items(items),
                None => yaml(value),
            }
        }
        Value::Object(_) => yaml(value),
        scalar => text(scalar_text(scalar).unwrap_or_default()),
    }
}

fn yaml(value: &Value) -> DetailValue {
    DetailValue::Block(clipped(crate::yaml_for_raw(value).trim_end()))
}

fn is_time(value: &str) -> bool {
    value.len() >= 20 && value.as_bytes()[4] == b'-' && value.parse::<Timestamp>().is_ok()
}

/// Describes an instance of `kind` with its events, like [`fetch_details`].
pub(crate) async fn fetch_custom_details(
    kubeconfig: Option<&Path>,
    context: &str,
    kind: &CustomKind,
    namespace: Option<&str>,
    name: &str,
    raw: Option<Value>,
) -> Result<DetailSnapshot, CoreError> {
    let load = async {
        let client = crate::custom::client(kubeconfig, context).await?;
        let raw = match raw {
            Some(raw) => raw,
            None => kind.get(client.clone(), namespace, name).await?,
        };
        Ok(DetailSnapshot {
            sections: describe(kind.page, &raw),
            related: Vec::new(),
            events: fetch_events(&client, &kind.kind, namespace, name, &raw).await,
        })
    };
    tokio::time::timeout(DETAILS_TIMEOUT, load)
        .await
        .unwrap_or_else(|_| Err(no_answer(name)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn described(raw: &Value) -> Vec<DetailSection> {
        describe("crd/example.test/widgets", raw)
    }

    fn section<'a>(sections: &'a [DetailSection], title: &'static str) -> &'a DetailSection {
        sections
            .iter()
            .find(|section| section.title == DetailLabel::Key(title))
            .unwrap_or_else(|| panic!("no section {title}"))
    }

    fn value<'a>(section: &'a DetailSection, name: &str) -> &'a DetailValue {
        section
            .fields
            .iter()
            .find(|field| field.label == DetailLabel::Name(name.to_owned()))
            .map_or_else(|| panic!("no field {name}"), |field| &field.value)
    }

    #[test]
    fn spec_and_status_stay_readable() {
        let sections = described(&json!({
            "apiVersion": "example.test/v1",
            "kind": "Widget",
            "metadata": { "name": "web" },
            "spec": {
                "replicas": 2,
                "paused": false,
                "issuerRef": { "name": "ca", "deep": { "deeper": { "a": 1 } } },
                "names": ["a", "b"],
                "rules": [{ "host": "a" }],
                "empty": {},
                "script": "one\ntwo"
            },
            "status": {
                "renewed": "2026-01-02T03:04:05Z",
                "conditions": [
                    { "type": "Ready", "status": "False", "reason": "Waiting", "message": "soon" }
                ]
            },
            "data": { "key": "value" }
        }));
        let spec = section(&sections, "detail-spec");
        assert_eq!(value(spec, "replicas"), &text("2"));
        assert_eq!(value(spec, "paused"), &text("false"));
        assert_eq!(value(spec, "issuerRef.name"), &text("ca"));
        assert_eq!(
            value(spec, "issuerRef.deep.deeper"),
            &DetailValue::Block("a: 1".to_owned())
        );
        assert_eq!(
            value(spec, "names"),
            &DetailValue::Chips(vec![plain("a"), plain("b")])
        );
        assert_eq!(
            value(spec, "rules"),
            &DetailValue::Block("- host: a".to_owned())
        );
        assert_eq!(value(spec, "empty"), &text("{}"));
        assert_eq!(
            value(spec, "script"),
            &DetailValue::Block("one\ntwo".to_owned())
        );
        let status = section(&sections, "detail-status");
        assert_eq!(status.fields.len(), 1, "conditions have their own table");
        assert!(matches!(value(status, "renewed"), DetailValue::Time(_)));
        let conditions = section(&sections, "detail-conditions");
        let table = conditions.table.as_ref().expect("a table");
        assert_eq!(
            table.rows[0][1],
            DetailValue::Text(toned("False", Tone::Warning))
        );
        let other = section(&sections, "detail-other-fields");
        assert_eq!(value(other, "data.key"), &text("value"));
    }

    #[test]
    fn odd_and_large_objects_are_handled() {
        let many: Map<String, Value> = (0..1_000)
            .map(|index| (format!("field{index}"), json!({ "a": 1, "b": 2 })))
            .collect();
        let sections = described(&json!({
            "metadata": { "name": "web" },
            "spec": many,
            "status": "fine"
        }));
        let spec = section(&sections, "detail-spec");
        assert_eq!(spec.fields.len(), MAX_FIELDS + 1);
        assert_eq!(
            spec.fields.last().map(|field| &field.label),
            Some(&DetailLabel::Key("detail-more-fields"))
        );
        assert_eq!(section(&sections, "detail-status").fields.len(), 1);

        let sections = described(&json!({ "metadata": { "name": "web" } }));
        assert_eq!(sections.len(), 1, "only the properties");
    }
}
