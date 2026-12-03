//! Light markdown styling for streamed model text: headings, `**bold**`, `inline code`,
//! fenced code blocks and `-` bullets. Works on arbitrary chunk boundaries by holding back
//! the few characters that could still start a marker. Without color the text passes through.

use hypo_core::ui;

const INDENT: &str = "  ";
const CODE: &str = "\x1b[38;5;180m";
const HEADING: &str = "\x1b[1;38;5;141m";
const RESET: &str = "\x1b[0m";

pub struct Markdown {
    buf: String,
    color: bool,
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
                        out.push('*');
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
                    let end = if end == 0 { c.len_utf8() } else { end };
                    out.extend(self.buf.drain(..end));
                }
            }
        }
        out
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
    fn plain_when_color_is_off() {
        let mut md = Markdown {
            color: false,
            ..Markdown::new()
        };
        assert_eq!(md.feed("**x**"), "**x**");
    }
}
