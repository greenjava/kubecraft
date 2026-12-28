//! Lightweight time-series, donut and legend widgets drawn with egui's painter.
//!
//! Kubecraft keeps its metrics history in memory from metrics-server samples, so these
//! widgets take plain point lists and constant reference lines instead of depending on a
//! plotting crate.

use std::sync::Arc;

use egui::{Align2, Color32, Label, Pos2, Rect, RichText, Sense, Stroke, pos2, vec2};

use crate::theme::{Palette, text};

const STALE_SAMPLE_SECS: f64 = 10.0;
const MAX_SAMPLE_GAP_SECS: f64 = 15.0;

/// A point in an in-memory usage history, relative to the application start time.
///
/// Each measurement is optional so an unavailable metric section does not write zeroes
/// into a series whose data is actually missing.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UsagePoint {
    pub at: f64,
    pub cpu: Option<f64>,
    pub memory: Option<f64>,
    pub pods: Option<f64>,
}

/// Unit used to format a graph's values and axis ticks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetricUnit {
    Cpu,
    Memory,
    Pods,
}

fn localized(id: &str, args: &[(&str, String)]) -> String {
    kubecraft_l10n::text_with_args(id, args)
}

impl MetricUnit {
    pub fn format(self, value: f64) -> String {
        match self {
            Self::Cpu => {
                if value >= 1000.0 {
                    localized(
                        "graph-cpu-cores",
                        &[("value", format!("{:.2}", value / 1000.0))],
                    )
                } else {
                    let formatted = if value >= 1.0 || value == 0.0 {
                        format!("{value:.0}")
                    } else {
                        format!("{value:.2}")
                    };
                    localized("graph-cpu-millicores", &[("value", formatted)])
                }
            }
            Self::Memory => {
                const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
                const MIB: f64 = 1024.0 * 1024.0;
                if value >= GIB {
                    localized(
                        "graph-memory-gibibytes",
                        &[("value", format!("{:.2}", value / GIB))],
                    )
                } else if value >= MIB || value == 0.0 {
                    localized(
                        "graph-memory-mebibytes",
                        &[("value", format!("{:.1}", value / MIB))],
                    )
                } else {
                    localized(
                        "graph-memory-kibibytes",
                        &[("value", format!("{:.1}", value / 1024.0))],
                    )
                }
            }
            Self::Pods => format!("{value:.0}"),
        }
    }

    fn axis(self, value: f64, axis_max: f64) -> String {
        match self {
            Self::Cpu => {
                if axis_max >= 1000.0 {
                    format!("{:.1}", value / 1000.0)
                } else {
                    localized("graph-cpu-millicores", &[("value", format!("{value:.0}"))])
                }
            }
            Self::Memory => {
                const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
                const MIB: f64 = 1024.0 * 1024.0;
                if value >= GIB {
                    localized(
                        "graph-memory-gibibytes-short",
                        &[("value", format!("{:.1}", value / GIB))],
                    )
                } else if value >= MIB {
                    localized(
                        "graph-memory-mebibytes-short",
                        &[("value", format!("{:.0}", value / MIB))],
                    )
                } else if value > 0.0 {
                    localized(
                        "graph-memory-kibibytes-short",
                        &[("value", format!("{:.0}", value / 1024.0))],
                    )
                } else {
                    "0".to_owned()
                }
            }
            Self::Pods => format!("{value:.0}"),
        }
    }
}

/// One line of a time-series chart: either sampled history or a constant reference value.
#[derive(Clone, Debug)]
pub struct ChartSeries {
    pub label: String,
    pub color: Color32,
    pub data: ChartData,
}

#[derive(Clone, Debug)]
pub enum ChartData {
    History(Arc<Vec<(f64, Option<f64>)>>),
    Constant(f64),
}

impl ChartSeries {
    /// Message key label for a series, using callers' localized text.
    pub fn new(label: impl Into<String>, color: Color32, data: ChartData) -> Self {
        Self {
            label: label.into(),
            color,
            data,
        }
    }

