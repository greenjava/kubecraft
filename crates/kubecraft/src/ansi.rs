//! ANSI SGR parsing for colored log output in the dock.

use egui::text::{LayoutJob, TextFormat, TextWrapping};
use egui::{Color32, FontFamily, FontId, Stroke};

const TERMINAL_PALETTE: [u32; 16] = [
    0x000000, 0xf24a4a, 0x0dbc79, 0xe5e510, 0x4a98ee, 0xe063e0, 0x11a8cd, 0xe5e5e5, 0x686868,
    0xff5656, 0x23d18b, 0xf5f543, 0x51a4ff, 0xd670d6, 0x29b8db, 0xe5e5e5,
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AnsiStyle {
    fg: Option<Color32>,
    bg: Option<Color32>,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
    inverse: bool,
}

fn indexed_color(index: u8) -> Color32 {
    match index {
        0..=15 => {
            let value = TERMINAL_PALETTE[index as usize];
            Color32::from_rgb((value >> 16) as u8, (value >> 8) as u8, value as u8)
        }
        16..=231 => {
            let index = index - 16;
            let step = |value: u8| if value == 0 { 0 } else { 55 + value * 40 };
            Color32::from_rgb(step(index / 36), step((index / 6) % 6), step(index % 6))
        }
        _ => {
            let grey = 8 + (index - 232) * 10;
            Color32::from_gray(grey)
        }
    }
}

fn extended_color(values: &[u16]) -> (Option<Color32>, usize) {
    match values.first().copied() {
        Some(5) => {
            let color = values
                .get(1)
                .map(|value| indexed_color((*value).min(255) as u8));
            (color, 2)
        }
        Some(2) => {
            let color = match (values.get(1), values.get(2), values.get(3)) {
                (Some(r), Some(g), Some(b)) => Some(Color32::from_rgb(
                    (*r).min(255) as u8,
                    (*g).min(255) as u8,
                    (*b).min(255) as u8,
                )),
                _ => None,
            };
            (color, 4)
        }
        _ => (None, 1),
    }
}

fn apply_sgr(parameters: &str, style: &mut AnsiStyle) {
    if parameters.is_empty() {
        *style = AnsiStyle::default();
        return;
    }
    let normalized = parameters.replace(':', ";");
    let values: Vec<u16> = normalized
        .split(';')
        .filter_map(|part| {
            if part.is_empty() {
                Some(0)
            } else {
                part.parse().ok()
            }
        })
        .collect();
    let mut index = 0;
    while index < values.len() {
        let code = values[index];
        index += 1;
        match code {
            0 => *style = AnsiStyle::default(),
            1 => style.bold = true,
            2 => style.dim = true,
            3 => style.italic = true,
            4 => style.underline = true,
            7 => style.inverse = true,
            9 => style.strikethrough = true,
            21 | 22 => {
                style.bold = false;
                style.dim = false;
            }
            23 => style.italic = false,
            24 => style.underline = false,
            27 => style.inverse = false,
            29 => style.strikethrough = false,
            30..=37 => style.fg = Some(indexed_color((code - 30) as u8)),
            38 => {
                let (color, consumed) = extended_color(&values[index..]);
                if color.is_some() {
                    style.fg = color;
                }
                index += consumed.min(values.len() - index);
            }
            39 => style.fg = None,
            40..=47 => style.bg = Some(indexed_color((code - 40) as u8)),
            48 => {
                let (color, consumed) = extended_color(&values[index..]);
                if color.is_some() {
                    style.bg = color;
                }
                index += consumed.min(values.len() - index);
            }
            49 => style.bg = None,
            90..=97 => style.fg = Some(indexed_color((code - 90 + 8) as u8)),
            100..=107 => style.bg = Some(indexed_color((code - 100 + 8) as u8)),
            _ => {}
        }
    }
}

fn text_format(style: AnsiStyle, default_fg: Color32, default_bg: Color32) -> TextFormat {
    let mut fg = style.fg.unwrap_or(default_fg);
    if style.bold
        && let Some(index) = (0..8).find(|&index| indexed_color(index as u8) == fg)
    {
        fg = indexed_color((index + 8) as u8);
    }
    let on_dock = style.bg.is_none() && !style.inverse && default_bg.is_opaque();
    if style.dim {
        fg = if on_dock {
            fg.lerp_to_gamma(default_bg, 0.3)
        } else {
            fg.gamma_multiply(0.7)
        };
    }
    // Programs pick these colours for a dark terminal; keep them readable on a light dock too.
    if on_dock && (style.fg.is_some() || style.dim) {
        fg = crate::theme::readable_on(default_bg, fg, default_fg);
    }
    let mut bg = style.bg.unwrap_or(default_bg);
    if style.inverse {
        std::mem::swap(&mut fg, &mut bg);
    }
    TextFormat {
        font_id: FontId::new(12.0, FontFamily::Monospace),
        color: fg,
        background: bg,
        italics: style.italic,
        underline: if style.underline {
            Stroke::new(1.0, fg)
        } else {
            Stroke::NONE
        },
        strikethrough: if style.strikethrough {
            Stroke::new(1.0, fg)
        } else {
            Stroke::NONE
        },
        ..Default::default()
    }
}

fn push_text(
    job: &mut LayoutJob,
    text: &str,
    style: AnsiStyle,
    default_fg: Color32,
    default_bg: Color32,
) {
    if text.is_empty() {
        return;
    }
    job.append(text, 0.0, text_format(style, default_fg, default_bg));
}

/// Parses ANSI SGR sequences in log text and builds a colored [`LayoutJob`].
///
/// Non-SGR CSI and OSC control sequences are stripped; printable text is kept verbatim
/// with its active foreground/background colors and attributes.
pub fn ansi_log_job(text: &str, default_fg: Color32, default_bg: Color32) -> LayoutJob {
    let mut job = LayoutJob {
        wrap: TextWrapping {
            max_width: f32::INFINITY,
            ..Default::default()
        },
        ..Default::default()
    };
    let bytes = text.as_bytes();
    let mut style = AnsiStyle::default();
    let mut plain_start = 0;
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != 0x1b {
            index += 1;
            continue;
        }
        push_text(
            &mut job,
            &text[plain_start..index],
            style,
            default_fg,
            default_bg,
        );
        if index + 1 >= bytes.len() {
            index = bytes.len();
            plain_start = index;
            break;
        }
        match bytes[index + 1] {
            b'[' => {
                let mut end = index + 2;
                while end < bytes.len() && !(0x40..=0x7e).contains(&bytes[end]) {
                    end += 1;
                }
                if end < bytes.len() {
                    let parameters = String::from_utf8_lossy(&bytes[index + 2..end]);
                    if bytes[end] == b'm' {
                        apply_sgr(&parameters, &mut style);
                    }
                    index = end + 1;
                } else {
                    index = bytes.len();
                }
            }
            b']' => {
                let mut end = index + 2;
                while end < bytes.len() {
                    if bytes[end] == 0x07 {
                        end += 1;
                        break;
                    }
                    if bytes[end] == 0x1b && bytes.get(end + 1) == Some(&b'\\') {
                        end += 2;
                        break;
                    }
                    end += 1;
                }
                index = end;
            }
            _ => {
                let next_len = text[index + 1..]
                    .chars()
                    .next()
                    .map(char::len_utf8)
                    .unwrap_or(0);
                index += 1 + next_len;
            }
        }
        plain_start = index;
    }
    push_text(
        &mut job,
        &text[plain_start..],
        style,
        default_fg,
        default_bg,
    );
    job
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section_colors(job: &LayoutJob) -> Vec<Color32> {
        job.sections
            .iter()
            .map(|section| section.format.color)
            .collect()
    }

    #[test]
    fn renders_xterm_foreground_colors_and_strips_sequences() {
        let job = ansi_log_job(
            "\x1b[32mLOG\x1b[39m \x1b[38;5;3m[NestFactory]\x1b[39m: starting",
            Color32::WHITE,
            Color32::BLACK,
        );
        assert_eq!(job.text, "LOG [NestFactory]: starting");
        assert_eq!(
            section_colors(&job),
            vec![
                indexed_color(2),
                Color32::WHITE,
                indexed_color(3),
                Color32::WHITE,
            ]
        );
        assert!(
            job.sections.iter().all(|section| {
                section.format.font_id == FontId::new(12.0, FontFamily::Monospace)
            })
        );
    }

    #[test]
    fn handles_reset_truecolor_background_and_attributes() {
        let job = ansi_log_job(
            "\x1b[1;31mERR\x1b[0m \x1b[38;2;12;34;56;4mraw\x1b[22;24;39;44m bg",
            Color32::WHITE,
            Color32::TRANSPARENT,
        );
        assert_eq!(job.text, "ERR raw bg");
        assert_eq!(job.sections[0].format.color, indexed_color(9));
        assert_eq!(job.sections[2].format.color, Color32::from_rgb(12, 34, 56));
        assert_ne!(job.sections[2].format.underline, Stroke::NONE);
        assert_eq!(job.sections[3].format.background, indexed_color(4));
        assert_eq!(job.sections[3].format.color, Color32::WHITE);
    }

    #[test]
    fn handles_escapes_before_multibyte_chars_and_invalid_sgr_values() {
        let job = ansi_log_job(
            "\x1bé\x1b中visible\x1b[1;99999;31mERR",
            Color32::WHITE,
            Color32::TRANSPARENT,
        );
        assert_eq!(job.text, "visibleERR");
        assert_eq!(job.sections[0].format.color, Color32::WHITE);
        assert_eq!(job.sections[1].format.color, indexed_color(9));
    }

    #[test]
    fn strips_osc_titles_and_ignores_malformed_escapes() {
        let job = ansi_log_job(
            "\x1b]0;title\x07visible\x1b[2K text\x1b",
            Color32::WHITE,
            Color32::TRANSPARENT,
        );
        assert_eq!(job.text, "visible text");
        assert_eq!(job.sections.len(), 1);
        assert_eq!(job.sections[0].format.color, Color32::WHITE);
    }

    #[test]
    fn log_colors_stay_readable_in_both_themes() {
        for dark in [false, true] {
            let p = crate::theme::Palette::of(dark);
            for code in (30..=37).chain(90..=97).chain([39]) {
                for weight in ["", "1;", "2;", "1;2;"] {
                    let job = ansi_log_job(
                        &format!("\u{1b}[{weight}{code}mtext"),
                        p.text_accent,
                        p.dock_info_bg,
                    );
                    let color = job.sections[0].format.color;
                    assert!(color.is_opaque(), "SGR {weight}{code} is translucent");
                    let ratio = crate::theme::contrast_ratio(color, p.dock_info_bg);
                    assert!(
                        ratio >= 4.5,
                        "SGR {weight}{code} contrast {ratio:.2} (dark={dark})"
                    );
                }
            }
        }
    }
}
