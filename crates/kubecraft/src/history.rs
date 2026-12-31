//! Time ranges of the usage graphs and the cache of histories read from Prometheus.

use std::sync::Arc;
use std::time::{Duration, Instant};

use kubecraft_core::prometheus::{
    HistoryError, HistoryMetric, HistoryTarget, PrometheusEndpoint, PrometheusSetting, SeriesKind,
    UsageHistory,
};
use kubecraft_l10n::{text, text_with_args};

use crate::charts::MetricUnit;

/// Histories kept so going back to a tab or range shows it at once.
const MAX_ENTRIES: usize = 16;
const MIN_REFRESH_SECS: f64 = 30.0;
const MAX_REFRESH_SECS: f64 = 300.0;
const RETRY_AFTER: Duration = Duration::from_secs(60);

pub type SeriesPoints = Arc<Vec<(f64, Option<f64>)>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeRange {
    FiveMinutes,
    FifteenMinutes,
    OneHour,
    TwoHours,
    FourHours,
    OneDay,
    TwoDays,
    OneWeek,
    OneMonth,
    TwoMonths,
}

impl TimeRange {
    pub const ALL: [Self; 10] = [
        Self::FiveMinutes,
        Self::FifteenMinutes,
        Self::OneHour,
        Self::TwoHours,
        Self::FourHours,
        Self::OneDay,
        Self::TwoDays,
        Self::OneWeek,
        Self::OneMonth,
        Self::TwoMonths,
    ];
    /// Ranges covered by the metrics-server samples kept in memory.
    pub const LIVE: [Self; 3] = [Self::FiveMinutes, Self::FifteenMinutes, Self::OneHour];

    pub fn secs(self) -> u64 {
        const HOUR: u64 = 3600;
        const DAY: u64 = 24 * HOUR;
        match self {
            Self::FiveMinutes => 300,
            Self::FifteenMinutes => 900,
            Self::OneHour => HOUR,
            Self::TwoHours => 2 * HOUR,
            Self::FourHours => 4 * HOUR,
            Self::OneDay => DAY,
            Self::TwoDays => 2 * DAY,
            Self::OneWeek => 7 * DAY,
            Self::OneMonth => 30 * DAY,
            Self::TwoMonths => 60 * DAY,
        }
    }

    pub fn label_key(self) -> &'static str {
        match self {
            Self::FiveMinutes => "range-5m",
            Self::FifteenMinutes => "range-15m",
            Self::OneHour => "range-1h",
            Self::TwoHours => "range-2h",
            Self::FourHours => "range-4h",
            Self::OneDay => "range-24h",
            Self::TwoDays => "range-48h",
            Self::OneWeek => "range-1w",
            Self::OneMonth => "range-1mo",
            Self::TwoMonths => "range-2mo",
        }
    }

    /// Position among [`Self::LIVE`], or `None` for a range only Prometheus can cover.
    pub fn live_index(self) -> Option<usize> {
        Self::LIVE.iter().position(|range| *range == self)
    }

    /// Whether Prometheus is asked first. Shorter ranges favour the live samples, which are
    /// both finer and more recent.
    pub fn prefers_prometheus(self) -> bool {
        self.secs() >= Self::OneHour.secs()
    }
}

pub fn metric_unit(metric: HistoryMetric) -> MetricUnit {
    match metric {
        HistoryMetric::Cpu => MetricUnit::Cpu,
        HistoryMetric::Memory => MetricUnit::Memory,
        HistoryMetric::Network => MetricUnit::ByteRate,
        HistoryMetric::Filesystem => MetricUnit::Bytes,
        HistoryMetric::Pods => MetricUnit::Pods,
    }
}

/// What one graph shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryKey {
    pub target: HistoryTarget,
    pub metric: HistoryMetric,
    pub range: TimeRange,
}

/// A history ready to draw.
pub struct HistoryChart {
    pub endpoint: PrometheusEndpoint,
    pub end: f64,
    pub step: f64,
    pub series: Vec<(SeriesKind, SeriesPoints)>,
}