    /// Latest measured value, or `None` when the newest sample is older than two polling
    /// intervals so the legend does not present stale usage as current.
    pub fn current(&self, now: f64) -> Option<f64> {
        match &self.data {
            ChartData::History(points) => {
                let (at, value) = points.last()?;
                if now - *at > STALE_SAMPLE_SECS {
                    return None;
                }
                value.filter(|value| value.is_finite())
            }
            ChartData::Constant(value) => Some(*value),
        }
    }
}

/// Colours matching the Freelens graph legend, adapted for the active appearance.
pub struct ChartColors {
    pub usage: Color32,
    pub requests: Color32,
    pub limits: Color32,
    pub allocatable: Color32,
    pub capacity: Color32,
}

const fn rgb(hex: u32) -> Color32 {
    Color32::from_rgb(
        ((hex >> 16) & 0xff) as u8,
        ((hex >> 8) & 0xff) as u8,
        (hex & 0xff) as u8,
    )
}

pub fn chart_colors(p: &Palette) -> ChartColors {
    let dark = p.is_dark();
    ChartColors {
        usage: p.color_info,
        requests: p.color_success,
        limits: if dark { rgb(0xce93d8) } else { rgb(0x9c27b0) },
        allocatable: if dark { rgb(0x8ab4f8) } else { rgb(0x1f3a5f) },
        capacity: if dark { rgb(0x9aa0a6) } else { rgb(0x6b7278) },
    }
}

/// Draws a constant series. Each position in the chart has its own dash pattern, so lines can
/// be told apart, and matched with the legend, without relying on colour.
fn constant_line(painter: &egui::Painter, ends: [Pos2; 2], color: Color32, index: usize) {
    let stroke = Stroke::new(2.0, color);
    let (dash, gap) = match index % 4 {
        1 => (7.0, 3.0),
        2 => (2.0, 3.0),
        3 => (12.0, 5.0),
        _ => {
            painter.line_segment(ends, stroke);
            return;
        }
    };
    painter.extend(egui::Shape::dashed_line(&ends, stroke, dash, gap));
}

