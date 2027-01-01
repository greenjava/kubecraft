//! Values that table columns are sorted by.
//!
//! Cells hold text for display, so `10` would come before `9` and `2m` after `1h`. This module
//! reads the value behind a cell: from the object when the text has lost it, as for ages, and
//! from the text otherwise.

use std::cmp::Ordering;

use jiff::Timestamp;
use serde_json::Value;

use crate::custom::CustomKind;
use crate::details::DetailLabel;
use crate::pods::PodRow;
use crate::resources::{ResourceList, ResourceRow, text_at};

/// A column of a table, by name: the columns of a custom resource can change while it is shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SortColumn {
    Name,
    Namespace,
    Age,
    /// A column of the kind.
    Kind(DetailLabel),
}

/// What a cell is worth. Values of different types are ordered by type.
#[derive(Clone, Debug, PartialEq)]
pub enum SortValue {
    /// Exact, as identifiers and counters can be too large for a float. A column has these or
    /// numbers, never both.
    Integer(i128),
    Number(f64),
    /// A part of a total, such as ready containers.
    Ratio(u64, u64),
    Version(Version),
    /// A name followed by a version, such as a Helm chart.
    Named(String, Version),
    /// In lower case; digits inside are compared as numbers.
    Text(String),
    /// Always last, in both directions.
    Missing,
}

/// A version in the loose form that images, charts and nodes use.
#[derive(Clone, Debug, PartialEq)]
pub struct Version {
    /// Without trailing zeros, so that `1.2` equals `1.2.0`.
    numbers: Vec<u64>,
    /// `None` for a release, which comes after its previews.
    preview: Option<String>,
    build: String,
}

impl Version {
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let text = text.strip_prefix(['v', 'V']).unwrap_or(text);
        let (text, build) = text.split_once('+').unwrap_or((text, ""));
        let (core, preview) = match text.split_once('-') {
            Some((core, preview)) => (core, Some(preview.to_lowercase())),
            None => (text, None),
        };
        let mut numbers = core
            .split('.')
            .map(|part| {
                part.bytes()
                    .all(|byte| byte.is_ascii_digit())
                    .then(|| part.parse().ok())
                    .flatten()
            })
            .collect::<Option<Vec<u64>>>()?;
        while numbers.last() == Some(&0) {
            numbers.pop();
        }
        Some(Self {
            numbers,
            preview,
            build: build.to_lowercase(),
        })
    }

    fn compare(&self, other: &Self) -> Ordering {
        self.numbers
            .cmp(&other.numbers)
            .then_with(|| match (&self.preview, &other.preview) {
                (Some(a), Some(b)) => natural(a, b),
                (a, b) => a.is_none().cmp(&b.is_none()),
            })
            .then_with(|| natural(&self.build, &other.build))
    }
}

impl SortValue {
    pub fn text(text: &str) -> Self {
        if is_missing(text) {
            Self::Missing
        } else {
            Self::Text(text.to_lowercase())
        }
    }

    fn version(text: &str) -> Self {
        Version::parse(text).map_or_else(|| Self::text(text), Self::Version)
    }

    /// Splits `ingress-nginx-4.10.1`. The version needs a dot, as names may have digits too.
    fn chart(text: &str) -> Self {
        text.match_indices('-')
            .find_map(|(at, _)| {
                let rest = &text[at + 1..];
                let dotted = rest.split(['-', '+']).next()?.contains('.');
                let version = Version::parse(rest).filter(|_| dotted)?;
                Some(Self::Named(text[..at].to_lowercase(), version))
            })
            .unwrap_or_else(|| Self::text(text))
    }

    /// The age of something created at `seconds`, which is larger the older it is.
    fn age(seconds: Option<i64>) -> Self {
        seconds.map_or(Self::Missing, |seconds| Self::Number(-(seconds as f64)))
    }

    fn rank(&self) -> u8 {
        match self {
            Self::Integer(_) => 0,
            Self::Number(_) => 1,
            Self::Ratio(..) => 2,
            Self::Version(_) => 3,
            Self::Named(..) => 4,
            Self::Text(_) => 5,
            Self::Missing => 6,
        }
    }

