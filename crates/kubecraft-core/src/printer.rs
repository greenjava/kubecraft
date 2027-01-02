//! Values of the `additionalPrinterColumns` of a custom resource.
//!
//! These columns name their value with a JSONPath. Only the part that such columns use is
//! supported: keys, indexes, `[*]` and filters comparing one field with a literal. Anything
//! else is reported as unsupported instead of being guessed.

use std::cmp::Ordering;

use serde_json::{Number, Value};

use crate::resources::{ResourceCell, Tone, phase_tone, toned};

/// Shown for a value that the object does not have.
const MISSING: &str = "—";
/// Shown when the path of a column is not supported.
const UNSUPPORTED: &str = "?";

/// Bounds, because a path comes from the cluster.
const MAX_PATH_BYTES: usize = 1_024;
const MAX_STEPS: usize = 32;
/// Most values followed at once through wildcards and filters.
const MAX_MATCHES: usize = 1_000;
/// Most values of one cell, and its longest text.
const MAX_SHOWN: usize = 16;
const MAX_CELL_CHARS: usize = 200;

/// What a column holds, as declared by its `type` and `format`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnType {
    Text,
    /// A time, shown as an age like `kubectl` does.
    Date,
}

/// One column declared by a custom resource definition.
#[derive(Clone, Debug, PartialEq)]
pub struct PrinterColumn {
    pub name: String,
    pub kind: ColumnType,
    /// `None` when the path is not supported.
    path: Option<JsonPath>,
}

impl PrinterColumn {
    pub fn new(name: &str, kind: &str, path: &str) -> Self {
        Self {
            name: clip(name, 64),
            kind: if kind == "date" {
                ColumnType::Date
            } else {
                ColumnType::Text
            },
            path: JsonPath::parse(path),
        }
    }

    /// The value of this column for `object`.
    pub fn cell(&self, object: &Value) -> ResourceCell {
        let Some(path) = &self.path else {
            return toned(UNSUPPORTED, Tone::Muted);
        };
        let shown: Vec<String> = path
            .find(object)
            .into_iter()
            .filter_map(|value| self.text(value))
            .take(MAX_SHOWN)
            .collect();
        if shown.is_empty() {
            return toned(MISSING, Tone::Muted);
        }
        let text = clip(&shown.join(", "), MAX_CELL_CHARS);
        let tone = path.tone(&text);
        ResourceCell { text, tone }
    }

    pub(crate) fn is_date(&self) -> bool {
        self.kind == ColumnType::Date
    }

    /// The first time this column has for `object`, in seconds since the Unix epoch.
    pub(crate) fn time(&self, object: &Value) -> Option<i64> {
        self.path
            .as_ref()?
            .find(object)
            .into_iter()
            .find_map(|value| crate::sort::timestamp(value.as_str()?))
    }

    fn text(&self, value: &Value) -> Option<String> {
        match value {
            Value::Null => None,
            Value::String(text) if text.is_empty() => None,
            Value::String(text) if self.kind == ColumnType::Date => {
                let age = text
                    .parse::<jiff::Timestamp>()
                    .ok()
                    .map(|time| jiff::Timestamp::now().duration_since(time).as_secs())
                    // A time to come, such as an expiry, has no age.
                    .filter(|seconds| *seconds >= 0)
                    .map(crate::pods::format_age_secs);
                Some(age.unwrap_or_else(|| clip(text, MAX_CELL_CHARS)))
            }
            // Cut before the line breaks are looked for: the value may be a whole file.
            Value::String(text) => Some(clip(text, MAX_CELL_CHARS).replace(['\n', '\r'], " ")),
            other => Some(clip(&other.to_string(), MAX_CELL_CHARS)),
        }
    }
}

