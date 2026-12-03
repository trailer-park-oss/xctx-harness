//! Terminal presentation shared by `hypo` and the harness: colors, widths,
//! day labels, a spinner, and the session list.
//!
//! Color is on when stdout is a terminal, unless `NO_COLOR` is set or `TERM=dumb`;
//! `CLICOLOR_FORCE=1` turns it on regardless.

use crate::search::SessionHit;
use chrono::{Local, NaiveDate};
use regex::Regex;
use std::{
    io::{IsTerminal, Write},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

static COLOR: LazyLock<bool> = LazyLock::new(|| {
    let env = |key: &str| std::env::var_os(key).is_some_and(|v| !v.is_empty());
    if env("CLICOLOR_FORCE") {
        return true;
    }
    !env("NO_COLOR")
        && std::env::var("TERM").map_or(true, |t| t != "dumb")
        && std::io::stdout().is_terminal()
});

pub fn color() -> bool {
    *COLOR
}

/// Wrap `text` in an SGR sequence (`code` like `"1"` or `"38;5;209"`).
pub fn paint(code: &str, text: &str) -> String {
    if color() && !text.is_empty() {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

pub fn bold(t: &str) -> String {
    paint("1", t)
}
pub fn dim(t: &str) -> String {
    paint("2", t)
}
pub fn red(t: &str) -> String {
    paint("31", t)
}
pub fn green(t: &str) -> String {
    paint("32", t)
}
pub fn yellow(t: &str) -> String {
    paint("33", t)
}
pub fn cyan(t: &str) -> String {
    paint("36", t)
}
pub fn accent(t: &str) -> String {
    paint("38;5;141", t)
}

/// Each source keeps one color everywhere.
pub fn source_color(source: &str) -> &'static str {
    match source {
        "Claude" | "Claude UI" => "38;5;209",
        "Cursor" => "38;5;75",
        "Codex" => "38;5;114",
        "Copilot" => "38;5;176",
        "Harness" => "38;5;141",
        "Jira" => "38;5;33",
        _ => "38;5;250",
    }
}

pub fn success(message: &str) -> String {
    format!("{} {message}", green("✓"))
}

pub fn failure(message: &str) -> String {
    format!("{} {message}", red("✗"))
}

/// Terminal columns, capped so lines stay readable on very wide screens.
pub fn width() -> usize {
    let columns = crossterm::terminal::size()
        .ok()
        .map(|(c, _)| c as usize)
        .filter(|&c| c > 0)
        .or_else(|| std::env::var("COLUMNS").ok()?.parse().ok())
        .unwrap_or(100);
    columns.clamp(40, 140)
}

pub fn display_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// Cut `text` to `max` display columns, ending in `…` when shortened.
pub fn fit(text: &str, max: usize) -> String {
    if display_width(text) <= max {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w + 1 > max {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

/// `fit`, but starting shortly before the first query word so the match stays visible.
pub fn around_match(text: &str, query: &str, max: usize) -> String {
    let lowered = text.to_lowercase();
    let first = query
        .split_whitespace()
        .filter_map(|term| lowered.find(&term.to_lowercase()))
        .min();
    let chars: Vec<char> = text.chars().collect();
    let Some(byte) = first.filter(|_| lowered.len() == text.len()) else {
        return fit(text, max);
    };
    let at = text[..byte].chars().count();
    let lead = max / 4;
    if at + 10 < max || at < lead {
        return fit(text, max);
    }
    let rest: String = chars[at - lead..].iter().collect();
    format!("…{}", fit(rest.trim_start(), max.saturating_sub(1)))
}

/// `fit`, then pad with spaces to exactly `cols` columns.
pub fn pad(text: &str, cols: usize) -> String {
    let text = fit(text, cols);
    let fill = cols.saturating_sub(display_width(&text));
    format!("{text}{}", " ".repeat(fill))
}

/// `$HOME/x` → `~/x`.
pub fn tilde(path: &str) -> String {
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && path.starts_with(&home) => {
            format!("~{}", &path[home.len()..])
        }
        _ => path.to_owned(),
    }
}

/// `Today`, `Yesterday`, a weekday within the last week, else `Mon 23 Nov` (plus year if not this year).
pub fn day_label(day: &str) -> String {
    let Ok(date) = NaiveDate::parse_from_str(day, "%Y-%m-%d") else {
        return day.to_owned();
    };
    let today = Local::now().date_naive();
    match (today - date).num_days() {
        0 => "Today".into(),
        1 => "Yesterday".into(),
        2..=6 => date.format("%A").to_string(),
        _ if date.format("%Y").to_string() == today.format("%Y").to_string() => {
            date.format("%a %-d %b").to_string()
        }
        _ => date.format("%a %-d %b %Y").to_string(),
    }
}

/// Bold-yellow every case-insensitive occurrence of a query word. Apply after `fit`.
/// `base` is the SGR code of the surrounding style, restored after each match (`""` for none).
pub fn highlight(text: &str, query: &str, base: &str) -> String {
    if !color() {
        return text.to_owned();
    }
    let terms: Vec<String> = query
        .split_whitespace()
        .filter(|t| t.chars().count() > 1)
        .map(regex::escape)
        .collect();
    if terms.is_empty() {
        return text.to_owned();
    }
    let Ok(pattern) = Regex::new(&format!("(?i){}", terms.join("|"))) else {
        return text.to_owned();
    };
    pattern
        .replace_all(text, |m: &regex::Captures| {
            let restore = if base.is_empty() {
                String::new()
            } else {
                format!("\x1b[{base}m")
            };
            format!("\x1b[0;1;33m{}\x1b[0m{restore}", &m[0])
        })
        .into_owned()
}

pub fn short_id(session: &str) -> String {
    session.chars().take(8).collect()
}

pub struct ListOptions<'a> {
    /// Highlighted in titles and snippets; empty for a plain listing.
    pub query: &'a str,
    /// Prefix rows with `1`, `2`, … for picking.
    pub numbered: bool,
    /// Left margin.
    pub indent: usize,
}

/// Sessions grouped under day headings, one line each, plus the matching snippet for searches.
pub fn session_list(hits: &[SessionHit], options: &ListOptions) -> String {
    let margin = " ".repeat(options.indent);
    let total = width().saturating_sub(options.indent + 1);
    let number_cols = if options.numbered { 4 } else { 0 };
    let project_cols = hits
        .iter()
        .map(|h| display_width(&h.project))
        .max()
        .unwrap_or(0)
        .clamp(6, 20);
    let source_cols = 8;
    // number, dot+space, source, gap, project, gap, title, gap, turns(8), gap, id(8)
    let fixed = number_cols + 2 + source_cols + 1 + project_cols + 2 + 2 + 8 + 2 + 8;
    let title_cols = total.saturating_sub(fixed).max(12);

    let mut out = String::new();
    let mut current_day = "";
    for (index, hit) in hits.iter().enumerate() {
        if hit.day != current_day {
            if !current_day.is_empty() {
                out.push('\n');
            }
            current_day = &hit.day;
            out.push_str(&format!("{margin}{}\n", bold(&day_label(&hit.day))));
        }
        let number = if options.numbered {
            dim(&format!("{:>2}. ", index + 1))
        } else {
            String::new()
        };
        let code = source_color(&hit.source);
        let title = if hit.title.is_empty() {
            "(untitled)".to_owned()
        } else {
            hit.title.clone()
        };
        let turns = format!(
            "{:>3} msg{}",
            hit.turns,
            if hit.turns == 1 { " " } else { "s" }
        );
        out.push_str(&format!(
            "{margin}{number}{} {} {}  {}  {}  {}\n",
            paint(code, "●"),
            paint(code, &pad(&hit.source, source_cols)),
            cyan(&pad(&hit.project, project_cols)),
            highlight(&pad(&title, title_cols), options.query, ""),
            dim(&turns),
            dim(&short_id(&hit.session)),
        ));
        if hit.matched != "Recent" && !hit.snippet.is_empty() {
            let lead = number_cols + 2;
            let snippet_cols = total.saturating_sub(lead + 2);
            out.push_str(&format!(
                "{margin}{}{} {}\n",
                " ".repeat(lead),
                dim("╰"),
                dim(&highlight(
                    &around_match(&hit.snippet, options.query, snippet_cols),
                    options.query,
                    "2"
                )),
            ));
        }
    }
    out
}

/// Animated `⠋ message` on stderr until stopped or dropped. Silent when stderr isn't a terminal.
pub struct Spinner {
    running: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Spinner {
    pub fn start(message: &str) -> Self {
        let running = Arc::new(AtomicBool::new(true));
        let thread = (std::io::stderr().is_terminal() && color()).then(|| {
            let running = running.clone();
            let message = message.to_owned();
            std::thread::spawn(move || {
                const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
                let mut tick = 0;
                // Short sleeps between frames so `stop` returns quickly.
                while running.load(Ordering::Relaxed) {
                    if tick % 8 == 0 {
                        let frame = FRAMES[(tick / 8) % FRAMES.len()];
                        let mut err = std::io::stderr().lock();
                        let _ = write!(err, "\r\x1b[2K{} {}", accent(frame), dim(&message));
                        let _ = err.flush();
                    }
                    tick += 1;
                    std::thread::sleep(Duration::from_millis(10));
                }
                let mut err = std::io::stderr().lock();
                let _ = write!(err, "\r\x1b[2K");
                let _ = err.flush();
            })
        });
        Self { running, thread }
    }

    /// Clears the spinner line. Safe to call more than once.
    pub fn stop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_respects_display_width() {
        assert_eq!(fit("hello", 10), "hello");
        assert_eq!(fit("hello world", 6), "hello…");
        assert_eq!(display_width(&fit("日本語テキスト", 7)), 7);
        assert_eq!(display_width(&pad("ab", 5)), 5);
        let long = format!("{} needle tail", "x ".repeat(100));
        assert!(around_match(&long, "needle", 40).contains("needle"));
        assert_eq!(around_match("short needle", "needle", 40), "short needle");
    }

    #[test]
    fn day_labels() {
        let today = Local::now().date_naive();
        assert_eq!(day_label(&today.format("%Y-%m-%d").to_string()), "Today");
        let yesterday = today.pred_opt().unwrap();
        assert_eq!(
            day_label(&yesterday.format("%Y-%m-%d").to_string()),
            "Yesterday"
        );
        assert_eq!(day_label("not a day"), "not a day");
    }
}