    /// Orders two values. Missing ones stay last when `descending`.
    pub fn compare(&self, other: &Self, descending: bool) -> Ordering {
        let missing = |value: &Self| matches!(value, Self::Missing);
        if missing(self) || missing(other) {
            return missing(self).cmp(&missing(other));
        }
        let order = match (self, other) {
            (Self::Integer(a), Self::Integer(b)) => a.cmp(b),
            (Self::Number(a), Self::Number(b)) => a.total_cmp(b),
            (Self::Ratio(a, all), Self::Ratio(b, other_all)) => ratio(*a, *all, *b, *other_all),
            (Self::Version(a), Self::Version(b)) => a.compare(b),
            (Self::Named(a, version), Self::Named(b, other)) => {
                natural(a, b).then_with(|| version.compare(other))
            }
            (Self::Text(a), Self::Text(b)) => natural(a, b),
            (a, b) => a.rank().cmp(&b.rank()),
        };
        if descending { order.reverse() } else { order }
    }
}

/// Compares `a/all` and `b/other_all`. Nothing out of nothing is complete.
fn ratio(a: u64, all: u64, b: u64, other_all: u64) -> Ordering {
    let whole = |part: u64, total: u64| {
        if total == 0 {
            (1, 1)
        } else {
            (u128::from(part), u128::from(total))
        }
    };
    let ((a, a_total), (b, b_total)) = (whole(a, all), whole(b, other_all));
    (a * b_total)
        .cmp(&(b * a_total))
        .then_with(|| all.cmp(&other_all))
}

/// Compares text so that `web-2` comes before `web-10`.
fn natural(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a, b);
    loop {
        let (Some(first), Some(second)) = (a.chars().next(), b.chars().next()) else {
            return a.len().cmp(&b.len());
        };
        if first.is_ascii_digit() && second.is_ascii_digit() {
            let split = |text: &str| {
                text.find(|character: char| !character.is_ascii_digit())
                    .unwrap_or(text.len())
            };
            let (digits, rest) = a.split_at(split(a));
            let (other_digits, other_rest) = b.split_at(split(b));
            let (digits, other_digits) = (
                digits.trim_start_matches('0'),
                other_digits.trim_start_matches('0'),
            );
            // Without leading zeros the longer number is the larger one, whatever its size.
            let order = (digits.len(), digits).cmp(&(other_digits.len(), other_digits));
            if order.is_ne() {
                return order;
            }
            (a, b) = (rest, other_rest);
        } else {
            if first != second {
                return first.cmp(&second);
            }
            (a, b) = (&a[first.len_utf8()..], &b[second.len_utf8()..]);
        }
    }
}

/// What tables show for a value that an object does not have or that cannot be read.
fn is_missing(text: &str) -> bool {
    matches!(text.trim(), "" | "—" | "?" | "<none>" | "<unknown>")
}

// --------------------------------------------------------------------- parsing

/// A Kubernetes quantity such as `250m`, `1.5Gi` or `2e3`.
fn quantity(text: &str) -> Option<f64> {
    let end = text
        .find(|character: char| !matches!(character, '0'..='9' | '.' | '+' | '-'))
        .unwrap_or(text.len());
    let (number, suffix) = text.split_at(end);
    let number: f64 = number.parse().ok()?;
    let scale = match suffix {
        "" => 1.0,
        "n" => 1e-9,
        "u" => 1e-6,
        "m" => 1e-3,
        "k" => 1e3,
        "M" => 1e6,
        "G" => 1e9,
        "T" => 1e12,
        "P" => 1e15,
        "E" => 1e18,
        "Ki" => 1024.0,
        "Mi" => 1024_f64.powi(2),
        "Gi" => 1024_f64.powi(3),
        "Ti" => 1024_f64.powi(4),
        "Pi" => 1024_f64.powi(5),
        "Ei" => 1024_f64.powi(6),
        exponent => 10_f64.powi(exponent.strip_prefix(['e', 'E'])?.parse().ok()?),
    };
    Some(number * scale)
}

fn percentage(text: &str) -> Option<f64> {
    quantity(text.strip_suffix('%')?)
}

/// A duration such as `1h30m` or `15s`, in seconds.
fn duration(text: &str) -> Option<f64> {
    let mut rest = text;
    let mut total = 0.0;
    while !rest.is_empty() {
        let end = rest.find(|character: char| !matches!(character, '0'..='9' | '.'))?;
        let number: f64 = rest[..end].parse().ok()?;
        rest = &rest[end..];
        let end = rest
            .find(|character: char| character.is_ascii_digit())
            .unwrap_or(rest.len());
        let unit = match &rest[..end] {
            "ms" => 1e-3,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3_600.0,
            "d" => 86_400.0,
            "y" => 365.0 * 86_400.0,
            _ => return None,
        };
        total += number * unit;
        rest = &rest[end..];
    }
    (!text.is_empty()).then_some(total)
}

fn parts(text: &str) -> Option<SortValue> {
    let (part, total) = text.split_once('/')?;
    Some(SortValue::Ratio(part.parse().ok()?, total.parse().ok()?))
}

