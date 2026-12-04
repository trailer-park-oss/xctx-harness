//! Fenced `svg` and `mermaid` blocks as inline images.
//!
//! xctx draws them: when `XCTX_GRAPHICS` lists a kind, the block's source is sent as a private
//! OSC 7771 sequence and the rows the image covers are reserved with newlines. Any other
//! terminal never sees the sequence; the block prints as an ordinary code block.
//!
//! ```text
//! ESC ] 7771 ; kind=svg,cols=C,rows=R,more=M ; <base64 of the source> ESC \
//! ```
//!
//! `cols` and `rows` are the box, in cells, the image fits into (top-left aligned). A long
//! source is split into chunks of `CHUNK` base64 characters, `more=1` on all but the last; only
//! the first chunk carries `kind`, `cols` and `rows`.

use base64::{Engine, engine::general_purpose::STANDARD};
use hypo_core::ui;

/// Sources above this size are not sent; the terminal would refuse them too.
const MAX_SOURCE: usize = 1_000_000;
/// Base64 characters per OSC chunk.
const CHUNK: usize = 3000;
/// Widest image box, in cells.
const MAX_COLS: usize = 100;
/// A terminal cell is about twice as tall as it is wide.
const CELL_ASPECT: f64 = 2.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Svg,
    Mermaid,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Svg => "svg",
            Kind::Mermaid => "mermaid",
        }
    }
}

/// The image kinds the terminal says it can draw.
#[derive(Clone, Copy, Debug, Default)]
pub struct Graphics {
    svg: bool,
    mermaid: bool,
}

impl Graphics {
    /// From `XCTX_GRAPHICS`, a comma-separated list such as `svg,mermaid`.
    pub fn from_env() -> Self {
        Self::parse(&std::env::var("XCTX_GRAPHICS").unwrap_or_default())
    }

    pub fn parse(list: &str) -> Self {
        let has = |kind: &str| list.split(',').any(|k| k.trim() == kind);
        Self {
            svg: has("svg"),
            mermaid: has("mermaid"),
        }
    }

    /// The kind a fence's info string (`svg`, `mermaid`) names, if this terminal can draw it.
    pub fn kind(&self, info: &str) -> Option<Kind> {
        match info.trim() {
            "svg" if self.svg => Some(Kind::Svg),
            "mermaid" if self.mermaid => Some(Kind::Mermaid),
            _ => None,
        }
    }

    /// What to tell the model, empty when no image kind is available.
    pub fn hint(&self) -> String {
        let kinds: Vec<&str> = [(self.svg, "svg"), (self.mermaid, "mermaid")]
            .into_iter()
            .filter_map(|(on, name)| on.then_some(name))
            .collect();
        if kinds.is_empty() {
            return String::new();
        }
        let mut hint = format!(
            "\n\nThe terminal draws fenced code blocks tagged {} as inline images. Use one when a \
             picture explains more than text (a flow, an architecture, a chart); do not repeat it in \
             prose.",
            kinds
                .iter()
                .map(|k| format!("```{k}"))
                .collect::<Vec<_>>()
                .join(" and ")
        );
        if self.svg {
            hint.push_str(
                " An svg block is one self-contained <svg> with a viewBox, no scripts and no \
                 external references.",
            );
        }
        if self.mermaid {
            hint.push_str(" A mermaid block is plain Mermaid source, for example `flowchart LR`.");
        }
        hint
    }
}

/// A diagram block whose source is still arriving.
pub struct Block {
    kind: Kind,
    pub source: String,
}

impl Block {
    pub fn new(kind: Kind) -> Self {
        Self {
            kind,
            source: String::new(),
        }
    }

    /// The escape sequence for the image plus one newline per reserved row, to write where the
    /// cursor is at the start of the image. `width` is the columns left on the line.
    pub fn show(&self, width: usize) -> String {
        let source = self.source.trim();
        if source.is_empty() {
            return String::new();
        }
        if source.len() > MAX_SOURCE {
            return format!(
                "{}\n",
                ui::dim(&format!("({} too large to draw)", self.kind.name()))
            );
        }
        let svg = match self.kind {
            Kind::Svg => source.to_owned(),
            Kind::Mermaid => match mermaid_rs_renderer::render(source) {
                Ok(svg) => svg,
                Err(error) => {
                    return format!("{}\n", ui::yellow(&format!("(invalid mermaid: {error})")));
                }
            },
        };
        let (cols, rows) = box_for_svg(&svg, width.clamp(10, MAX_COLS), terminal_rows());
        let mut out = sequence(Kind::Svg, &svg, cols, rows);
        out.push_str(&"\n".repeat(rows));
        out
    }
}

/// The box, in cells, the SVG fits into without distortion. xctx stretches an image to its box, so
/// the box keeps the SVG's aspect: it is `max_cols` wide when that fits within the terminal's
/// height, and otherwise shorter than it is wide.
fn box_for_svg(svg: &str, max_cols: usize, terminal_rows: usize) -> (usize, usize) {
    let most_rows = terminal_rows.saturating_sub(8).max(6);
    let Some(aspect) = svg_aspect(svg) else {
        return (max_cols, 12.min(most_rows));
    };
    // A cell is CELL_ASPECT times as tall as wide, so `c` by `r` cells has aspect `c / (r * CELL_ASPECT)`.
    let rows = most_rows
        .min((max_cols as f64 / (aspect * CELL_ASPECT)).floor() as usize)
        .max(1);
    let cols = ((rows as f64 * CELL_ASPECT * aspect).round() as usize).clamp(1, max_cols);
    (cols, rows)
}

