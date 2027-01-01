//! Line diff between two versions of a Kubernetes object, for reviewing a write.

use std::time::Duration;

use serde_json::Value;
use similar::{ChangeTag, TextDiff};

/// Unchanged lines kept around each change.
const CONTEXT_LINES: usize = 3;
/// Longest line shown; the rest is cut and reported through [`ObjectDiff::clipped`].
const MAX_LINE_CHARS: usize = 1000;
/// Time after which the diff settles for a coarser, still exact, result.
const DIFF_DEADLINE: Duration = Duration::from_millis(200);
const LAST_APPLIED_ANNOTATION: &str = "kubectl.kubernetes.io/last-applied-configuration";

/// What happened to a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Unchanged,
    Added,
    Removed,
}

impl LineKind {
    /// Text marker of the line, so that colour is never the only difference.
    pub fn marker(self) -> char {
        match self {
            Self::Unchanged => ' ',
            Self::Added => '+',
            Self::Removed => '-',
        }
    }
}

/// One row of a diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffRow {
    Line {
        kind: LineKind,
        /// One-based line number in the old text.
        old: Option<usize>,
        /// One-based line number in the new text.
        new: Option<usize>,
        text: String,
    },
    /// This many unchanged lines are left out here.
    Skipped(usize),
}

/// Diff of two objects rendered as YAML.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObjectDiff {
    pub rows: Vec<DiffRow>,
    pub added: usize,
    pub removed: usize,
    /// Whether a changed line was too long to be shown whole.
    pub clipped: bool,
}

impl ObjectDiff {
    /// Whether both objects are the same.
    pub fn is_empty(&self) -> bool {
        self.added == 0 && self.removed == 0
    }
}

/// Placeholders shown instead of Secret values. `previous` and `changed` must differ.
#[derive(Clone, Debug)]
pub struct SecretLabels {
    /// Same value on both sides.
    pub unchanged: String,
    /// Value being replaced.
    pub previous: String,
    /// Value replacing it.
    pub changed: String,
    /// Value of a key that exists on one side only.
    pub hidden: String,
}

/// Compares two objects as YAML. `old` is `None` for an object about to be created.
///
/// Values of Secrets are replaced with `labels`, while the names of their keys and whether
/// each one changed stay visible.
pub fn diff_objects(old: Option<&Value>, new: &Value, labels: &SecretLabels) -> ObjectDiff {
    let (old, new) = if old.is_some_and(is_secret) || is_secret(new) {
        (
            old.map(|old| mask_secret(old, Some(new), &labels.previous, labels)),
            mask_secret(new, old, &labels.changed, labels),
        )
    } else {
        (old.cloned(), new.clone())
    };
    let old = old.as_ref().map(crate::yaml_for_raw).unwrap_or_default();
    diff_lines(&old, &crate::yaml_for_raw(&new))
}

/// Compares what two versions of an object hold, leaving out the bookkeeping the API server
/// changes on every write.
pub fn diff_versions(old: &Value, new: &Value, labels: &SecretLabels) -> ObjectDiff {
    let strip = |value: &Value| {
        let mut value = value.clone();
        if let Some(metadata) = value.get_mut("metadata").and_then(Value::as_object_mut) {
            for field in ["managedFields", "resourceVersion", "generation"] {
                metadata.remove(field);
            }
        }
        value
    };
    diff_objects(Some(&strip(old)), &strip(new), labels)
}

