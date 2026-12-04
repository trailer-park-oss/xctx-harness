//! Markdown tables drawn as boxes: columns sized to their content, cells wrapped to fit the
//! terminal, `:---:` alignment honoured, `**bold**`, `` `code` `` and `<br>` inside cells.

use crate::render::{CODE, HEADING, RESET};
use hypo_core::ui;
use unicode_width::UnicodeWidthChar;

#[derive(Clone, Copy, PartialEq, Default)]
struct Style {
    bold: bool,
    code: bool,
}

/// A run of text, one style per character: a word or a wrapped line.
type Styled = Vec<(char, Style)>;

#[derive(Clone, Copy, PartialEq)]
enum Align {
    Left,
    Center,
    Right,
}

/// A table starts with a header row and a delimiter row (`|---|:--:|`) of the same width.
pub fn is_header(first: &str, second: &str) -> bool {
    let (first, second) = (first.trim(), second.trim());
    if !first.starts_with('|') || !second.starts_with('|') {
        return false;
    }
    let delimiter = split_cells(second);
    delimiter.len() == split_cells(first).len()
        && delimiter.iter().all(|cell| {
            let dashes = cell.trim_matches(':');
            !dashes.is_empty() && dashes.chars().all(|c| c == '-') && cell.len() - dashes.len() <= 2
        })
}

/// Draw `lines` (header, delimiter, then rows) in at most `width` columns. One string per
/// output line, without indent or trailing newline.
pub fn render(lines: &[String], width: usize, color: bool) -> Vec<String> {
    let mut rows: Vec<Vec<String>> = lines.iter().map(|l| split_cells(l)).collect();
    // Row 1 is the delimiter row; it only carries the alignments.
    let aligns: Vec<Align> = rows.remove(1).iter().map(|c| align(c)).collect();
    let columns = aligns.len().max(1);
    let cells: Vec<Vec<Vec<Vec<Styled>>>> = rows
        .iter()
        .map(|row| {
            (0..columns)
                .map(|i| paragraphs(row.get(i).map_or("", String::as_str)))
                .collect()
        })
        .collect();

    let measure = |f: fn(&[Vec<Styled>]) -> usize| -> Vec<usize> {
        (0..columns)
            .map(|i| cells.iter().map(|row| f(&row[i])).max().unwrap_or(0).max(1))
            .collect()
    };
    let widths = fit_widths(
        &measure(natural),
        &measure(longest_word),
        width.saturating_sub(3 * columns + 1),
    );

    let rule = |left: &str, mid: &str, right: &str| {
        let bars: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
        ui::dim(&format!("{left}{}{right}", bars.join(mid)))
    };
    let bar = ui::dim("│");
    let wrapped: Vec<Vec<Vec<Styled>>> = cells
        .iter()
        .map(|row| {
            row.iter()
                .zip(&widths)
                .map(|(cell, &w)| wrap(cell, w))
                .collect()
        })
        .collect();
    let tall = wrapped.iter().any(|row| row.iter().any(|c| c.len() > 1));

    let mut out = vec![rule("┌", "┬", "┐")];
    for (r, row) in wrapped.iter().enumerate() {
        let height = row.iter().map(Vec::len).max().unwrap_or(1);
        for l in 0..height {
            let mut line = bar.clone();
            for (i, cell) in row.iter().enumerate() {
                let text = cell
                    .get(l)
                    .map_or_else(String::new, |s| paint(s, r == 0, color));
                let used = cell.get(l).map_or(0, text_width);
                let fill = widths[i].saturating_sub(used);
                let (left, right) = match aligns.get(i).copied().unwrap_or(Align::Left) {
                    Align::Left => (0, fill),
                    Align::Right => (fill, 0),
                    Align::Center => (fill / 2, fill - fill / 2),
                };
                line.push_str(&format!(
                    " {}{text}{} {bar}",
                    " ".repeat(left),
                    " ".repeat(right)
                ));
            }
            out.push(line);
        }
        if r == 0 || (tall && r + 1 < wrapped.len()) {
            out.push(rule("├", "┼", "┤"));
        }
    }
    out.push(rule("└", "┴", "┘"));
    out
}

/// Cells of one row: leading and trailing `|` dropped, `\|` kept as text.
fn split_cells(line: &str) -> Vec<String> {
    let line = line.trim();
    let line = line.strip_prefix('|').unwrap_or(line);
    let line = match line.strip_suffix('|') {
        Some(rest) if !rest.ends_with('\\') => rest,
        _ => line,
    };
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&'|') {
            cell.push('|');
            chars.next();
        } else if c == '|' {
            cells.push(cell.trim().to_owned());
            cell.clear();
        } else {
            cell.push(c);
        }
    }
    cells.push(cell.trim().to_owned());
    cells
}

