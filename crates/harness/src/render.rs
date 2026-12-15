//! Light markdown styling for streamed model text: headings, `**bold**`, `inline code`,
//! fenced code blocks, `-` bullets and `|` tables (drawn as boxes), word-wrapped to the
//! terminal with the indent kept. In a terminal that advertises it (`XCTX_GRAPHICS`), fenced
//! `svg` and `mermaid` blocks become inline images (see `diagram`). Works on arbitrary chunk
//! boundaries by holding back the few characters that could still start a marker, and a
//! trailing partial word. Styling is omitted without color, but structural rendering still works.

use crate::{diagram, table};
use hypo_core::ui;

const INDENT: &str = "  ";
pub const CODE: &str = "\x1b[38;5;180m";
pub const HEADING: &str = "\x1b[1;38;5;141m";
pub const RESET: &str = "\x1b[0m";

pub struct Markdown {
    buf: String,
    color: bool,
    /// Wrap before this column.
    width: usize,
    /// Visible columns used on the current line.
    col: usize,
    line_start: bool,
    started: bool,
    bold: bool,
    code: bool,
    fence: bool,
    /// Image kinds the terminal can show.
    graphics: diagram::Graphics,
    /// Raw lines of the table being collected; drawn when the table ends.
    table: Vec<String>,
    /// The `svg` or `mermaid` block being collected; shown when its fence closes.
    diagram: Option<diagram::Block>,
    capture: CodeCapture,
}

/// Code blocks shown this session, raw, so their "Copy" link can put one on the clipboard.
static CODE_BLOCKS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub fn code_block(n: usize) -> Option<String> {
    CODE_BLOCKS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(n)
        .cloned()
}

/// Follows the raw stream line by line and keeps the text of each fenced block.
#[derive(Default)]
struct CodeCapture {
    line: String,
    open: Option<String>,
}

impl CodeCapture {
    fn feed(&mut self, delta: &str, flush: bool) {
        self.line.push_str(delta);
        while let Some(end) = self
            .line
            .find('\n')
            .map(|i| i + 1)
            .or((flush && !self.line.is_empty()).then_some(self.line.len()))
        {
            let line: String = self.line.drain(..end).collect();
            let fence = line.trim_start().starts_with("```");
            match (&mut self.open, fence) {
                (None, true) => self.open = Some(String::new()),
                (Some(code), true) => {
                    let code = std::mem::take(code);
                    self.open = None;
                    CODE_BLOCKS
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(code.trim_end_matches('\n').to_owned());
                }
                (Some(code), false) => code.push_str(&line),
                (None, false) => {}
            }
        }
    }
}

impl Markdown {
    pub fn new() -> Self {
        Self {
            buf: String::new(),
            color: ui::color(),
            width: ui::width() - 1,
            col: 0,
            line_start: true,
            started: false,
            bold: false,
            code: false,
            fence: false,
            graphics: diagram::Graphics::from_env(),
            table: Vec::new(),
            diagram: None,
            capture: CodeCapture::default(),
        }
    }

    pub fn feed(&mut self, delta: &str) -> String {
        self.buf.push_str(delta);
        self.capture.feed(delta, false);
        self.render(false)
    }

    /// Flushes held-back text and resets styles.
    pub fn finish(&mut self) -> String {
        self.capture.feed("", true);
        let mut out = self.render(true);
        if self.color && (self.bold || self.code || self.fence) {
            out.push_str(RESET);
        }
        out
    }