/// Compares two texts line by line.
pub fn diff_lines(old: &str, new: &str) -> ObjectDiff {
    let diff = TextDiff::configure()
        .timeout(DIFF_DEADLINE)
        .diff_lines(old, new);
    let old_len = old.lines().count();
    let mut result = ObjectDiff::default();
    let mut next_old = 0;
    for group in diff.grouped_ops(CONTEXT_LINES) {
        if let Some(first) = group.first() {
            let start = first.old_range().start;
            if start > next_old {
                result.rows.push(DiffRow::Skipped(start - next_old));
            }
        }
        for op in &group {
            next_old = op.old_range().end;
            for change in diff.iter_changes(op) {
                let kind = match change.tag() {
                    ChangeTag::Equal => LineKind::Unchanged,
                    ChangeTag::Insert => LineKind::Added,
                    ChangeTag::Delete => LineKind::Removed,
                };
                let line = change.value();
                let line = line.strip_suffix('\n').unwrap_or(line);
                let (text, clipped) = clip(line);
                match kind {
                    LineKind::Unchanged => {}
                    LineKind::Added => result.added += 1,
                    LineKind::Removed => result.removed += 1,
                }
                result.clipped |= clipped && kind != LineKind::Unchanged;
                result.rows.push(DiffRow::Line {
                    kind,
                    old: change.old_index().map(|index| index + 1),
                    new: change.new_index().map(|index| index + 1),
                    text,
                });
            }
        }
    }
    if !result.rows.is_empty() && old_len > next_old {
        result.rows.push(DiffRow::Skipped(old_len - next_old));
    }
    result
}

fn clip(line: &str) -> (String, bool) {
    match line.char_indices().nth(MAX_LINE_CHARS) {
        Some((end, _)) => (format!("{}…", &line[..end]), true),
        None => (line.to_owned(), false),
    }
}

fn is_secret(value: &Value) -> bool {
    value.get("kind").and_then(Value::as_str) == Some("Secret")
}

/// Hides every value of a Secret outside its identity and metadata, so that a misspelt or
/// malformed `data` does not show its content either.
fn mask_secret(
    value: &Value,
    other: Option<&Value>,
    differs: &str,
    labels: &SecretLabels,
) -> Value {
    let mut masked = value.clone();
    let Some(fields) = masked.as_object_mut() else {
        return masked;
    };
    for (name, field) in fields.iter_mut() {
        let other = other.and_then(|other| other.get(name));
        match name.as_str() {
            "apiVersion" | "kind" | "type" | "immutable" => {}
            "metadata" => {
                let other = other
                    .and_then(|metadata| metadata.get("annotations"))
                    .and_then(|annotations| annotations.get(LAST_APPLIED_ANNOTATION));
                if let Some(copy) = field
                    .get_mut("annotations")
                    .and_then(|annotations| annotations.get_mut(LAST_APPLIED_ANNOTATION))
                {
                    *copy = placeholder(copy, other, differs, labels);
                }
            }
            _ => match field {
                Value::Object(entries) => {
                    for (key, entry) in entries.iter_mut() {
                        let other = other.and_then(|entries| entries.get(key));
                        *entry = placeholder(entry, other, differs, labels);
                    }
                }
                Value::Null => {}
                _ => *field = placeholder(field, other, differs, labels),
            },
        }
    }
    masked
}