/// Cuts `text` after `limit` characters.
pub(crate) fn clip(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Step {
    Key(String),
    /// Counted from the end when negative.
    Index(i64),
    All,
    Filter(Filter),
}

#[derive(Clone, Debug, PartialEq)]
struct Filter {
    /// Keys from the element to the compared field.
    field: Vec<String>,
    /// `None` asks whether the field exists.
    test: Option<(Comparison, Value)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Comparison {
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
}

/// The supported subset of a Kubernetes JSONPath.
#[derive(Clone, Debug, PartialEq)]
pub struct JsonPath(Vec<Step>);

impl JsonPath {
    /// Parses `path`, or returns `None` when it is malformed or uses anything else.
    pub fn parse(path: &str) -> Option<Self> {
        let mut rest = path.trim();
        if rest.len() > MAX_PATH_BYTES {
            return None;
        }
        if let Some(inner) = rest.strip_prefix('{') {
            rest = inner.strip_suffix('}')?.trim();
        }
        rest = rest.strip_prefix('$').unwrap_or(rest);
        let mut steps = Vec::new();
        let mut first = true;
        while !rest.is_empty() {
            if steps.len() == MAX_STEPS {
                return None;
            }
            let (step, after) = if let Some(inside) = rest.strip_prefix('[') {
                bracket(inside)?
            } else {
                let name = match rest.strip_prefix('.') {
                    Some(name) => name,
                    None if first => rest,
                    None => return None,
                };
                // `.[0]` is the same as `[0]`.
                if name.starts_with('[') {
                    rest = name;
                    continue;
                }
                let (key, after) = key(name)?;
                let step = if key == "*" {
                    Step::All
                } else {
                    Step::Key(key)
                };
                (step, after)
            };
            steps.push(step);
            rest = after;
            first = false;
        }
        (!steps.is_empty()).then_some(Self(steps))
    }

    /// Every value at this path.
    pub fn find<'a>(&self, object: &'a Value) -> Vec<&'a Value> {
        let mut found = vec![object];
        for step in &self.0 {
            let mut next = Vec::new();
            for value in found {
                let room = MAX_MATCHES - next.len();
                match step {
                    Step::Key(key) => next.extend(value.get(key).into_iter().take(room)),
                    Step::Index(index) => {
                        next.extend(element(value, *index).into_iter().take(room));
                    }
                    Step::All => match value {
                        Value::Array(items) => next.extend(items.iter().take(room)),
                        Value::Object(fields) => next.extend(fields.values().take(room)),
                        _ => {}
                    },
                    Step::Filter(filter) => next.extend(
                        value
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter(|item| filter.matches(item))
                            .take(room),
                    ),
                }
            }
            found = next;
        }
        found
    }

    /// Whether this is just the key `names`, one after the other.
    pub(crate) fn is_keys(&self, names: &[&str]) -> bool {
        self.0.len() == names.len()
            && self
                .0
                .iter()
                .zip(names)
                .all(|(step, name)| matches!(step, Step::Key(key) if key == name))
    }

    /// The tone of a value at this path: phases and the usual health conditions have one.
    fn tone(&self, text: &str) -> Tone {
        match self.0.as_slice() {
            [.., Step::Key(key)] if key == "phase" => phase_tone(text),
            [
                ..,
                Step::Filter(Filter {
                    field,
                    test: Some((Comparison::Equal, Value::String(condition))),
                }),
                Step::Key(key),
            ] if key == "status" && *field == ["type"] => {
                let health = ["Ready", "Available", "Healthy", "Synced", "Established"];
                match text {
                    _ if !health.contains(&condition.as_str()) => Tone::Normal,
                    "True" => Tone::Success,
                    "False" => Tone::Warning,
                    _ => Tone::Normal,
                }
            }
            _ => Tone::Normal,
        }
    }
}

impl PrinterColumn {
    /// Whether this repeats the age column that every page has.
    pub(crate) fn is_creation_time(&self) -> bool {
        self.path
            .as_ref()
            .is_some_and(|path| path.is_keys(&["metadata", "creationTimestamp"]))
    }
}