fn align(delimiter: &str) -> Align {
    match (delimiter.starts_with(':'), delimiter.ends_with(':')) {
        (true, true) => Align::Center,
        (false, true) => Align::Right,
        _ => Align::Left,
    }
}

/// A cell as paragraphs (split at `<br>`) of words, with `**bold**` and `` `code` `` as styles.
fn paragraphs(cell: &str) -> Vec<Vec<Styled>> {
    let mut text = cell.to_owned();
    for br in ["<br>", "<br/>", "<br />", "<BR>"] {
        text = text.replace(br, "\n");
    }
    text.split('\n').map(words).collect()
}

fn words(paragraph: &str) -> Vec<Styled> {
    let chars: Vec<char> = paragraph.chars().collect();
    let (mut words, mut word) = (Vec::new(), Styled::new());
    let mut style = Style::default();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '`' {
            style.code = !style.code;
        } else if c == '*' && !style.code && chars.get(i + 1) == Some(&'*') {
            style.bold = !style.bold;
            i += 1;
        } else if c == '\\'
            && !style.code
            && chars.get(i + 1).is_some_and(char::is_ascii_punctuation)
        {
            i += 1;
            word.push((chars[i], style));
        } else if c.is_whitespace() {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
        } else {
            word.push((c, style));
        }
        i += 1;
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

fn text_width(text: &Styled) -> usize {
    text.iter().map(|&(c, _)| c.width().unwrap_or(0)).sum()
}

/// Width of the longest paragraph on one line.
fn natural(paragraphs: &[Vec<Styled>]) -> usize {
    paragraphs
        .iter()
        .map(|words| words.iter().map(text_width).sum::<usize>() + words.len().saturating_sub(1))
        .max()
        .unwrap_or(0)
}

fn longest_word(paragraphs: &[Vec<Styled>]) -> usize {
    paragraphs
        .iter()
        .flatten()
        .map(text_width)
        .max()
        .unwrap_or(0)
}

/// Column widths: each column's natural width when the table fits; otherwise every column
/// keeps its longest word and the rest of the room is shared by how much each wants.
fn fit_widths(natural: &[usize], longest: &[usize], available: usize) -> Vec<usize> {
    if natural.iter().sum::<usize>() <= available {
        return natural.to_vec();
    }
    let mut widths = longest.to_vec();
    let floor: usize = widths.iter().sum();
    if floor > available {
        // Not even the words fit: shrink the widest columns, breaking long words.
        while widths.iter().sum::<usize>() > available {
            let widest = (0..widths.len()).max_by_key(|&i| widths[i]).unwrap_or(0);
            if widths[widest] <= 3 {
                break;
            }
            widths[widest] -= 1;
        }
        return widths;
    }
    let want: Vec<usize> = natural.iter().zip(longest).map(|(n, l)| n - l).collect();
    let total: usize = want.iter().sum();
    let pool = available - floor;
    let mut left = pool;
    for (width, want) in widths.iter_mut().zip(&want) {
        let share = pool * want / total.max(1);
        *width += share;
        left -= share;
    }
    while left > 0 {
        let before = left;
        for (i, width) in widths.iter_mut().enumerate() {
            if left > 0 && *width < natural[i] {
                *width += 1;
                left -= 1;
            }
        }
        if left == before {
            break;
        }
    }
    widths
}

/// A cell's paragraphs as lines of at most `width` columns; words longer than that break.
fn wrap(paragraphs: &[Vec<Styled>], width: usize) -> Vec<Styled> {
    let mut lines = Vec::new();
    for words in paragraphs {
        let (mut line, mut used) = (Styled::new(), 0);
        for word in words {
            let w = text_width(word);
            if w > width {
                if !line.is_empty() {
                    lines.push(std::mem::take(&mut line));
                }
                let mut chunk_width = 0;
                for &(c, style) in word {
                    let cw = c.width().unwrap_or(0);
                    if chunk_width + cw > width && !line.is_empty() {
                        lines.push(std::mem::take(&mut line));
                        chunk_width = 0;
                    }
                    line.push((c, style));
                    chunk_width += cw;
                }
                used = chunk_width;
                continue;
            }
            if !line.is_empty() && used + 1 + w > width {
                lines.push(std::mem::take(&mut line));
                used = 0;
            }
            if !line.is_empty() {
                line.push((' ', Style::default()));
                used += 1;
            }
            line.extend_from_slice(word);
            used += w;
        }
        lines.push(line);
    }
    lines
}

/// A line with its styles as escape sequences; the header row is bold and colored.
fn paint(line: &Styled, header: bool, color: bool) -> String {
    if !color {
        return line.iter().map(|&(c, _)| c).collect();
    }
    if header {
        let text: String = line.iter().map(|&(c, _)| c).collect();
        return format!("{HEADING}{text}{RESET}");
    }
    let (mut out, mut current) = (String::new(), Style::default());
    for &(c, style) in line {
        if style != current {
            out.push_str(RESET);
            if style.bold {
                out.push_str("\x1b[1m");
            }
            if style.code {
                out.push_str(CODE);
            }
            current = style;
        }
        out.push(c);
    }
    if current != Style::default() {
        out.push_str(RESET);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(rows: &[&str]) -> Vec<String> {
        rows.iter().map(|r| (*r).to_owned()).collect()
    }

    fn plain(lines: Vec<String>) -> Vec<String> {
        lines
            .into_iter()
            .map(|l| {
                let mut out = String::new();
                let mut chars = l.chars();
                while let Some(c) = chars.next() {
                    if c == '\x1b' {
                        for c in chars.by_ref() {
                            if c.is_ascii_alphabetic() {
                                break;
                            }
                        }
                    } else {
                        out.push(c);
                    }
                }
                out
            })
            .collect()
    }

    #[test]
    fn columns_fit_their_content_and_follow_the_alignment() {
        let table = lines(&[
            "| Structure | CTC |",
            "|---|---:|",
            "| Statutory minimum PF | ~₹55.7 L |",
            "| Full 12% of basic | ~₹62.9 L |",
        ]);
        assert_eq!(
            plain(render(&table, 80, true)),
            [
                "┌──────────────────────┬──────────┐",
                "│ Structure            │      CTC │",
                "├──────────────────────┼──────────┤",
                "│ Statutory minimum PF │ ~₹55.7 L │",
                "│ Full 12% of basic    │ ~₹62.9 L │",
                "└──────────────────────┴──────────┘",
            ]
        );
    }

    #[test]
    fn a_narrow_terminal_wraps_cells_and_never_overflows() {
        let table = lines(&[
            "| Plan | Notes |",
            "|---|---|",
            "| Basic | The statutory minimum applies on both the employer and the employee side |",
            "| Full | Twelve percent of basic |",
        ]);
        let out = plain(render(&table, 40, true));
        assert!(out.iter().all(|l| ui::display_width(l) <= 40), "{out:#?}");
        assert!(out.len() > 6, "the long cell wraps onto more lines");
        assert!(out.iter().any(|l| l.contains("minimum")));
        assert!(
            out.iter().any(|l| l.starts_with('├')),
            "tall rows are separated"
        );
    }

    #[test]
    fn inline_markup_is_styled_not_printed() {
        let table = lines(&["| a |", "|---|", "| **b** `c` x\\|y |"]);
        let out = render(&table, 80, true);
        let text = plain(out.clone()).join("\n");
        assert!(text.contains("b c x|y"));
        assert!(!text.contains("**") && !text.contains('`'));
        assert!(out.iter().any(|l| l.contains("\x1b[1m")));
    }

    #[test]
    fn br_starts_a_new_line_in_a_cell() {
        let table = lines(&["| a |", "|---|", "| one<br>two |"]);
        let out = plain(render(&table, 80, true));
        assert!(out.iter().any(|l| l.contains("one")));
        assert!(out.iter().any(|l| l.contains("two")));
        assert!(!out.iter().any(|l| l.contains("one") && l.contains("two")));
    }

    #[test]
    fn only_a_header_with_a_matching_delimiter_row_is_a_table() {
        assert!(is_header("| a | b |", "|---|:-:|"));
        assert!(is_header("| a | b |\n", "| --- | ---: |\n"));
        assert!(!is_header("| a | b |", "|---|"));
        assert!(!is_header("| a | b |", "| x | y |"));
        assert!(!is_header("a | b", "---|---"));
    }

    #[test]
    fn a_word_longer_than_its_column_breaks() {
        let table = lines(&["| id |", "|---|", "| abcdefghijklmnopqrstuvwxyz |"]);
        let out = plain(render(&table, 14, true));
        assert!(out.iter().all(|l| ui::display_width(l) <= 14), "{out:#?}");
        let joined: String = out.concat();
        assert!(["abcde", "vwxyz"].iter().all(|part| joined.contains(part)));
    }
}
