//! Lightweight time-series, donut and legend widgets drawn with egui's painter.
//!
//! Histories come either from the metrics-server samples kept in memory or from Prometheus,
//! so these widgets take plain point lists and constant reference lines instead of depending
//! on a plotting crate.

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
    /// An amount of data, from bytes to tebibytes.
    Bytes,
    /// Bytes per second.
    ByteRate,
    Pods,
}

/// Divisor and message keys (amount, rate) of the binary unit that suits `value`.
fn byte_unit(value: f64) -> (f64, &'static str, &'static str) {
    const KIB: f64 = 1024.0;
    if value >= KIB.powi(4) {
        (KIB.powi(4), "graph-bytes-tib", "graph-rate-tib")
    } else if value >= KIB.powi(3) {
        (KIB.powi(3), "graph-bytes-gib", "graph-rate-gib")
    } else if value >= KIB.powi(2) {
        (KIB.powi(2), "graph-bytes-mib", "graph-rate-mib")
    } else if value >= KIB {
        (KIB, "graph-bytes-kib", "graph-rate-kib")
    } else {
        (1.0, "graph-bytes-b", "graph-rate-b")
    }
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
            Self::Bytes | Self::ByteRate => {
                let (divisor, amount, rate) = byte_unit(value);
                let key = if self == Self::Bytes { amount } else { rate };
                localized(key, &[("value", format!("{:.1}", value / divisor))])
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
            Self::Bytes | Self::ByteRate => {
                // One unit for the whole axis, so its labels compare at a glance.
                let (divisor, amount, _) = byte_unit(axis_max);
                localized(amount, &[("value", format!("{:.1}", value / divisor))])
            }
            Self::Pods => format!("{value:.0}"),
        }
    }
}

/// The time span of a chart and how its samples and labels read.
#[derive(Clone, Debug)]
pub struct TimeAxis {
    now: f64,
    range_secs: f64,
    max_gap: f64,
    stale: f64,
    /// Timezone name for clock labels over Unix times; `None` for labels relative to now.
    clock: Option<String>,
}

impl TimeAxis {
    /// Samples kept in memory, timed from the application start.
    pub fn live(now: f64, range_secs: f64) -> Self {
        Self {
            now,
            range_secs,
            max_gap: MAX_SAMPLE_GAP_SECS,
            stale: STALE_SAMPLE_SECS,
            clock: None,
        }
    }

    /// Samples at Unix times, one every `step_secs`, ending at `end`.
    pub fn clock(end: f64, range_secs: f64, step_secs: f64, timezone: &str) -> Self {
        Self {
            now: end,
            range_secs,
            max_gap: step_secs * 1.5,
            stale: 60.0,
            clock: Some(timezone.to_owned()),
        }
    }

    fn start(&self) -> f64 {
        self.now - self.range_secs
    }

    fn tick_label(&self, at: f64) -> String {
        let Some(timezone) = &self.clock else {
            return relative_time_label(at - self.now);
        };
        // `YYYY-MM-DD HH:MM`, without what the range makes obvious.
        let label = clock_label(timezone, at);
        let part = if self.range_secs <= 24.0 * 3600.0 {
            label.get(11..)
        } else if self.range_secs <= 7.0 * 24.0 * 3600.0 {
            label.get(5..)
        } else {
            label.get(5..10)
        };
        part.unwrap_or(&label).to_owned()
    }

    fn sample_label(&self, at: f64) -> String {
        match &self.clock {
            Some(timezone) => clock_label(timezone, at),
            None => relative_time_label(at - self.now),
        }
    }
}

fn clock_label(timezone: &str, at: f64) -> String {
    kubecraft_core::preferences::format_unix_clock(timezone, at as i64)
}