/// Draws a CPU/memory/count time-series chart with grid lines and relative time labels.
pub fn time_series_chart(
    ui: &mut egui::Ui,
    p: &Palette,
    series: &[ChartSeries],
    now: f64,
    range_secs: f64,
    unit: MetricUnit,
    height: f32,
) {
    let width = ui.available_width().max(120.0);
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 3.0, p.main_bg);

    let plot = Rect::from_min_max(
        pos2(rect.left() + 54.0, rect.top() + 10.0),
        pos2(rect.right() - 16.0, rect.bottom() - 22.0),
    );
    if plot.width() <= 10.0 || plot.height() <= 10.0 {
        return;
    }
    let start = now - range_secs;
    let mut max = 0.0_f64;
    for line in series {
        match &line.data {
            ChartData::History(points) => {
                for (at, value) in points.iter() {
                    if *at >= start
                        && *at <= now
                        && let Some(value) = value
                        && value.is_finite()
                    {
                        max = max.max(*value);
                    }
                }
            }
            ChartData::Constant(value) => {
                if value.is_finite() {
                    max = max.max(*value);
                }
            }
        }
    }
    let max = if max > 0.0 { max * 1.12 } else { 1.0 };

    for tick in 0..=4 {
        let fraction = tick as f32 / 4.0;
        let y = plot.bottom() - plot.height() * fraction;
        painter.line_segment(
            [pos2(plot.left(), y), pos2(plot.right(), y)],
            Stroke::new(1.0, p.border),
        );
        painter.text(
            pos2(plot.left() - 6.0, y),
            Align2::RIGHT_CENTER,
            unit.axis(max * fraction as f64, max),
            crate::widgets::font(text::SMALL),
            p.text_primary,
        );
    }

    // From the newest label, which ends with the plot, to the oldest; a label that would touch
    // the one after it is left out, as their length depends on the language.
    let mut next_left = f32::INFINITY;
    for tick in (0..=4).rev() {
        let fraction = tick as f32 / 4.0;
        let x = plot.left() + plot.width() * fraction;
        let offset = -range_secs * (1.0 - fraction as f64);
        let galley = painter.layout_no_wrap(
            relative_time_label(offset),
            crate::widgets::font(text::SMALL),
            p.text_primary,
        );
        let width = galley.size().x;
        let left = if tick == 4 {
            x - width
        } else {
            x - width * 0.5
        };
        if left + width + 4.0 > next_left {
            continue;
        }
        next_left = left;
        painter.galley(pos2(left, plot.bottom() + 4.0), galley, p.text_primary);
    }

    let clip = painter.with_clip_rect(plot);
    for (index, line) in series.iter().enumerate() {
        match &line.data {
            ChartData::History(points) => {
                for run in history_runs(points.as_slice(), start, now, MAX_SAMPLE_GAP_SECS) {
                    let mapped: Vec<Pos2> = run
                        .into_iter()
                        .map(|(at, value)| {
                            let x = plot.left()
                                + plot.width() * ((at - start) / range_secs).clamp(0.0, 1.0) as f32;
                            let y = plot.bottom()
                                - (plot.height() * (value / max) as f32).clamp(0.0, plot.height());
                            pos2(x, y)
                        })
                        .collect();
                    if mapped.len() >= 2 {
                        clip.add(egui::Shape::line(mapped, Stroke::new(2.0, line.color)));
                    } else if let Some(point) = mapped.first() {
                        clip.circle_filled(*point, 2.5, line.color);
                    }
                }
            }
            ChartData::Constant(value) => {
                if value.is_finite() {
                    let y = plot.bottom()
                        - (plot.height() * (*value / max) as f32).clamp(0.0, plot.height());
                    constant_line(
                        &clip,
                        [pos2(plot.left(), y), pos2(plot.right(), y)],
                        line.color,
                        index,
                    );
                }
            }
        }
    }

    let has_history = series.iter().any(|line| match &line.data {
        ChartData::History(points) => points.iter().any(|(at, value)| {
            *at >= start && *at <= now && value.is_some_and(|value| value.is_finite())
        }),
        ChartData::Constant(_) => false,
    });
    if !has_history {
        painter.text(
            plot.center(),
            Align2::CENTER_CENTER,
            kubecraft_l10n::text("graph-no-data"),
            crate::widgets::font(text::SMALL),
            p.text_primary,
        );
    }
}

pub fn chart_legend(
    ui: &mut egui::Ui,
    p: &Palette,
    series: &[ChartSeries],
    unit: MetricUnit,
    now: f64,
) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(12.0, 4.0);
        for (index, line) in series.iter().enumerate() {
            let value = line
                .current(now)
                .map_or_else(|| "—".to_owned(), |value| unit.format(value));
            let text = localized(
                "graph-legend-value",
                &[("label", line.label.clone()), ("value", value)],
            );
            let font = crate::widgets::font(text::SMALL);
            let text_width = ui
                .painter()
                .layout_no_wrap(text.clone(), font, p.text_primary)
                .size()
                .x;
            ui.allocate_ui_with_layout(
                vec2(text_width + 36.0, 18.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    let (swatch, _) = ui.allocate_exact_size(vec2(24.0, 3.0), Sense::hover());
                    let ends = [swatch.left_center(), swatch.right_center()];
                    match &line.data {
                        ChartData::History(_) => {
                            ui.painter()
                                .line_segment(ends, Stroke::new(2.0, line.color));
                        }
                        ChartData::Constant(_) => {
                            constant_line(ui.painter(), ends, line.color, index);
                        }
                    }
                    ui.add(
                        Label::new(RichText::new(text).size(text::SMALL).color(p.text_primary))
                            .selectable(false),
                    );
                },
            );
        }
    });
}