    fn render(&mut self, flush: bool) -> String {
        let mut out = String::new();
        while !self.buf.is_empty() {
            if self.line_start {
                // Undecided: a short prefix that could still become a fence, heading or bullet.
                let undecided = !flush
                    && self.buf.len() < 4
                    && !self.buf.contains('\n')
                    && self
                        .buf
                        .chars()
                        .all(|c| matches!(c, '`' | '#' | '-' | '*' | ' '));
                if undecided {
                    break;
                }
                if !self.started {
                    out.push_str(INDENT);
                    self.col = INDENT.len();
                    self.started = true;
                }
                if self.diagram.is_some() {
                    // Whole lines only: the block is shown once its closing fence arrives.
                    let Some(end) = self
                        .buf
                        .find('\n')
                        .map(|i| i + 1)
                        .or(flush.then_some(self.buf.len()))
                    else {
                        break;
                    };
                    let line: String = self.buf.drain(..end).collect();
                    if line.trim() == "```" {
                        self.show_diagram(&mut out);
                    } else if let Some(block) = &mut self.diagram {
                        block.source.push_str(&line);
                    }
                    continue;
                }
                if !self.fence && (!self.table.is_empty() || self.buf.starts_with('|')) {
                    match self.table_step(flush, &mut out) {
                        Step::Wait => break,
                        Step::Again => continue,
                        Step::Text => {}
                    }
                }
                if self.buf.starts_with("```") {
                    let Some(end) = self
                        .buf
                        .find('\n')
                        .map(|i| i + 1)
                        .or(flush.then_some(self.buf.len()))
                    else {
                        break;
                    };
                    let line: String = self.buf.drain(..end).collect();
                    if !self.fence
                        && let Some(kind) = self.graphics.kind(line.trim().trim_start_matches('`'))
                    {
                        self.diagram = Some(diagram::Block::new(kind));
                        continue;
                    }
                    self.fence = !self.fence;
                    out.push_str(&ui::dim(line.trim_end()));
                    if !self.fence {
                        // The block just closed (the capture saw this line first): offer to copy it.
                        let n = CODE_BLOCKS
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .len()
                            .saturating_sub(1);
                        let link =
                            crate::term::harness_link(&format!("copy\x1f{n}"), &ui::dim("⧉ Copy"));
                        if !link.is_empty() {
                            out.push_str("  ");
                            out.push_str(&link);
                        }
                    }
                    if line.ends_with('\n') {
                        out.push('\n');
                        out.push_str(INDENT);
                        self.col = INDENT.len();
                    }
                    continue;
                }
                self.line_start = false;
                if self.fence {
                    if self.color {
                        out.push_str(CODE);
                    }
                    continue;
                }
                let hashes = self.buf.chars().take_while(|&c| c == '#').count();
                if (1..=6).contains(&hashes) && self.buf[hashes..].starts_with(' ') {
                    self.buf.drain(..=hashes);
                    if self.color {
                        out.push_str(HEADING);
                    }
                    self.bold = true;
                } else if self.buf.starts_with("- ")
                    || (self.buf.starts_with("* ") && !self.buf.starts_with("**"))
                {
                    self.buf.drain(..2);
                    out.push_str(&ui::accent("•"));
                    out.push(' ');
                    self.col += 2;
                }
                continue;
            }

            let c = self.buf.chars().next().expect("buf is not empty");
            match c {
                '\n' => {
                    self.buf.drain(..1);
                    if self.color && (self.bold || self.code || self.fence) {
                        out.push_str(RESET);
                    }
                    self.bold = false;
                    self.code = false;
                    out.push('\n');
                    out.push_str(INDENT);
                    self.col = INDENT.len();
                    self.line_start = true;
                }
                '*' if !self.fence && !self.code => {
                    if self.buf.starts_with("**") {
                        self.buf.drain(..2);
                        self.bold = !self.bold;
                        if self.color {
                            out.push_str(if self.bold { "\x1b[1m" } else { "\x1b[22m" });
                        }
                    } else if self.buf.len() == 1 && !flush {
                        break; // maybe the first half of `**`
                    } else {
                        self.buf.drain(..1);
                        self.push_text(&mut out, "*");
                    }
                }
                '`' if !self.fence => {
                    self.buf.drain(..1);
                    self.code = !self.code;
                    if self.color {
                        out.push_str(if self.code { CODE } else { "\x1b[39m" });
                    }
                    if self.color && !self.code && self.bold {
                        out.push_str("\x1b[1m");
                    }
                }
                _ => {
                    let end = self
                        .buf
                        .find(|c: char| c == '\n' || (!self.fence && (c == '*' || c == '`')))
                        .unwrap_or(self.buf.len());
                    let end = if end == 0 {
                        c.len_utf8()
                    } else if end == self.buf.len() && !flush && !self.fence {
                        // The last word may continue in the next chunk; wait for its end.
                        match self.buf.rfind(' ') {
                            Some(space) => space + 1,
                            None => break,
                        }
                    } else {
                        end
                    };
                    let text: String = self.buf.drain(..end).collect();
                    self.push_text(&mut out, &text);
                }
            }
        }
        if flush {
            if !self.table.is_empty() {
                self.show_table(&mut out);
            }
            if self.diagram.is_some() {
                self.show_diagram(&mut out);
            }
        }
        out
    }