/// One line of a time-series chart: either sampled history or a constant reference value.
#[derive(Clone, Debug)]
pub struct ChartSeries {
    pub label: String,
    pub color: Color32,
    pub data: ChartData,
    fill: bool,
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
            fill: true,
        }
    }

    /// Leaves the area under a history empty, for one that bounds the others.
    pub fn without_fill(mut self) -> Self {
        self.fill = false;
        self
    }

    /// Latest measured value, or `None` when the newest sample is too old for the legend to
    /// present it as current.
    pub fn current(&self, axis: &TimeAxis) -> Option<f64> {
        match &self.data {
            ChartData::History(points) => {
                let (at, value) = points.last()?;
                if axis.now - *at > axis.stale {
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

/// Draws a time-series chart with grid lines, time labels and the values under the pointer.
pub fn time_series_chart(
    ui: &mut egui::Ui,
    p: &Palette,
    series: &[ChartSeries],
    axis: &TimeAxis,
    unit: MetricUnit,
    height: f32,
) {
    let (now, range_secs) = (axis.now, axis.range_secs);
    let width = ui.available_width().max(120.0);
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 3.0, p.main_bg);

    let start = axis.start();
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

    let value_labels: Vec<_> = (0..=4)
        .map(|tick| {
            painter.layout_no_wrap(
                unit.axis(max * f64::from(tick) / 4.0, max),
                crate::widgets::font(text::SMALL),
                p.text_primary,
            )
        })
        .collect();
    let labels_width = value_labels
        .iter()
        .map(|galley| galley.size().x + 12.0)
        .fold(54.0, f32::max);
    let plot = Rect::from_min_max(
        pos2(rect.left() + labels_width, rect.top() + 10.0),
        pos2(rect.right() - 16.0, rect.bottom() - 22.0),
    );
    if plot.width() <= 10.0 || plot.height() <= 10.0 {
        return;
    }

    for (tick, galley) in value_labels.into_iter().enumerate() {
        let fraction = tick as f32 / 4.0;
        let y = plot.bottom() - plot.height() * fraction;
        painter.line_segment(
            [pos2(plot.left(), y), pos2(plot.right(), y)],
            Stroke::new(1.0, p.border),
        );
        let size = galley.size();
        painter.galley(
            pos2(plot.left() - 6.0 - size.x, y - size.y * 0.5),
            galley,
            p.text_primary,
        );
    }

    // From the newest label, which ends with the plot, to the oldest; a label that would touch
    // the one after it is left out, as their length depends on the language.
    let mut next_left = f32::INFINITY;
    for tick in (0..=4).rev() {
        let fraction = tick as f32 / 4.0;
        let x = plot.left() + plot.width() * fraction;
        let galley = painter.layout_no_wrap(
            axis.tick_label(start + range_secs * f64::from(fraction)),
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

    let position = |at: f64, value: f64| {
        pos2(
            plot.left() + plot.width() * ((at - start) / range_secs).clamp(0.0, 1.0) as f32,
            plot.bottom() - (plot.height() * (value / max) as f32).clamp(0.0, plot.height()),
        )
    };
    let clip = painter.with_clip_rect(plot);
    for (index, line) in series.iter().enumerate() {
        match &line.data {
            ChartData::History(points) => {
                for run in history_runs(points.as_slice(), start, now, axis.max_gap) {
                    let mapped: Vec<Pos2> = run
                        .into_iter()
                        .map(|(at, value)| position(at, value))
                        .collect();
                    if line.fill {
                        clip.add(area_under(&mapped, plot.bottom(), line.color));
                    }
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
        return;
    }

    let Some(pointer) = response.hover_pos().filter(|at| plot.contains(*at)) else {
        return;
    };
    let hovered = start + f64::from((pointer.x - plot.left()) / plot.width()) * range_secs;
    let samples: Vec<_> = series
        .iter()
        .filter_map(|line| match &line.data {
            ChartData::History(points) => nearest_sample(points, hovered, axis.max_gap)
                .filter(|(at, _)| *at >= start && *at <= now)
                .map(|sample| (line, sample)),
            ChartData::Constant(_) => None,
        })
        .collect();
    let Some((_, (at, _))) = samples.first() else {
        return;
    };
    let x = position(*at, 0.0).x;
    clip.line_segment(
        [pos2(x, plot.top()), pos2(x, plot.bottom())],
        Stroke::new(1.0, p.text_primary),
    );
    for (line, (at, value)) in &samples {
        clip.circle_filled(position(*at, *value), 3.5, line.color);
    }
    // Always open: a regular tooltip waits for the pointer to rest, so it would stay hidden
    // while following the curve.
    egui::Tooltip::always_open(
        ui.ctx().clone(),
        response.layer_id,
        response.id,
        egui::PopupAnchor::Pointer,
    )
    .gap(12.0)
    .show(|ui| {
        ui.label(RichText::new(axis.sample_label(*at)).size(text::SMALL));
        for (line, (_, value)) in &samples {
            legend_row(ui, p, line.color, &line.label, &unit.format(*value));
        }
    });
}

/// The measured sample closest to `at`, unless it is further than `max_gap`.
fn nearest_sample(points: &[(f64, Option<f64>)], at: f64, max_gap: f64) -> Option<(f64, f64)> {
    points
        .iter()
        .filter_map(|(sample_at, value)| Some((*sample_at, (*value)?)))
        .filter(|(sample_at, value)| value.is_finite() && (sample_at - at).abs() <= max_gap)
        .min_by(|a, b| (a.0 - at).abs().total_cmp(&(b.0 - at).abs()))
}

/// A translucent strip between a line and the bottom of the plot.
fn area_under(line: &[Pos2], bottom: f32, color: Color32) -> egui::Mesh {
    let color = color.gamma_multiply(0.18);
    let mut mesh = egui::Mesh::default();
    for point in line {
        let index = mesh.vertices.len() as u32;
        mesh.colored_vertex(*point, color);
        mesh.colored_vertex(pos2(point.x, bottom), color);
        if index >= 2 {
            mesh.add_triangle(index - 2, index - 1, index);
            mesh.add_triangle(index - 1, index, index + 1);
        }
    }
    mesh
}

pub fn chart_legend(
    ui: &mut egui::Ui,
    p: &Palette,
    series: &[ChartSeries],
    unit: MetricUnit,
    axis: &TimeAxis,
) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(12.0, 4.0);
        for (index, line) in series.iter().enumerate() {
            let value = line
                .current(axis)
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
        assert_eq!(MetricUnit::Bytes.format(3.0 * 1024f64.powi(4)), "3.0 TiB");
        assert_eq!(MetricUnit::ByteRate.format(512.0), "512.0 B/s");
        assert_eq!(MetricUnit::ByteRate.format(1536.0), "1.5 KiB/s");
        assert_eq!(MetricUnit::ByteRate.axis(512.0, 2048.0), "0.5 KiB");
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
        assert_eq!(history.current(&TimeAxis::live(6.0, 60.0)), Some(20.0));
        assert_eq!(history.current(&TimeAxis::live(20.0, 60.0)), None);
        let missing_tail = ChartSeries::new(
            "Usage",
            Color32::WHITE,
            ChartData::History(Arc::new(vec![(0.0, Some(10.0)), (5.0, None)])),
        );
        assert_eq!(missing_tail.current(&TimeAxis::live(6.0, 60.0)), None);
        let constant = ChartSeries::new("Capacity", Color32::WHITE, ChartData::Constant(100.0));
        assert_eq!(constant.current(&TimeAxis::live(1000.0, 60.0)), Some(100.0));
        assert_eq!(
            ChartSeries::new(
                "Usage",
                Color32::WHITE,
                ChartData::History(Arc::new(Vec::new()))
            )
            .current(&TimeAxis::live(1.0, 60.0)),
            None
        );
    }

    #[test]
    fn clock_labels_get_coarser_with_the_range() {
        let day = 24.0 * 3600.0;
        let at = 1_700_000_000.0; // 2023-11-14 22:13 UTC
        let label = |range| TimeAxis::clock(at, range, 60.0, "UTC").tick_label(at);
        assert_eq!(label(3600.0), "22:13");
        assert_eq!(label(2.0 * day), "11-14 22:13");
        assert_eq!(label(30.0 * day), "11-14");
        assert_eq!(
            TimeAxis::clock(at, day, 60.0, "UTC").sample_label(at),
            "2023-11-14 22:13"
        );
    }

    #[test]
    fn nearest_sample_ignores_gaps_and_missing_values() {
        let points = [(0.0, Some(1.0)), (10.0, None), (20.0, Some(3.0))];
        assert_eq!(nearest_sample(&points, 12.0, 15.0), Some((20.0, 3.0)));
        assert_eq!(nearest_sample(&points, 3.0, 15.0), Some((0.0, 1.0)));
        assert_eq!(nearest_sample(&points, 60.0, 15.0), None);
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