impl HistoryChart {
    pub fn is_empty(&self) -> bool {
        self.series
            .iter()
            .all(|(kind, points)| *kind == SeriesKind::Capacity || points.is_empty())
    }
}

impl From<UsageHistory> for HistoryChart {
    fn from(history: UsageHistory) -> Self {
        Self {
            endpoint: history.endpoint,
            end: history.end_unix,
            step: history.step_secs,
            series: history
                .series
                .into_iter()
                .map(|series| {
                    let points = series
                        .points
                        .into_iter()
                        .map(|(at, value)| (at, Some(value)))
                        .collect();
                    (series.kind, Arc::new(points))
                })
                .collect(),
        }
    }
}

struct Entry {
    key: HistoryKey,
    chart: Option<Arc<HistoryChart>>,
    /// Failure of the last request; an older chart is kept beside it.
    error: Option<String>,
    refresh_at: Instant,
}

struct Task {
    key: HistoryKey,
    request: u64,
    abort: tokio::task::AbortHandle,
}

/// Prometheus state of the open context.
#[derive(Default)]
pub struct Histories {
    /// The stored setting, read when first needed.
    pub setting: Option<Result<PrometheusSetting, String>>,
    /// The Service found by detection, reused until it fails.
    pub detected: Option<PrometheusEndpoint>,
    /// The history the current frame wants to show.
    pub wanted: Option<HistoryKey>,
    entries: Vec<Entry>,
    task: Option<Task>,
    last_request: u64,
}

impl Histories {
    /// Forgets everything about the context, including a running request.
    pub fn reset(&mut self) {
        let last_request = self.last_request;
        self.stop();
        *self = Self {
            last_request,
            ..Self::default()
        };
    }

    pub fn stop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort.abort();
        }
    }

    pub fn is_loading(&self, key: &HistoryKey) -> bool {
        self.task.as_ref().is_some_and(|task| task.key == *key)
    }

    pub fn get(&self, key: &HistoryKey) -> (Option<Arc<HistoryChart>>, Option<String>) {
        self.entries
            .iter()
            .find(|entry| entry.key == *key)
            .map(|entry| (entry.chart.clone(), entry.error.clone()))
            .unwrap_or_default()
    }

    /// Time left before `key` must be requested again; zero when it is due.
    pub fn fresh_for(&self, key: &HistoryKey, now: Instant) -> Duration {
        self.entries
            .iter()
            .find(|entry| entry.key == *key)
            .map_or(Duration::ZERO, |entry| {
                entry.refresh_at.saturating_duration_since(now)
            })
    }

    pub fn next_request(&mut self) -> u64 {
        self.last_request = self.last_request.wrapping_add(1);
        self.last_request
    }

    pub fn started(&mut self, key: HistoryKey, request: u64, abort: tokio::task::AbortHandle) {
        self.stop();
        self.task = Some(Task {
            key,
            request,
            abort,
        });
    }

    /// Records an answer, unless its request was replaced meanwhile.
    pub fn finished(&mut self, request: u64, result: Result<HistoryChart, String>, now: Instant) {
        let Some(task) = self.task.take_if(|task| task.request == request) else {
            return;
        };
        let position = self.entries.iter().position(|entry| entry.key == task.key);
        let previous = position.map(|position| self.entries.remove(position));
        let entry = match result {
            Ok(chart) => {
                self.detected = Some(chart.endpoint.clone());
                let refresh = chart.step.clamp(MIN_REFRESH_SECS, MAX_REFRESH_SECS);
                Entry {
                    key: task.key,
                    chart: Some(Arc::new(chart)),
                    error: None,
                    refresh_at: now + Duration::from_secs_f64(refresh),
                }
            }
            Err(message) => {
                self.detected = None;
                Entry {
                    key: task.key,
                    chart: previous.and_then(|entry| entry.chart),
                    error: Some(message),
                    refresh_at: now + RETRY_AFTER,
                }
            }
        };
        self.entries.push(entry);
        if self.entries.len() > MAX_ENTRIES {
            self.entries.remove(0);
        }
    }
}