fn element(value: &Value, index: i64) -> Option<&Value> {
    let items = value.as_array()?;
    let index = if index < 0 {
        items
            .len()
            .checked_sub(usize::try_from(index.unsigned_abs()).ok()?)?
    } else {
        usize::try_from(index).ok()?
    };
    items.get(index)
}

/// Reads a key up to the next step. A backslash escapes the character after it.
fn key(text: &str) -> Option<(String, &str)> {
    let mut key = String::new();
    let mut chars = text.char_indices();
    while let Some((at, character)) = chars.next() {
        match character {
            '\\' => key.push(chars.next()?.1),
            '.' | '[' => return (!key.is_empty()).then(|| (key, &text[at..])),
            ']' | '(' | ')' | '{' | '}' | '\'' | '"' | '@' | '?' | ',' => return None,
            _ => key.push(character),
        }
    }
    (!key.is_empty()).then_some((key, ""))
}

/// Reads what follows `[`, and the rest after its `]`.
fn bracket(text: &str) -> Option<(Step, &str)> {
    let text = text.trim_start();
    if let Some(filter) = text.strip_prefix("?(") {
        let end = unquoted(filter, ')')?;
        let after = filter[end + 1..].trim_start().strip_prefix(']')?;
        return Some((Step::Filter(Filter::parse(&filter[..end])?), after));
    }
    if text.starts_with(['\'', '"']) {
        let (key, after) = quoted(text)?;
        return Some((Step::Key(key), after.trim_start().strip_prefix(']')?));
    }
    let (inside, after) = text.split_once(']')?;
    let step = match inside.trim() {
        "*" => Step::All,
        index => Step::Index(index.parse().ok()?),
    };
    Some((step, after))
}

/// Reads a quoted text and returns what follows it.
fn quoted(text: &str) -> Option<(String, &str)> {
    let mut chars = text.char_indices();
    let (_, quote) = chars.next()?;
    let mut value = String::new();
    while let Some((at, character)) = chars.next() {
        match character {
            '\\' => value.push(chars.next()?.1),
            _ if character == quote => return Some((value, &text[at + quote.len_utf8()..])),
            _ => value.push(character),
        }
    }
    None
}

/// The position of the first `wanted` outside quotes.
fn unquoted(text: &str, wanted: char) -> Option<usize> {
    let mut quote = None;
    let mut chars = text.char_indices();
    while let Some((at, character)) = chars.next() {
        match quote {
            Some(_) if character == '\\' => {
                chars.next();
            }
            Some(open) if character == open => quote = None,
            Some(_) => {}
            None if matches!(character, '\'' | '"') => quote = Some(character),
            None if character == wanted => return Some(at),
            None => {}
        }
    }
    None
}

impl Filter {
    /// Parses `@.field == "value"`, or `@.field` alone.
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim().strip_prefix('@')?;
        let end = ['=', '!', '<', '>']
            .into_iter()
            .filter_map(|operator| unquoted(text, operator))
            .min();
        let (field, test) = match end {
            None => (text, None),
            Some(end) => {
                let (operator, literal) = [
                    ("==", Comparison::Equal),
                    ("!=", Comparison::NotEqual),
                    ("<=", Comparison::LessOrEqual),
                    (">=", Comparison::GreaterOrEqual),
                    ("<", Comparison::Less),
                    (">", Comparison::Greater),
                ]
                .into_iter()
                .find_map(|(sign, operator)| {
                    Some((operator, text[end..].strip_prefix(sign)?.trim()))
                })?;
                let value = if literal.starts_with(['\'', '"']) {
                    let (value, rest) = quoted(literal)?;
                    rest.is_empty().then_some(Value::String(value))?
                } else {
                    serde_json::from_str(literal)
                        .ok()
                        .filter(|value: &Value| value.is_number() || value.is_boolean())?
                };
                (&text[..end], Some((operator, value)))
            }
        };
        let field = JsonPath::parse(field)?
            .0
            .into_iter()
            .map(|step| match step {
                Step::Key(key) => Some(key),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self { field, test })
    }