fn placeholder(
    value: &Value,
    other: Option<&Value>,
    differs: &str,
    labels: &SecretLabels,
) -> Value {
    let label = match other {
        None => &labels.hidden,
        Some(other) if other == value => &labels.unchanged,
        Some(_) => differs,
    };
    Value::String(label.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn labels() -> SecretLabels {
        SecretLabels {
            unchanged: "(hidden, unchanged)".to_owned(),
            previous: "(hidden, previous value)".to_owned(),
            changed: "(hidden, new value)".to_owned(),
            hidden: "(hidden)".to_owned(),
        }
    }

    fn rendered(diff: &ObjectDiff) -> Vec<String> {
        diff.rows
            .iter()
            .map(|row| match row {
                DiffRow::Line { kind, text, .. } => format!("{}{text}", kind.marker()),
                DiffRow::Skipped(count) => format!("@{count}"),
            })
            .collect()
    }

    #[test]
    fn changes_keep_their_context_and_line_numbers() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n";
        let new = "a\nb\nc\nd\nE\nf\ng\nh\ni\nj\n";
        let diff = diff_lines(old, new);
        assert_eq!(
            rendered(&diff),
            ["@1", " b", " c", " d", "-e", "+E", " f", " g", " h", "@2"]
        );
        assert_eq!((diff.added, diff.removed), (1, 1));
        assert_eq!(
            diff.rows[4],
            DiffRow::Line {
                kind: LineKind::Removed,
                old: Some(5),
                new: None,
                text: "e".to_owned()
            }
        );
        assert_eq!(
            diff.rows[6],
            DiffRow::Line {
                kind: LineKind::Unchanged,
                old: Some(6),
                new: Some(6),
                text: "f".to_owned()
            }
        );
    }

    #[test]
    fn distant_changes_are_separated_by_the_number_of_hidden_lines() {
        let old: Vec<String> = (0..30).map(|line| line.to_string()).collect();
        let mut new = old.clone();
        new[2] = "x".to_owned();
        new[25] = "y".to_owned();
        let diff = diff_lines(&old.join("\n"), &new.join("\n"));
        let skipped: Vec<_> = rendered(&diff)
            .into_iter()
            .filter(|row| row.starts_with('@'))
            .collect();
        assert_eq!(skipped, ["@16", "@1"]);
    }

    #[test]
    fn same_objects_have_an_empty_diff_and_a_new_object_is_all_added() {
        let object = json!({"kind": "ConfigMap", "data": {"a": "1"}});
        let same = diff_objects(Some(&object), &object, &labels());
        assert!(same.is_empty());
        assert!(same.rows.is_empty());
        let created = diff_objects(None, &object, &labels());
        assert_eq!(
            rendered(&created),
            ["+data:", "+  a: '1'", "+kind: ConfigMap"]
        );
    }

    #[test]
    fn long_changed_lines_are_cut_and_reported() {
        let diff = diff_lines("a\n", &format!("{}\n", "é".repeat(MAX_LINE_CHARS + 1)));
        assert!(diff.clipped);
        let DiffRow::Line { text, .. } = &diff.rows[1] else {
            panic!("expected a line");
        };
        assert_eq!(text.chars().count(), MAX_LINE_CHARS + 1);
    }

    #[test]
    fn secret_values_are_hidden_but_changed_keys_show() {
        let old = json!({
            "kind": "Secret",
            "metadata": {"name": "s", "annotations": {LAST_APPLIED_ANNOTATION: "{old-copy}"}},
            "data": {"same": "c2FtZQ==", "password": "b2xk", "gone": "Z29uZQ=="}
        });
        let new = json!({
            "kind": "Secret",
            "metadata": {"name": "s", "annotations": {LAST_APPLIED_ANNOTATION: "{new-copy}"}},
            "data": {"same": "c2FtZQ==", "password": "bmV3"},
            "stringData": {"token": "plain-token"},
            "dta": "misplaced-value"
        });
        let diff = diff_objects(Some(&old), &new, &labels());
        let text = rendered(&diff).join("\n");
        for value in [
            "c2FtZQ==",
            "b2xk",
            "bmV3",
            "Z29uZQ==",
            "plain-token",
            "misplaced",
            "-copy",
        ] {
            assert!(!text.contains(value), "{value} leaked in:\n{text}");
        }
        for line in [
            "-  gone: (hidden)",
            "-  password: (hidden, previous value)",
            "+  password: (hidden, new value)",
            "   same: (hidden, unchanged)",
            "+  token: (hidden)",
            "+dta: (hidden)",
        ] {
            assert!(
                text.lines().any(|row| row == line),
                "{line} not in:\n{text}"
            );
        }
    }

    #[test]
    fn a_malformed_secret_map_is_hidden_as_a_whole() {
        let old = json!({"kind": "Secret", "data": {"a": "b2xk"}});
        let new = json!({"kind": "Secret", "data": ["bmV3"]});
        let text = rendered(&diff_objects(Some(&old), &new, &labels())).join("\n");
        assert!(!text.contains("b2xk") && !text.contains("bmV3"), "{text}");
    }

    #[test]
    fn version_diffs_leave_out_server_bookkeeping() {
        let old = json!({"metadata": {"resourceVersion": "1", "generation": 1, "managedFields": []}, "spec": 1});
        let mut new = json!({"metadata": {"resourceVersion": "2", "generation": 2}, "spec": 1});
        assert!(diff_versions(&old, &new, &labels()).is_empty());
        new["spec"] = json!(2);
        assert_eq!(diff_versions(&old, &new, &labels()).added, 1);
    }
}