pub fn error_text(error: &HistoryError) -> String {
    match error {
        HistoryError::NotDetected => text("prometheus-not-detected"),
        HistoryError::NoSelector => text("prometheus-no-selector"),
        HistoryError::NoPods => text("prometheus-no-pods"),
        HistoryError::Forbidden(endpoint) => text_with_args(
            "prometheus-forbidden",
            &[
                ("endpoint", endpoint.to_string()),
                ("namespace", endpoint.namespace.clone()),
            ],
        ),
        HistoryError::Core(error) => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(range: TimeRange) -> HistoryKey {
        HistoryKey {
            target: HistoryTarget::Cluster,
            metric: HistoryMetric::Cpu,
            range,
        }
    }

    fn chart() -> HistoryChart {
        HistoryChart {
            endpoint: PrometheusEndpoint {
                namespace: "monitoring".to_owned(),
                service: "prometheus".to_owned(),
                port: "9090".to_owned(),
                https: false,
                path_prefix: String::new(),
            },
            end: 100.0,
            step: 15.0,
            series: vec![(SeriesKind::Usage, Arc::new(vec![(100.0, Some(1.0))]))],
        }
    }

    fn start(histories: &mut Histories, range: TimeRange) -> u64 {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .expect("runtime");
        let request = histories.next_request();
        let abort = runtime.spawn(std::future::pending::<()>()).abort_handle();
        histories.started(key(range), request, abort);
        request
    }

    #[test]
    fn answers_to_replaced_or_reset_requests_are_ignored() {
        let now = Instant::now();
        let mut histories = Histories::default();
        let old = start(&mut histories, TimeRange::OneHour);
        let new = start(&mut histories, TimeRange::OneDay);
        histories.finished(old, Ok(chart()), now);
        assert!(histories.get(&key(TimeRange::OneHour)).0.is_none());
        assert!(histories.is_loading(&key(TimeRange::OneDay)));
        histories.reset();
        histories.finished(new, Ok(chart()), now);
        assert!(histories.get(&key(TimeRange::OneDay)).0.is_none());
        assert!(histories.next_request() > new);
    }

    #[test]
    fn a_failed_refresh_keeps_the_previous_chart() {
        let now = Instant::now();
        let mut histories = Histories::default();
        let wanted = key(TimeRange::OneHour);
        let request = start(&mut histories, TimeRange::OneHour);
        histories.finished(request, Ok(chart()), now);
        assert!(histories.detected.is_some());
        assert_eq!(histories.fresh_for(&wanted, now), Duration::from_secs(30));
        let request = start(&mut histories, TimeRange::OneHour);
        histories.finished(request, Err("boom".to_owned()), now);
        let (chart, error) = histories.get(&wanted);
        assert!(chart.is_some());
        assert_eq!(error.as_deref(), Some("boom"));
        assert!(histories.detected.is_none(), "detection runs again");
        assert_eq!(histories.fresh_for(&wanted, now), RETRY_AFTER);
    }

    #[test]
    fn the_cache_is_bounded() {
        let now = Instant::now();
        let mut histories = Histories::default();
        for index in 0..MAX_ENTRIES + 3 {
            let request = histories.next_request();
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .build()
                .expect("runtime");
            let abort = runtime.spawn(async {}).abort_handle();
            let key = HistoryKey {
                target: HistoryTarget::Node {
                    name: index.to_string(),
                },
                ..key(TimeRange::OneHour)
            };
            histories.started(key, request, abort);
            histories.finished(request, Ok(chart()), now);
        }
        assert_eq!(histories.entries.len(), MAX_ENTRIES);
    }

    #[test]
    fn every_range_has_a_label_and_grows() {
        for pair in TimeRange::ALL.windows(2) {
            assert!(pair[0].secs() < pair[1].secs());
        }
        for range in TimeRange::ALL {
            assert_ne!(text(range.label_key()), range.label_key());
        }
        assert_eq!(TimeRange::OneHour.live_index(), Some(2));
        assert_eq!(TimeRange::OneDay.live_index(), None);
        assert!(!TimeRange::FifteenMinutes.prefers_prometheus());
    }
}