    fn matches(&self, item: &Value) -> bool {
        let field = self
            .field
            .iter()
            .try_fold(item, |current, key| current.get(key));
        let Some(field) = field else {
            return false;
        };
        let Some((operator, wanted)) = &self.test else {
            return true;
        };
        let order = match (field, wanted) {
            (Value::Number(field), Value::Number(wanted)) => compare_numbers(field, wanted),
            (Value::String(field), Value::String(wanted)) => Some(field.cmp(wanted)),
            (Value::Bool(field), Value::Bool(wanted)) => Some(field.cmp(wanted)),
            _ => None,
        };
        match operator {
            Comparison::Equal => order.is_some_and(|order| order.is_eq()),
            Comparison::NotEqual => order.is_none_or(|order| order.is_ne()),
            Comparison::Less => order.is_some_and(|order| order.is_lt()),
            Comparison::LessOrEqual => order.is_some_and(|order| order.is_le()),
            Comparison::Greater => order.is_some_and(|order| order.is_gt()),
            Comparison::GreaterOrEqual => order.is_some_and(|order| order.is_ge()),
        }
    }
}

/// Compares integers exactly: as floating-point numbers, large ones would be rounded.
fn compare_numbers(left: &Number, right: &Number) -> Option<Ordering> {
    let integer = |number: &Number| {
        number
            .as_i64()
            .map(i128::from)
            .or_else(|| number.as_u64().map(i128::from))
    };
    match (integer(left), integer(right)) {
        (Some(left), Some(right)) => Some(left.cmp(&right)),
        _ => left.as_f64()?.partial_cmp(&right.as_f64()?),
    }
}