/// Draws a donut gauge with the usage fraction and an optional requests arc.
pub fn donut_chart(
    ui: &mut egui::Ui,
    p: &Palette,
    diameter: f32,
    usage_fraction: f64,
    requests_fraction: Option<f64>,
    color: Color32,
    center_label: &str,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(diameter, diameter), Sense::hover());
    let center = rect.center();
    let radius = (diameter * 0.5 - 10.0).max(12.0);
    let painter = ui.painter_at(rect);
    painter.circle_stroke(center, radius, Stroke::new(9.0, p.layout_bg));
    draw_arc(&painter, center, radius, usage_fraction, color, 9.0);
    if let Some(fraction) = requests_fraction {
        painter.circle_stroke(center, radius - 11.0, Stroke::new(4.0, p.layout_bg));
        draw_arc(
            &painter,
            center,
            radius - 11.0,
            fraction,
            p.color_success,
            4.0,
        );
    }
    painter.text(
        center,
        Align2::CENTER_CENTER,
        center_label,
        crate::widgets::font(text::DENSE),
        p.text_accent,
    );
}

fn draw_arc(
    painter: &egui::Painter,
    center: Pos2,
    radius: f32,
    fraction: f64,
    color: Color32,
    width: f32,
) {
    let fraction = fraction.clamp(0.0, 1.0);
    if fraction <= 0.0 {
        return;
    }
    let steps = ((fraction * 64.0).ceil() as usize).max(2);
    let start = -std::f64::consts::FRAC_PI_2;
    let end = start + fraction * std::f64::consts::TAU;
    let points: Vec<Pos2> = (0..=steps)
        .map(|step| {
            let angle = start + (end - start) * step as f64 / steps as f64;
            pos2(
                center.x + radius * angle.cos() as f32,
                center.y + radius * angle.sin() as f32,
            )
        })
        .collect();
    if points.len() >= 2 {
        let first = points[0];
        let last = points[points.len() - 1];
        painter.add(egui::Shape::line(points, Stroke::new(width, color)));
        painter.circle_filled(first, width * 0.5, color);
        painter.circle_filled(last, width * 0.5, color);
    }
}

