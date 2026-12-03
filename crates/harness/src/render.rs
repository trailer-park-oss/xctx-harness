//! Light markdown styling for streamed model text: headings, `**bold**`, `inline code`,
//! fenced code blocks and `-` bullets, word-wrapped to the terminal with the indent kept.
//! Works on arbitrary chunk boundaries by holding back the few characters that could still
//! start a marker, and a trailing partial word. Without color the text passes through.

use hypo_core::ui;

const INDENT: &str = "  ";
const CODE: &str = "\x1b[38;5;180m";
const HEADING: &str = "\x1b[1;38;5;141m";
const RESET: &str = "\x1b[0m";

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
        }
    }

    pub fn feed(&mut self, delta: &str) -> String {
        if !self.color {
            return delta.to_owned();
        }
        self.buf.push_str(delta);
        self.render(false)
    }

    /// Flushes held-back text and resets styles.
    pub fn finish(&mut self) -> String {
        if !self.color {
            return String::new();
        }
        let mut out = self.render(true);
        if self.bold || self.code || self.fence {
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
                    self.fence = !self.fence;
                    out.push_str(&ui::dim(line.trim_end()));
                    if line.ends_with('\n') {
                        out.push('\n');
                        out.push_str(INDENT);
                        self.col = INDENT.len();
                    }
                    continue;
                }
                self.line_start = false;
                if self.fence {
                    out.push_str(CODE);
                    continue;
                }
                let hashes = self.buf.chars().take_while(|&c| c == '#').count();
                if (1..=6).contains(&hashes) && self.buf[hashes..].starts_with(' ') {
                    self.buf.drain(..=hashes);
                    out.push_str(HEADING);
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
                    if self.bold || self.code || self.fence {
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
                        out.push_str(if self.bold { "\x1b[1m" } else { "\x1b[22m" });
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
                    out.push_str(if self.code { CODE } else { "\x1b[39m" });
                    if !self.code && self.bold {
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
        out
    }

    /// Append plain text, moving a word that would cross `width` to a new indented line.
    /// Code blocks are never wrapped.
    fn push_text(&mut self, out: &mut String, text: &str) {
        for piece in text.split_inclusive(' ') {
            let word = ui::display_width(piece.trim_end());
            if !self.fence && self.col > INDENT.len() && self.col + word > self.width {
                // Close styles for the line break, then reopen them on the new line.
                out.push_str(RESET);
                out.push('\n');
                out.push_str(INDENT);
                if self.bold {
                    out.push_str("\x1b[1m");
                }
                if self.code {
                    out.push_str(CODE);
                }
                self.col = INDENT.len();
            }
            out.push_str(piece);
            self.col += ui::display_width(piece);
        }
    }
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

    #[test]
    fn plain_when_color_is_off() {
        let mut md = Markdown {
            color: false,
            ..Markdown::new()
        };
        assert_eq!(md.feed("**x**"), "**x**");
    }
}
