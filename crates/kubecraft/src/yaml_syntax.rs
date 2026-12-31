//! YAML syntax colouring for the text editors.
//!
//! This is a tolerant line scanner, not a YAML parser: text is coloured while it is being
//! typed, so malformed input must never fail and should only affect nearby lines. JSON is
//! covered as YAML flow style.

use std::ops::Range;

use egui::cache::{ComputerMut, FrameCache};
use egui::text::{LayoutJob, LayoutSection, TextFormat};
use egui::{Color32, FontId};

use crate::theme::Palette;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Token {
    /// Whitespace between tokens.
    Space,
    Key,
    /// Quoted, plain and block text.
    Text,
    Number,
    /// Booleans and null.
    Keyword,
    Comment,
    /// Anchors, aliases and tags.
    Reference,
    /// Structural characters, document markers and directives.
    Punctuation,
}

impl Token {
    fn color(self, p: &Palette) -> Color32 {
        match self {
            Self::Space => p.text_primary,
            Self::Key => p.syntax_key,
            Self::Text => p.syntax_text,
            Self::Number => p.syntax_number,
            Self::Keyword => p.syntax_keyword,
            Self::Comment => p.syntax_comment,
            Self::Reference => p.syntax_reference,
            Self::Punctuation => p.text_secondary,
        }
    }
}

/// Consecutive tokens that cover the whole text.
#[derive(Default)]
struct Tokens(Vec<(Range<usize>, Token)>);

impl Tokens {
    fn push(&mut self, range: Range<usize>, token: Token) {
        if range.is_empty() {
            return;
        }
        match self.0.last_mut() {
            Some((last, kind)) if *kind == token => last.end = range.end,
            _ => self.0.push((range, token)),
        }
    }
}

/// What carries over from one line to the next. The indents are those of the node owning
/// the construct, -1 at the document root.
#[derive(Default)]
struct Scanner {
    /// Inside a `|` or `>` block.
    block: Option<isize>,
    /// Inside a quoted scalar, with its quote character.
    quote: Option<(u8, isize)>,
    /// Number of open `[` and `{`.
    flow_depth: usize,
    flow_indent: isize,
}

fn is_space(byte: Option<&u8>) -> bool {
    byte.is_none_or(u8::is_ascii_whitespace)
}

fn is_flow_punctuation(byte: u8) -> bool {
    matches!(byte, b'[' | b']' | b'{' | b'}' | b',')
}