    /// Collects table lines. A table needs its header and delimiter rows before it is
    /// recognized; anything else starting with `|` is plain text.
    fn table_step(&mut self, flush: bool, out: &mut String) -> Step {
        let complete = |buf: &str| buf.find('\n').map(|i| i + 1).or(flush.then_some(buf.len()));
        if self.table.is_empty() {
            let mut lines = self.buf.split_inclusive('\n');
            let (first, second) = (lines.next(), lines.next());
            let second_ready = second.is_some_and(|l| l.ends_with('\n') || flush);
            if !second_ready && !flush {
                return Step::Wait;
            }
            let (Some(first), Some(second)) = (first, second) else {
                return Step::Text;
            };
            if !table::is_header(first, second) {
                return Step::Text;
            }
            let both = first.len() + second.len();
            self.table
                .extend(self.buf[..both].lines().map(str::to_owned));
            self.buf.drain(..both);
            return Step::Again;
        }
        if !self.buf.starts_with('|') {
            self.show_table(out);
            return Step::Again;
        }
        let Some(end) = complete(&self.buf) else {
            return Step::Wait;
        };
        let line: String = self.buf.drain(..end).collect();
        self.table.push(line.trim_end().to_owned());
        Step::Again
    }

    /// Draw the collected table and return to the start of an indented line.
    fn show_table(&mut self, out: &mut String) {
        let lines = table::render(
            &std::mem::take(&mut self.table),
            self.width - INDENT.len(),
            self.color,
        );
        out.push_str(&lines.join(&format!("\n{INDENT}")));
        out.push('\n');
        out.push_str(INDENT);
        self.col = INDENT.len();
        self.line_start = true;
    }

    /// Show the collected diagram as an image, reserving the rows it covers.
    fn show_diagram(&mut self, out: &mut String) {
        let Some(block) = self.diagram.take() else {
            return;
        };
        out.push_str(&block.show(self.width - INDENT.len()));
        out.push_str(INDENT);
        self.col = INDENT.len();
        self.line_start = true;
    }

    /// Append plain text, moving a word that would cross `width` to a new indented line.
    /// Code blocks are never wrapped.
    fn push_text(&mut self, out: &mut String, text: &str) {
        for piece in text.split_inclusive(' ') {
            let word = ui::display_width(piece.trim_end());
            if !self.fence && self.col > INDENT.len() && self.col + word > self.width {
                // Close styles for the line break, then reopen them on the new line.
                if self.color {
                    out.push_str(RESET);
                }
                out.push('\n');
                out.push_str(INDENT);
                if self.color && self.bold {
                    out.push_str("\x1b[1m");
                }
                if self.color && self.code {
                    out.push_str(CODE);
                }
                self.col = INDENT.len();
            }
            out.push_str(piece);
            self.col += ui::display_width(piece);
        }
    }
}

/// What a table check at the start of a line decided.
enum Step {
    /// More text is needed to decide.
    Wait,
    /// State changed; look at the line again.
    Again,
    /// Not a table: handle the line as text.
    Text,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(chunks: &[&str]) -> String {
        let mut md = Markdown {
            color: true,
            ..Markdown::new()
        };
        let mut out: String = chunks.iter().map(|c| md.feed(c)).collect();
        out.push_str(&md.finish());
        out
    }

    #[test]
    fn markers_split_across_chunks() {
        let whole = render(&["a **bold** and `code`\n- item"]);
        let split = render(&["a *", "*bo", "ld*", "* and `co", "de`\n", "-", " item"]);
        assert_eq!(whole, split);
        assert!(!whole.contains("**"));
        assert!(whole.contains("•"));
    }

    #[test]
    fn code_blocks_are_captured_raw_across_deltas() {
        let mut md = Markdown::new();
        for delta in [
            "Run:\n``",
            "`sh\ncargo te",
            "st -p x\necho **hi**\n```\ndone",
        ] {
            md.feed(delta);
        }
        md.finish();
        // Other tests add blocks in parallel, so look for this one rather than at an index.
        assert!(
            CODE_BLOCKS
                .lock()
                .unwrap()
                .iter()
                .any(|b| b == "cargo test -p x\necho **hi**")
        );
    }

    #[test]
    fn fences_are_not_styled_inside() {
        let out = render(&["```rust\nlet x = a * b;\n```\n"]);
        assert!(out.contains("a * b"));
    }

    #[test]
    fn long_lines_wrap_at_words_with_the_indent() {
        let mut md = Markdown {
            color: true,
            width: 20,
            ..Markdown::new()
        };
        let mut out: String = ["one two three ", "four fi", "ve six seven"]
            .iter()
            .map(|chunk| md.feed(chunk))
            .collect();
        out.push_str(&md.finish());
        let plain: String = out.replace(RESET, "");
        let lines: Vec<&str> = plain.lines().map(str::trim_end).collect();
        assert_eq!(lines, ["  one two three four", "  five six seven"]);
    }