/// Reads the cells of a column whose type is not declared. All of them have to agree on one,
/// so that a name that looks like a number does not land among numbers.
fn inferred(cells: &[&str]) -> Vec<SortValue> {
    type Parse = fn(&str) -> Option<SortValue>;
    let types: [Parse; 6] = [
        |text| text.parse().ok().map(SortValue::Integer),
        |text| quantity(text).map(SortValue::Number),
        |text| duration(text).map(SortValue::Number),
        |text| percentage(text).map(SortValue::Number),
        parts,
        |text| Version::parse(text).map(SortValue::Version),
    ];
    for parse in types {
        let values: Option<Vec<SortValue>> = cells
            .iter()
            .map(|text| {
                if is_missing(text) {
                    Some(SortValue::Missing)
                } else {
                    parse(text.trim())
                }
            })
            .collect();
        if let Some(values) = values {
            return values;
        }
    }
    cells.iter().map(|text| SortValue::text(text)).collect()
}

/// The seconds of a time in an object.
pub(crate) fn timestamp(text: &str) -> Option<i64> {
    text.parse::<Timestamp>().ok().map(Timestamp::as_second)
}

/// The time Helm prints, such as `2026-03-01 09:30:00.123456 +0100 CET`.
fn helm_time(text: &str) -> Option<i64> {
    let mut parts = text.split_whitespace();
    let (date, time, offset) = (parts.next()?, parts.next()?, parts.next()?);
    let (hours, minutes) = offset.split_at_checked(3)?;
    timestamp(&format!("{date}T{time}{hours}:{minutes}")).or_else(|| timestamp(text))
}

// --------------------------------------------------------------------- columns

/// The values of `column` for every pod; `None` when pods have no such column.
pub fn pod_values(pods: &[PodRow], column: &SortColumn) -> Option<Vec<SortValue>> {
    let value: fn(&PodRow) -> SortValue = match column {
        SortColumn::Name => |pod| SortValue::text(&pod.name),
        SortColumn::Namespace => |pod| SortValue::text(&pod.namespace),
        SortColumn::Age => |pod| SortValue::age(pod.created),
        SortColumn::Kind(DetailLabel::Key(key)) => match *key {
            "pod-ready" => |pod| parts(&pod.ready).unwrap_or(SortValue::Missing),
            "pod-status" => |pod| SortValue::text(&pod.phase),
            "pod-restarts" => |pod| SortValue::Number(f64::from(pod.restarts)),
            "pod-node" => |pod| SortValue::text(&pod.node),
            _ => return None,
        },
        SortColumn::Kind(DetailLabel::Name(_)) => return None,
    };
    Some(pods.iter().map(value).collect())
}

/// The values of `column` for every row of `list`; `None` when it has no such column. `kind`
/// is the custom kind the list was made with.
pub fn resource_values(
    kind: Option<&CustomKind>,
    list: &ResourceList,
    column: &SortColumn,
) -> Option<Vec<SortValue>> {
    let each = |value: &dyn Fn(&ResourceRow) -> SortValue| {
        Some(list.rows.iter().map(value).collect::<Vec<_>>())
    };
    let label = match column {
        SortColumn::Name => return each(&|row| SortValue::text(&row.name)),
        SortColumn::Namespace if list.namespaced => {
            return each(&|row| SortValue::text(row.namespace.as_deref().unwrap_or_default()));
        }
        SortColumn::Age if list.has_age => return each(&|row| SortValue::age(row.created())),
        SortColumn::Namespace | SortColumn::Age => return None,
        SortColumn::Kind(label) => label,
    };
    let index = list.columns.iter().position(|column| column == label)?;
    let cell = |row: &'_ ResourceRow| -> String {
        row.cells
            .get(index)
            .map(|cell| cell.text.clone())
            .unwrap_or_default()
    };
    let time = |row: &ResourceRow, paths: &[&[&str]]| {
        SortValue::age(
            paths
                .iter()
                .find_map(|path| timestamp(&text_at(&row.raw, path)?)),
        )
    };
    match label {
        DetailLabel::Key("col-last-schedule") => {
            return each(&|row| time(row, &[&["status", "lastScheduleTime"]]));
        }
        DetailLabel::Key("col-last-seen") => {
            return each(&|row| time(row, &[&["lastTimestamp"], &["eventTime"]]));
        }
        DetailLabel::Key("col-updated") => {
            return each(&|row| {
                helm_time(&cell(row)).map_or_else(
                    || SortValue::text(&cell(row)),
                    |seconds| SortValue::Number(seconds as f64),
                )
            });
        }
        DetailLabel::Key("col-chart") => return each(&|row| SortValue::chart(&cell(row))),
        DetailLabel::Key("col-version" | "col-app-version") => {
            return each(&|row| SortValue::version(&cell(row)));
        }
        DetailLabel::Name(name) => {
            if let Some(column) = kind
                .and_then(|kind| kind.columns.get(index))
                .filter(|column| column.name == *name && column.is_date())
            {
                return each(&|row| SortValue::age(column.time(&row.raw)));
            }
            // `1.10` is also a number, and smaller than `1.9` as one.
            if name.to_lowercase().ends_with("version") {
                return each(&|row| SortValue::version(&cell(row)));
            }
        }
        DetailLabel::Key(_) => {}
    }
    let cells: Vec<&str> = list
        .rows
        .iter()
        .map(|row| row.cells.get(index).map_or("", |cell| cell.text.as_str()))
        .collect();
    Some(inferred(&cells))
}