fn terminal_rows() -> usize {
    crossterm::terminal::size().map_or(40, |(_, rows)| rows as usize)
}

/// The OSC 7771 chunks for one image.
fn sequence(kind: Kind, source: &str, cols: usize, rows: usize) -> String {
    let encoded = STANDARD.encode(source);
    let chunks: Vec<&str> = encoded
        .as_bytes()
        .chunks(CHUNK)
        // Base64 is ASCII, so any byte boundary is a char boundary.
        .map(|c| std::str::from_utf8(c).unwrap_or(""))
        .collect();
    let mut out = String::new();
    for (i, chunk) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        let params = if i == 0 {
            format!("kind={},cols={cols},rows={rows},more={more}", kind.name())
        } else {
            format!("more={more}")
        };
        out.push_str(&format!("\x1b]7771;{params};{chunk}\x1b\\"));
    }
    out
}

/// Width over height of an SVG, from its `viewBox` or its `width` and `height`.
fn svg_aspect(source: &str) -> Option<f64> {
    let start = source.find("<svg")?;
    let tag = &source[start
        ..source[start..]
            .find('>')
            .map_or(source.len(), |i| start + i)];
    let (w, h) = match attribute(tag, "viewBox") {
        Some(view) => {
            let n: Vec<f64> = view
                .split(|c: char| c.is_whitespace() || c == ',')
                .filter_map(|n| n.parse().ok())
                .collect();
            (*n.get(2)?, *n.get(3)?)
        }
        None => (
            number(attribute(tag, "width")?)?,
            number(attribute(tag, "height")?)?,
        ),
    };
    (w > 0.0 && h > 0.0).then_some(w / h)
}

fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let mut from = 0;
    while let Some(i) = tag[from..].find(name) {
        let at = from + i;
        from = at + name.len();
        if !tag[..at].ends_with(char::is_whitespace) {
            continue;
        }
        let Some(rest) = tag[from..].trim_start().strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(quote) = rest.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
            continue;
        };
        let body = &rest[1..];
        return body.find(quote).map(|end| &body[..end]);
    }
    None
}

/// The leading number of `12`, `12.5px`.
fn number(text: &str) -> Option<f64> {
    let end = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    text[..end].parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_listed_kinds_are_drawn() {
        let graphics = Graphics::parse("svg");
        assert_eq!(graphics.kind("svg"), Some(Kind::Svg));
        assert_eq!(graphics.kind("mermaid"), None);
        assert_eq!(graphics.kind("rust"), None);
        assert!(Graphics::parse("").hint().is_empty());
        assert_eq!(
            Graphics::parse("svg , mermaid").kind("mermaid"),
            Some(Kind::Mermaid)
        );
    }

    #[test]
    fn the_box_keeps_the_svg_aspect_ratio() {
        let wide = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 400 200"></svg>"#;
        // Twice as wide as tall, cells twice as tall as wide: 80 columns is 20 rows.
        assert_eq!(box_for_svg(wide, 80, 60), (80, 20));
        // The terminal's height caps the rows; the columns shrink with them.
        assert_eq!(box_for_svg(wide, 80, 20), (48, 12));
        // Half as wide as tall: the 52-row cap sets the height, so the box is 52 columns, not 100.
        let tall = r#"<svg width="300px" height="600"></svg>"#;
        assert_eq!(box_for_svg(tall, 100, 60), (52, 52));
        // With 30 columns available, the width sets the height instead.
        assert_eq!(box_for_svg(tall, 30, 60), (30, 30));
    }

    #[test]
    fn a_long_source_is_split_into_chunks_that_decode_back() {
        let source = "x".repeat(10_000);
        let out = sequence(Kind::Svg, &source, 80, 12);
        let parts: Vec<&str> = out.split("\x1b\\").filter(|p| !p.is_empty()).collect();
        assert!(parts.len() > 1);
        assert!(parts[0].starts_with("\x1b]7771;kind=svg,cols=80,rows=12,more=1;"));
        assert!(parts[1].starts_with("\x1b]7771;more=1;"));
        assert!(parts.last().unwrap().starts_with("\x1b]7771;more=0;"));
        let joined: String = parts
            .iter()
            .map(|p| p.rsplit(';').next().unwrap())
            .collect();
        assert_eq!(STANDARD.decode(joined).unwrap(), source.as_bytes());
    }

    #[test]
    fn showing_reserves_the_rows_after_the_sequence() {
        let mut block = Block::new(Kind::Mermaid);
        block.source = "flowchart LR\n  a --> b\n".into();
        let out = block.show(60);
        assert!(out.starts_with("\x1b]7771;kind=svg,cols="));
        let rows = out.rsplit("\x1b\\").next().unwrap();
        assert!(rows.chars().all(|c| c == '\n') && !rows.is_empty());
    }
}