    fn strip(text: &str) -> String {
        let mut out = String::new();
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() || c == '\\' {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    const TABLE: &str = "Intro\n\n| PF | CTC |\n|---|---:|\n| Min | ~55 L |\n| **Full** | ~63 L |\n\nAfter the table.\n";

    #[test]
    fn a_table_is_drawn_once_whatever_the_chunking() {
        let whole = render(&[TABLE]);
        let bytes: Vec<String> = TABLE.chars().map(String::from).collect();
        let chunks: Vec<&str> = bytes.iter().map(String::as_str).collect();
        assert_eq!(whole, render(&chunks));
        let plain = strip(&whole);
        assert!(plain.contains("┌"), "{plain}");
        assert!(plain.contains("│ Min  │ ~55 L │"), "{plain}");
        assert!(!plain.contains("|---|"));
        // Text before and after the table stays in order, each line indented.
        let intro = plain.find("Intro").unwrap();
        let top = plain.find('┌').unwrap();
        let after = plain.find("After the table.").unwrap();
        assert!(intro < top && top < after);
        assert!(plain.contains("\n  After the table."), "{plain}");
    }

    #[test]
    fn a_table_at_the_end_of_the_text_is_drawn_when_it_finishes() {
        let out = strip(&render(&["| a | b |\n|---|---|\n| 1 | 2 |"]));
        assert!(out.contains("│ 1 │ 2 │"), "{out}");
    }

    #[test]
    fn a_pipe_line_that_is_not_a_table_stays_text() {
        let out = strip(&render(&["| not a table\nnext line\n"]));
        assert!(out.contains("| not a table"), "{out}");
        assert!(out.contains("next line"));
        assert!(!out.contains('┌'));
    }

    #[test]
    fn tables_inside_code_fences_are_left_alone() {
        let out = strip(&render(&["```\n| a |\n|---|\n| 1 |\n```\n"]));
        assert!(out.contains("|---|"), "{out}");
        assert!(!out.contains('┌'));
    }

    fn graphics_render(graphics: &str, chunks: &[&str]) -> String {
        let mut md = Markdown {
            color: true,
            graphics: diagram::Graphics::parse(graphics),
            ..Markdown::new()
        };
        let mut out: String = chunks.iter().map(|c| md.feed(c)).collect();
        out.push_str(&md.finish());
        out
    }

    #[test]
    fn a_listed_diagram_becomes_an_image_sequence_without_its_source() {
        let src = "```mermaid\nflowchart LR\n  a --> b\n```\nafter\n";
        let whole = graphics_render("svg,mermaid", &[src]);
        let split = graphics_render(
            "svg,mermaid",
            &[
                "``",
                "`merm",
                "aid\nflow",
                "chart LR\n  a -",
                "-> b\n``",
                "`\nafter\n",
            ],
        );
        assert_eq!(whole, split);
        assert!(whole.contains("\x1b]7771;kind=svg,"), "{whole:?}");
        assert!(!whole.contains("flowchart"), "source is only inside base64");
        assert!(whole.ends_with("  after\n  "), "{whole:?}");
    }

    #[test]
    fn an_unlisted_diagram_prints_as_a_code_block() {
        let out = graphics_render("svg", &["```mermaid\nflowchart LR\n```\n"]);
        assert!(!out.contains("7771"));
        assert!(strip(&out).contains("flowchart LR"));
    }

    #[test]
    fn an_unclosed_diagram_is_shown_when_the_text_ends() {
        let out = graphics_render("svg", &["```svg\n<svg viewBox=\"0 0 10 10\"></svg>\n"]);
        assert!(out.contains("\x1b]7771;kind=svg,"), "{out:?}");
    }

    #[test]
    fn structure_still_renders_when_color_is_off() {
        let mut md = Markdown {
            color: false,
            graphics: diagram::Graphics::parse("svg"),
            ..Markdown::new()
        };
        let mut out = md.feed(
            "**x**\n\n| A | B |\n|---|---|\n| one | two |\n\n```svg\n\
             <svg viewBox=\"0 0 10 10\"></svg>\n```\n",
        );
        out.push_str(&md.finish());
        assert!(!out.contains("\x1b["));
        assert!(out.contains("┌"), "{out:?}");
        assert!(!out.contains("|---|"), "{out:?}");
        assert!(out.contains("\x1b]7771;kind=svg,"), "{out:?}");
    }
}