/// Sorts `order`, positions in `values`, and keeps the order of equal ones.
pub fn sort_order(order: &mut [usize], values: &[SortValue], descending: bool) {
    let value = |index: &usize| values.get(*index).unwrap_or(&SortValue::Missing);
    order.sort_by(|a, b| value(a).compare(value(b), descending));
}

impl ResourceRow {
    /// The unique identifier that the cluster gave to this object.
    pub fn uid(&self) -> Option<&str> {
        self.raw.pointer("/metadata/uid").and_then(Value::as_str)
    }

    fn created(&self) -> Option<i64> {
        timestamp(&text_at(&self.raw, &["metadata", "creationTimestamp"])?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::printer::PrinterColumn;
    use crate::resources::plain;
    use serde_json::json;

    /// Sorts the cells of one column and returns them.
    fn sorted(key: &'static str, cells: &[&str], descending: bool) -> Vec<String> {
        sorted_as(DetailLabel::Key(key), None, cells, descending)
    }

    fn sorted_as(
        label: DetailLabel,
        kind: Option<&CustomKind>,
        cells: &[&str],
        descending: bool,
    ) -> Vec<String> {
        let list = ResourceList {
            columns: vec![label.clone()],
            namespaced: true,
            has_age: true,
            rows: cells
                .iter()
                .enumerate()
                .map(|(index, text)| ResourceRow {
                    name: format!("row-{index}"),
                    namespace: Some("shop".to_owned()),
                    age: String::new(),
                    cells: vec![plain(*text)],
                    raw: json!({ "at": text }),
                })
                .collect(),
        };
        let values = resource_values(kind, &list, &SortColumn::Kind(label)).expect("a column");
        let mut order: Vec<usize> = (0..cells.len()).collect();
        sort_order(&mut order, &values, descending);
        order.into_iter().map(|at| cells[at].to_owned()).collect()
    }

    #[test]
    fn counts_and_quantities_are_numbers() {
        assert_eq!(
            sorted("col-data", &["10", "9", "100"], false),
            ["9", "10", "100"]
        );
        assert_eq!(
            sorted(
                "col-capacity",
                &["1Ti", "500Mi", "2Gi", "1G", "900Mi"],
                false
            ),
            ["500Mi", "900Mi", "1G", "2Gi", "1Ti"]
        );
        assert_eq!(
            sorted("cpu", &["1", "250m", "1500m", "0.5"], true),
            ["1500m", "1", "0.5", "250m"]
        );
        // These are the same number as floats.
        assert_eq!(
            sorted("serial", &["9007199254740993", "9007199254740992"], false),
            ["9007199254740992", "9007199254740993"]
        );
        assert_eq!(quantity("2e3"), Some(2_000.0));
        assert_eq!(quantity("3E"), Some(3e18));
        assert_eq!(quantity("abc"), None);
        assert_eq!(quantity(""), None);
    }

    #[test]
    fn ratios_compare_what_is_ready_then_the_total() {
        assert_eq!(
            sorted("col-ready", &["3/3", "9/10", "0/2", "1/1", "1/2"], false),
            ["0/2", "1/2", "9/10", "1/1", "3/3"]
        );
        // Scaled to zero is complete, not worse than everything.
        assert_eq!(sorted("col-ready", &["0/0", "1/2"], false), ["1/2", "0/0"]);
    }

    #[test]
    fn missing_values_are_last_in_both_directions() {
        for descending in [false, true] {
            let order = sorted("col-min", &["—", "5", "", "40"], descending);
            assert_eq!(order[2..], ["—", ""]);
        }
    }

    #[test]
    fn versions_compare_by_number_and_previews_come_first() {
        let versions = [
            "v1.9.0",
            "v1.10.0",
            "v1.10.0-rc.10",
            "v1.10.0-rc.2",
            "latest",
        ];
        assert_eq!(
            sorted("col-app-version", &versions, false),
            [
                "v1.9.0",
                "v1.10.0-rc.2",
                "v1.10.0-rc.10",
                "v1.10.0",
                "latest"
            ]
        );
        // These are numbers as well, in the wrong order.
        assert_eq!(
            sorted_as(
                DetailLabel::Name("Kafka Version".to_owned()),
                None,
                &["1.10", "1.9"],
                false
            ),
            ["1.9", "1.10"]
        );
        assert_eq!(
            sorted(
                "col-chart",
                &["web-2-1.10.0", "web-2-1.9.0", "api-3.0.0"],
                false
            ),
            ["api-3.0.0", "web-2-1.9.0", "web-2-1.10.0"]
        );
    }

    #[test]
    fn helm_times_follow_their_offset() {
        let times = [
            "2026-03-01 09:30:00.5 +0100 CET",
            "2026-03-01 09:00:00 +0000 UTC",
            "2026-02-01 10:00:00.123456789 +0000 UTC",
        ];
        assert_eq!(
            sorted("col-updated", &times, false),
            [times[2], times[0], times[1]]
        );
    }

    #[test]
    fn a_column_is_only_typed_when_every_value_agrees() {
        assert_eq!(
            sorted("col-duration", &["2m", "90s", "1h5m"], false),
            ["90s", "2m", "1h5m"]
        );
        // `12e4` alone would be a number.
        assert_eq!(
            sorted("col-holder", &["node-10", "12e4", "Node-9"], false),
            ["12e4", "Node-9", "node-10"]
        );
    }

    #[test]
    fn dates_of_custom_columns_sort_by_time_and_missing_columns_are_reported() {
        let label = DetailLabel::Name("Renewed".to_owned());
        let kind = CustomKind {
            page: "crd/example.test/widgets",
            group: "example.test".to_owned(),
            version: "v1".to_owned(),
            kind: "Widget".to_owned(),
            plural: "widgets".to_owned(),
            namespaced: true,
            columns: vec![PrinterColumn::new("Renewed", "date", ".at")],
        };
        let old = "2020-01-01T00:00:00Z";
        let recent = "2026-01-01T02:00:00+02:00";
        let future = "2999-01-01T00:00:00Z";
        // By age: the youngest first.
        assert_eq!(
            sorted_as(
                label.clone(),
                Some(&kind),
                &[old, "", future, recent],
                false
            ),
            [future, recent, old, ""]
        );
        let list = ResourceList {
            columns: Vec::new(),
            namespaced: false,
            has_age: false,
            rows: Vec::new(),
        };
        for column in [
            SortColumn::Kind(label),
            SortColumn::Namespace,
            SortColumn::Age,
        ] {
            assert!(resource_values(Some(&kind), &list, &column).is_none());
        }
    }

    #[test]
    fn pods_sort_by_creation_time_and_ties_keep_their_order() {
        let pod = |name: &str, created, restarts| PodRow {
            name: name.to_owned(),
            namespace: "shop".to_owned(),
            uid: None,
            phase: "Running".to_owned(),
            ready: "1/1".to_owned(),
            restarts,
            node: String::new(),
            age: String::new(),
            created,
            ports: Vec::new(),
            containers: Vec::new(),
            default_container: None,
        };
        let pods = [
            pod("a", Some(100), 2),
            pod("b", None, 11),
            pod("c", Some(5_000), 2),
        ];
        let order = |column, descending| {
            let values = pod_values(&pods, &column).expect("a column");
            let mut order = vec![0, 1, 2];
            sort_order(&mut order, &values, descending);
            order
        };
        assert_eq!(order(SortColumn::Age, false), [2, 0, 1]);
        assert_eq!(order(SortColumn::Age, true), [0, 2, 1]);
        let restarts = || SortColumn::Kind(DetailLabel::Key("pod-restarts"));
        assert_eq!(order(restarts(), false), [0, 2, 1]);
        assert_eq!(order(restarts(), true), [1, 0, 2]);
    }

    #[test]
    fn names_compare_the_numbers_inside() {
        assert_eq!(natural("web-2", "web-10"), Ordering::Less);
        assert_eq!(natural("10.0.0.9", "10.0.0.10"), Ordering::Less);
        assert_eq!(natural("web", "web-1"), Ordering::Less);
        assert_eq!(natural("a01", "a1"), Ordering::Equal);
    }
}