/// The cells of `columns` for `object`.
pub(crate) fn cells(columns: &[PrinterColumn], object: &Value) -> Vec<ResourceCell> {
    columns.iter().map(|column| column.cell(object)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cell(kind: &str, path: &str) -> String {
        PrinterColumn::new("Column", kind, path)
            .cell(&certificate())
            .text
    }

    fn certificate() -> Value {
        json!({
            "metadata": {
                "name": "web",
                "annotations": { "example.test/owner": "team-a", "plain": "yes" }
            },
            "spec": {
                "dnsNames": ["a.example.test", "b.example.test"],
                "replicas": 3,
                "paused": false,
                "rules": [
                    { "host": "a", "weight": 10, "on": true },
                    { "host": "b", "weight": 90, "on": false },
                    { "host": "c]) \"x\"", "weight": 90 }
                ],
                "text": "one\ntwo",
                "empty": "",
                "nothing": null
            },
            "status": {
                "phase": "Failed",
                "conditions": [
                    { "type": "Issuing", "status": "False" },
                    { "type": "Ready", "status": "True", "reason": "Issued" }
                ]
            }
        })
    }

    #[test]
    fn large_integers_are_compared_exactly() {
        let object = json!({ "items": [
            { "id": 9_007_199_254_740_992_u64, "name": "a" },
            { "id": 9_007_199_254_740_993_u64, "name": "b" },
            { "id": u64::MAX, "name": "c" },
            { "id": -1, "name": "d" },
            { "id": 2.5, "name": "e" }
        ] });
        for (test, expected) in [
            ("==9007199254740993", "b"),
            ("!=9007199254740993", "a,c,d,e"),
            (">9007199254740992", "b,c"),
            ("<=9007199254740992", "a,d,e"),
            ("==18446744073709551615", "c"),
            ("<0", "d"),
            ("==2.5", "e"),
            (">2.25", "a,b,c,e"),
        ] {
            let path = format!(".items[?(@.id{test})].name");
            let cell = PrinterColumn::new("Column", "string", &path).cell(&object);
            assert_eq!(cell.text.replace(", ", ","), expected, "{test}");
        }
    }

    #[test]
    fn the_paths_of_usual_columns_are_followed() {
        for (path, expected) in [
            (".spec.replicas", "3"),
            (".spec.paused", "false"),
            ("{.spec.replicas}", "3"),
            ("$.spec.replicas", "3"),
            ("spec.replicas", "3"),
            (".spec.dnsNames[0]", "a.example.test"),
            (".spec.dnsNames[-1]", "b.example.test"),
            (".spec.dnsNames[*]", "a.example.test, b.example.test"),
            (".spec.dnsNames", r#"["a.example.test","b.example.test"]"#),
            (".spec.rules[*].host", "a, b, c]) \"x\""),
            (".spec.text", "one two"),
            (r#".status.conditions[?(@.type=="Ready")].status"#, "True"),
            (
                r#".status.conditions[?(@.type == 'Ready')].reason"#,
                "Issued",
            ),
            (".spec.rules[?(@.weight>10)].host", "b, c]) \"x\""),
            (".spec.rules[?(@.on==true)].host", "a"),
            (".spec.rules[?(@.on)].host", "a, b"),
            (r#".spec.rules[?(@.host=="c]) \"x\"")].weight"#, "90"),
            (".metadata.annotations['example.test/owner']", "team-a"),
            (r".metadata.annotations.example\.test/owner", "team-a"),
        ] {
            assert_eq!(cell("string", path), expected, "{path}");
        }
    }

    #[test]
    fn missing_values_and_unsupported_paths_differ() {
        for path in [
            ".spec.absent",
            ".spec.replicas.deeper",
            ".spec.dnsNames[9]",
            ".spec.dnsNames[-9]",
            ".spec.empty",
            ".spec.nothing",
            r#".status.conditions[?(@.type=="Other")].status"#,
        ] {
            assert_eq!(cell("string", path), MISSING, "{path}");
        }
        let long = format!(".{}", "a".repeat(MAX_PATH_BYTES));
        let deep = ".a".repeat(MAX_STEPS + 1);
        for path in [
            "",
            ".",
            "..name",
            ".spec..name",
            ".spec.dnsNames[0:2]",
            ".spec.dnsNames[",
            ".spec['a','b']",
            ".spec['a",
            ".spec[?(@.a==)]",
            ".spec[?(@.a==b)]",
            r#".spec[?(@.a=="b" && @.c=="d")]"#,
            ".spec[?(@.a[0]==1)]",
            "{.spec.a",
            ".spec.a{range}",
            r".spec.a\",
            &long,
            &deep,
        ] {
            assert_eq!(cell("string", path), UNSUPPORTED, "{path}");
        }
    }

    #[test]
    fn dates_are_ages_and_long_values_are_cut() {
        let object = json!({ "at": "2020-01-01T00:00:00Z", "later": "2999-01-01T00:00:00Z", "bad": "soon", "long": "é".repeat(5_000) });
        let show = |path| {
            PrinterColumn::new("Column", "date", path)
                .cell(&object)
                .text
        };
        assert!(show(".at").ends_with('y'), "{}", show(".at"));
        assert_eq!(show(".later"), "2999-01-01T00:00:00Z");
        assert_eq!(show(".bad"), "soon");
        let long = PrinterColumn::new("Column", "string", ".long").cell(&object);
        assert_eq!(long.text.chars().count(), MAX_CELL_CHARS + 1);
    }

    #[test]
    fn phases_and_health_conditions_have_a_tone() {
        let tone = |path| {
            PrinterColumn::new("Column", "string", path)
                .cell(&certificate())
                .tone
        };
        assert_eq!(tone(".status.phase"), Tone::Error);
        assert_eq!(
            tone(r#".status.conditions[?(@.type=="Ready")].status"#),
            Tone::Success
        );
        // Nobody knows whether an unusual condition is good or bad.
        assert_eq!(
            tone(r#".status.conditions[?(@.type=="Issuing")].status"#),
            Tone::Normal
        );
    }

    #[test]
    fn wildcards_stay_bounded() {
        let many = vec![json!([1, 2, 3, 4]); 2_000];
        let object = json!({ "many": many });
        let path = JsonPath::parse(".many[*][*]").expect("supported");
        assert_eq!(path.find(&object).len(), MAX_MATCHES);
    }
}