/// A compact legend row for a donut card.
pub fn legend_row(ui: &mut egui::Ui, p: &Palette, color: Color32, label: &str, value: &str) {
    ui.horizontal_wrapped(|ui| {
        let (dot, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
        ui.painter().circle_filled(dot.center(), 3.0, color);
        let text = localized(
            "graph-legend-value",
            &[("label", label.to_owned()), ("value", value.to_owned())],
        );
        ui.add(Label::new(RichText::new(text).size(text::SMALL).color(p.text_primary)).wrap());
    });
}

/// Splits history into contiguous measured runs, breaking at missing observations and
/// polling gaps so the chart never draws a line across unmeasured time.
fn history_runs(
    points: &[(f64, Option<f64>)],
    start: f64,
    now: f64,
    max_gap: f64,
) -> Vec<Vec<(f64, f64)>> {
    let mut runs = Vec::new();
    let mut current = Vec::new();
    let mut previous_at = None;
    for (at, value) in points {
        if *at < start || *at > now {
            continue;
        }
        match value {
            Some(value) if value.is_finite() => {
                if previous_at.is_some_and(|previous| *at - previous > max_gap)
                    && !current.is_empty()
                {
                    runs.push(std::mem::take(&mut current));
                }
                current.push((*at, *value));
                previous_at = Some(*at);
            }
            _ => {
                if !current.is_empty() {
                    runs.push(std::mem::take(&mut current));
                }
                previous_at = None;
            }
        }
    }
    if !current.is_empty() {
        runs.push(current);
    }
    runs
}

fn relative_time_label(offset_secs: f64) -> String {
    let secs = offset_secs.abs().round() as i64;
    if secs == 0 {
        kubecraft_l10n::text("graph-now")
    } else if secs >= 3600 && secs % 3600 == 0 {
        localized("graph-ago-hours", &[("count", (secs / 3600).to_string())])
    } else if secs >= 60 {
        localized("graph-ago-minutes", &[("count", (secs / 60).to_string())])
    } else {
        localized("graph-ago-seconds", &[("count", secs.to_string())])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_and_memory_units_format_human_values() {
        assert_eq!(MetricUnit::Cpu.format(1500.0), "1.50 cores");
        assert_eq!(MetricUnit::Cpu.format(250.0), "250m");
        assert_eq!(MetricUnit::Cpu.format(0.25), "0.25m");
        assert_eq!(MetricUnit::Cpu.axis(0.0, 1600.0), "0.0");
        assert_eq!(MetricUnit::Cpu.axis(500.0, 1600.0), "0.5");
        assert_eq!(MetricUnit::Cpu.axis(1600.0, 1600.0), "1.6");
        assert_eq!(MetricUnit::Cpu.axis(500.0, 500.0), "500m");
        assert_eq!(
            MetricUnit::Memory.format(1024.0 * 1024.0 * 1024.0),
            "1.00 GiB"
        );
        assert_eq!(MetricUnit::Memory.format(2048.0), "2.0 KiB");
        assert_eq!(
            MetricUnit::Memory.axis(
                2.0 * 1024.0 * 1024.0 * 1024.0,
                2.0 * 1024.0 * 1024.0 * 1024.0
            ),
            "2.0Gi"
        );
        assert_eq!(MetricUnit::Pods.format(133.0), "133");
    }

    #[test]
    fn relative_time_labels_use_hours_minutes_and_seconds() {
        assert_eq!(relative_time_label(0.0), "now");
        assert_eq!(relative_time_label(-3600.0), "-1h");
        assert_eq!(relative_time_label(-2700.0), "-45m");
        assert_eq!(relative_time_label(-45.0), "-45s");
    }

    #[test]
    fn chart_series_current_returns_recent_history_or_constant() {
        let history = ChartSeries::new(
            "Usage",
            Color32::WHITE,
            ChartData::History(Arc::new(vec![(0.0, Some(10.0)), (5.0, Some(20.0))])),
        );
        assert_eq!(history.current(6.0), Some(20.0));
        assert_eq!(history.current(20.0), None);
        let missing_tail = ChartSeries::new(
            "Usage",
            Color32::WHITE,
            ChartData::History(Arc::new(vec![(0.0, Some(10.0)), (5.0, None)])),
        );
        assert_eq!(missing_tail.current(6.0), None);
        let constant = ChartSeries::new("Capacity", Color32::WHITE, ChartData::Constant(100.0));
        assert_eq!(constant.current(1000.0), Some(100.0));
        assert_eq!(
            ChartSeries::new(
                "Usage",
                Color32::WHITE,
                ChartData::History(Arc::new(Vec::new()))
            )
            .current(1.0),
            None
        );
    }

    #[test]
    fn history_runs_break_on_missing_samples_and_polling_gaps() {
        let points = vec![
            (0.0, Some(1.0)),
            (5.0, None),
            (10.0, Some(3.0)),
            (15.0, Some(4.0)),
            (40.0, Some(5.0)),
            (45.0, Some(6.0)),
        ];
        let runs = history_runs(&points, 0.0, 50.0, MAX_SAMPLE_GAP_SECS);
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0], vec![(0.0, 1.0)]);
        assert_eq!(runs[1], vec![(10.0, 3.0), (15.0, 4.0)]);
        assert_eq!(runs[2], vec![(40.0, 5.0), (45.0, 6.0)]);
    }

    #[test]
    fn series_colours_stand_out_from_the_chart_surfaces() {
        use crate::theme::contrast_ratio;
        for dark in [false, true] {
            let p = Palette::of(dark);
            let colors = chart_colors(&p);
            for (name, color) in [
                ("usage", colors.usage),
                ("requests", colors.requests),
                ("limits", colors.limits),
                ("allocatable", colors.allocatable),
                ("capacity", colors.capacity),
            ] {
                for surface in [p.main_bg, p.content_bg] {
                    let ratio = contrast_ratio(color, surface);
                    assert!(ratio >= 3.0, "{name} contrast {ratio:.2} (dark={dark})");
                }
            }
        }
    }
}