/// Index just after the closing quote, searching from `from`.
fn quote_end(line: &[u8], from: usize, quote: u8) -> Option<usize> {
    let mut i = from;
    while i < line.len() {
        match line[i] {
            b'\\' if quote == b'"' => i += 2,
            byte if byte == quote => {
                if quote == b'\'' && line.get(i + 1) == Some(&quote) {
                    i += 2;
                } else {
                    return Some(i + 1);
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn scalar_token(value: &str) -> Token {
    match value {
        "~" | "null" | "Null" | "NULL" | "true" | "True" | "TRUE" | "false" | "False" | "FALSE" => {
            return Token::Keyword;
        }
        _ => {}
    }
    let unsigned = value.strip_prefix(['-', '+']).unwrap_or(value);
    let radix = |prefix: &str, radix: u32| {
        unsigned.strip_prefix(prefix).is_some_and(|digits| {
            !digits.is_empty() && digits.chars().all(|digit| digit.is_digit(radix))
        })
    };
    let decimal = unsigned.starts_with(|c: char| c.is_ascii_digit() || c == '.')
        && unsigned
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-'))
        && unsigned.parse::<f64>().is_ok();
    let special = matches!(
        unsigned,
        ".inf" | ".Inf" | ".INF" | ".nan" | ".NaN" | ".NAN"
    );
    if decimal || special || radix("0x", 16) || radix("0o", 8) {
        Token::Number
    } else {
        Token::Text
    }
}

impl Scanner {
    fn line(&mut self, text: &str, offset: usize, out: &mut Tokens) {
        let line = text.as_bytes();
        let blank = text.trim().is_empty();
        let indent = line.iter().take_while(|b| matches!(b, b' ')).count();
        let marker = (text.starts_with("---") || text.starts_with("...")) && is_space(line.get(3));
        let leaves = |owner: isize| marker || (!blank && indent as isize <= owner);

        if let Some(owner) = self.block {
            if !leaves(owner) {
                out.push(offset..offset + line.len(), Token::Text);
                return;
            }
            self.block = None;
        }
        // An unfinished quote or bracket ends at the next sibling, so that typing one does
        // not recolour the rest of the document.
        if self.quote.is_some_and(|(_, owner)| leaves(owner)) {
            self.quote = None;
        }
        let closes_flow = matches!(line.get(indent), Some(b']' | b'}'));
        if self.flow_depth > 0 && leaves(self.flow_indent) && !closes_flow {
            self.flow_depth = 0;
        }

        let mut i = 0;
        // Indent of the innermost node opened on this line.
        let mut owner = if marker { -1 } else { indent as isize - 1 };
        // Block indicators and block keys are only recognized before the first value.
        let mut line_start = true;
        let mut has_key = false;

        if let Some((quote, _)) = self.quote {
            let end = quote_end(line, 0, quote);
            i = end.unwrap_or(line.len());
            if end.is_some() {
                self.quote = None;
            }
            out.push(offset..offset + i, Token::Text);
            line_start = false;
        } else if marker {
            out.push(offset..offset + 3, Token::Punctuation);
            i = 3;
        } else if line.first() == Some(&b'%') && self.flow_depth == 0 {
            out.push(offset..offset + line.len(), Token::Punctuation);
            return;
        }

        while i < line.len() {
            let start = i;
            let byte = line[i];
            let in_flow = self.flow_depth > 0;
            let next_is_space = is_space(line.get(i + 1));
            let token = match byte {
                _ if byte.is_ascii_whitespace() => {
                    i += 1;
                    Token::Space
                }
                b'#' if i == 0 || line[i - 1].is_ascii_whitespace() => {
                    i = line.len();
                    Token::Comment
                }
                b'-' | b'?' if line_start && !in_flow && next_is_space => {
                    owner = i as isize;
                    i += 1;
                    Token::Punctuation
                }
                b':' if in_flow || next_is_space => {
                    i += 1;
                    Token::Punctuation
                }
                b'[' | b'{' => {
                    if !in_flow {
                        self.flow_indent = owner;
                    }
                    self.flow_depth += 1;
                    line_start = false;
                    i += 1;
                    Token::Punctuation
                }
                b']' | b'}' | b',' if in_flow => {
                    if byte != b',' {
                        self.flow_depth -= 1;
                    }
                    i += 1;
                    Token::Punctuation
                }
                b'&' | b'*' | b'!' => {
                    while !is_space(line.get(i)) && !(in_flow && is_flow_punctuation(line[i])) {
                        i += 1;
                    }
                    Token::Reference
                }
                b'|' | b'>' if !in_flow => {
                    let header = line[i + 1..]
                        .iter()
                        .take_while(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-'))
                        .count();
                    i += 1 + header;
                    if is_space(line.get(i)) {
                        self.block = Some(owner);
                        Token::Punctuation
                    } else {
                        Token::Text
                    }
                }
                b'"' | b'\'' => {
                    line_start = false;
                    if let Some(end) = quote_end(line, i + 1, byte) {
                        i = end;
                        let colon = end
                            + line[end..]
                                .iter()
                                .take_while(|b| matches!(b, b' ' | b'\t'))
                                .count();
                        let is_key = line.get(colon) == Some(&b':')
                            && (in_flow || (!has_key && is_space(line.get(colon + 1))));
                        if is_key {
                            if !in_flow {
                                owner = start as isize;
                                has_key = true;
                            }
                            Token::Key
                        } else {
                            Token::Text
                        }
                    } else {
                        self.quote = Some((byte, owner));
                        i = line.len();
                        Token::Text
                    }
                }
                _ => {
                    line_start = false;
                    let mut is_key = false;
                    while i < line.len() {
                        let next = line.get(i + 1);
                        match line[i] {
                            b':' if (in_flow || !has_key)
                                && (is_space(next)
                                    || (in_flow
                                        && next.is_some_and(|b| is_flow_punctuation(*b)))) =>
                            {
                                is_key = true;
                                break;
                            }
                            b'#' if i > start && line[i - 1].is_ascii_whitespace() => break,
                            b if in_flow && is_flow_punctuation(b) => break,
                            _ => i += 1,
                        }
                    }
                    // `i` always stops on an ASCII byte or the end, so slicing is safe.
                    // Trim only what the whitespace branch above consumes: anything else
                    // left behind would be scanned again forever.
                    let value = text[start..i].trim_end_matches(|c: char| c.is_ascii_whitespace());
                    i = start + value.len();
                    if is_key {
                        if !in_flow {
                            owner = start as isize;
                            has_key = true;
                        }
                        Token::Key
                    } else {
                        scalar_token(value)
                    }
                }
            };
            out.push(offset + start..offset + i, token);
        }
    }
}

fn tokenize(text: &str) -> Vec<(Range<usize>, Token)> {
    let mut tokens = Tokens::default();
    let mut scanner = Scanner::default();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        scanner.line(line, offset, &mut tokens);
        offset += line.len();
    }
    tokens.0
}

fn highlight(text: &str, font: &FontId, p: &Palette) -> LayoutJob {
    let mut tokens = tokenize(text);
    if tokens.is_empty() {
        // egui needs a section to size the row and the cursor of an empty editor.
        tokens.push((0..0, Token::Space));
    }
    let mut job = LayoutJob {
        text: text.to_owned(),
        ..LayoutJob::default()
    };
    job.sections = tokens
        .into_iter()
        .map(|(range, token)| LayoutSection {
            leading_space: 0.0,
            byte_range: range.start.into()..range.end.into(),
            format: TextFormat::simple(font.clone(), token.color(p)),
        })
        .collect();
    job
}

#[derive(Default)]
struct Highlighter;

impl ComputerMut<(&str, &FontId, bool), LayoutJob> for Highlighter {
    fn compute(&mut self, (text, font, dark): (&str, &FontId, bool)) -> LayoutJob {
        highlight(text, font, &Palette::of(dark))
    }
}

/// Coloured layout of `text`, recomputed only when an input changes. Entries are dropped as
/// soon as the editor is no longer shown.
pub fn layout_job(ctx: &egui::Context, text: &str, font: &FontId, p: &Palette) -> LayoutJob {
    ctx.memory_mut(|memory| {
        memory
            .caches
            .cache::<FrameCache<LayoutJob, Highlighter>>()
            .get((text, font, p.is_dark()))
            .clone()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tokens with their text, without whitespace. Also checks that they cover everything.
    fn scan(text: &str) -> Vec<(&str, Token)> {
        let tokens = tokenize(text);
        let mut end = 0;
        for (range, _) in &tokens {
            assert_eq!(range.start, end, "gap or overlap in {text:?}");
            end = range.end;
        }
        assert_eq!(end, text.len());
        tokens
            .into_iter()
            .filter(|(_, token)| *token != Token::Space)
            .map(|(range, token)| (text[range].trim(), token))
            .collect()
    }

    fn token_of(text: &str, needle: &str) -> Token {
        scan(text)
            .into_iter()
            .find(|(value, _)| *value == needle)
            .unwrap_or_else(|| panic!("no token {needle:?} in {text:?}: {:?}", scan(text)))
            .1
    }

    #[test]
    fn classifies_mapping_values() {
        for (value, token) in [
            ("nginx", Token::Text),
            ("\"8080\"", Token::Text),
            ("8080", Token::Number),
            ("-1.5e3", Token::Number),
            ("0x1F", Token::Number),
            (".inf", Token::Number),
            ("500m", Token::Text),
            ("1.2.3", Token::Text),
            ("2026-01-01", Token::Text),
            ("true", Token::Keyword),
            ("null", Token::Keyword),
            ("~", Token::Keyword),
            ("*base", Token::Reference),
            ("https://example.com:443/a#b", Token::Text),
            ("a: b", Token::Text),
            ("été", Token::Text),
        ] {
            assert_eq!(
                scan(&format!("  key: {value}\r\n")),
                [
                    ("key", Token::Key),
                    (":", Token::Punctuation),
                    (value, token)
                ],
            );
        }
    }

    #[test]
    fn separates_comments_from_hashes_in_values() {
        assert_eq!(
            scan("a: b#c # note"),
            [
                ("a", Token::Key),
                (":", Token::Punctuation),
                ("b#c", Token::Text),
                ("# note", Token::Comment),
            ]
        );
        assert_eq!(token_of("a: 'x # y' # z", "'x # y'"), Token::Text);
        assert_eq!(token_of(r#"a: "x \" # y""#, r#""x \" # y""#), Token::Text);
        assert_eq!(token_of("a: 'it''s # y'", "'it''s # y'"), Token::Text);
    }

    #[test]
    fn colours_sequences_markers_and_quoted_keys() {
        assert_eq!(
            scan("---\n  - \"name\": web\n  - 80"),
            [
                ("---", Token::Punctuation),
                ("-", Token::Punctuation),
                ("\"name\"", Token::Key),
                (":", Token::Punctuation),
                ("web", Token::Text),
                ("-", Token::Punctuation),
                ("80", Token::Number),
            ]
        );
    }

    #[test]
    fn block_text_ends_at_the_next_sibling() {
        let text = "data:\n  run.sh: |-\n    # not a comment\n\n    a: 1\n  next: 2\n";
        assert_eq!(token_of(text, "# not a comment\n\n    a: 1"), Token::Text);
        assert_eq!(token_of(text, "next"), Token::Key);

        // The key after a dash owns the block, not the dash.
        let item = "- cmd: >\n    text\n  name: x\n";
        assert_eq!(token_of(item, "name"), Token::Key);
        assert_eq!(token_of("- |\n  a: b\n- c", "c"), Token::Text);
        assert_eq!(token_of("--- |\na: b\n---\nc: d", "c"), Token::Key);
    }

    #[test]
    fn json_and_flow_collections_have_keys() {
        let text = "{\n\"a\": [1, true, \"x\"],\n\"b\":{\"c\":null}\n}";
        for (needle, token) in [
            ("\"a\"", Token::Key),
            ("1", Token::Number),
            ("true", Token::Keyword),
            ("\"x\"", Token::Text),
            ("\"b\"", Token::Key),
            ("\"c\"", Token::Key),
            ("null", Token::Keyword),
        ] {
            assert_eq!(token_of(text, needle), token, "{needle}");
        }
        assert_eq!(token_of("a: [\n  x,\n]\nb: 1", "b"), Token::Key);
    }

    #[test]
    fn unfinished_input_only_affects_its_own_node() {
        for start in ["a: \"open", "a: 'open", "a: [open", "a: {b: ", "a: |"] {
            let text = format!("{start}\nnext: 1\n");
            assert_eq!(token_of(&text, "next"), Token::Key, "{start}");
        }
        assert_eq!(
            token_of("a: \"one\n  two\"\nb: 1", "\"one\n  two\""),
            Token::Text
        );
    }

    #[test]
    fn any_prefix_of_a_document_is_covered() {
        let text = "%YAML 1.2\n---\n# é\na: &x !!str 'é''\n  b' # c\nl:\n- ? k\n  : \"\\é\"\n\
                    - {a: [1, é], \"b\":2}\nt: |2+ # c\n\n    é\n]}: ,\n...\n";
        for (end, _) in text.char_indices() {
            scan(&text[..end]);
            scan(&text[end..]);
        }
        scan(text);
    }

    #[test]
    fn other_unicode_whitespace_does_not_stall_the_scanner() {
        for space in ["\u{a0}", "\u{3000}", "\u{2028}", "\u{b}"] {
            for text in [
                space.to_owned(),
                format!("key: web{space}"),
                format!("key: web{space} \nnext: 1"),
                format!("key{space}: 1"),
                format!("[a{space}, {space}]"),
                format!("- {space}\n{space}# x"),
            ] {
                scan(&text);
            }
        }
    }

    #[test]
    fn layout_keeps_text_and_always_has_a_section() {
        let font = FontId::monospace(13.0);
        for dark in [false, true] {
            let p = Palette::of(dark);
            assert_eq!(highlight("", &font, &p).sections.len(), 1);
            let job = highlight("a: 1\n", &font, &p);
            assert_eq!(job.text, "a: 1\n");
            assert_eq!(job.sections[0].format.color, p.syntax_key);
        }
    }
}
