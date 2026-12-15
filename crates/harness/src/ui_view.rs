//! `harness ui`: the widget board in a pane of its own, and one-shot edits for scripts and subagents.
//!
//! It reads and writes the same files as the agent's `ui` tool ([`crate::widgets::Store`]), so a widget
//! shown here is still visible to the agent, and the agent sees what the user checks off.

use crate::widgets::{self, Hit, Kind, Status, Store};
use anyhow::{Context, Result, bail};
use crossterm::{
    cursor,
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
        KeyModifiers, MouseButton, MouseEventKind,
    },
    execute, queue,
    style::Print,
    terminal::{self, ClearType},
};
use hypo_core::ui;
use serde_json::json;
use std::{
    collections::HashSet,
    io::{Write, stdout},
    path::PathBuf,
    time::{Duration, Instant},
};

const USAGE: &str = "usage: harness ui [watch] [--dir <store dir>] [--folder <path>]\n       \
harness ui list [--json]\n       harness ui set <id> <n> <todo|doing|done>\n       \
harness ui add <id> <text...>\n       harness ui create <kind> <title> [items...]\n       harness ui rm <id|all>";

#[derive(Debug, PartialEq, Eq)]
enum Cmd {
    Watch,
    List {
        json: bool,
    },
    Set {
        id: String,
        n: usize,
        status: Status,
    },
    Add {
        id: String,
        text: String,
    },
    Create {
        kind: String,
        title: String,
        items: Vec<String>,
    },
    Rm(String),
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Flags {
    dir: Option<PathBuf>,
    folder: Option<PathBuf>,
    json: bool,
}

fn parse(args: &[String]) -> Result<(Cmd, Flags)> {
    let mut flags = Flags::default();
    let mut words = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--dir" => flags.dir = Some(it.next().context("--dir needs a path")?.into()),
            "--folder" => flags.folder = Some(it.next().context("--folder needs a path")?.into()),
            "--json" => flags.json = true,
            "-h" | "--help" | "help" => bail!("{USAGE}"),
            _ => words.push(arg.clone()),
        }
    }
    let mut words = words.into_iter();
    let cmd = match words.next().as_deref() {
        None | Some("watch") => Cmd::Watch,
        Some("list") => Cmd::List { json: flags.json },
        Some("set") => {
            let (Some(id), Some(n), Some(status)) = (words.next(), words.next(), words.next())
            else {
                bail!("usage: harness ui set <id> <n> <todo|doing|done>");
            };
            let n = n
                .parse()
                .with_context(|| format!("`{n}` is not an item number (1-based)"))?;
            Cmd::Set {
                id,
                n,
                status: Status::parse(&status)?,
            }
        }
        Some("add") => {
            let id = words
                .next()
                .context("usage: harness ui add <id> <text...>")?;
            let text = words.collect::<Vec<_>>().join(" ");
            if text.is_empty() {
                bail!("usage: harness ui add <id> <text...>");
            }
            Cmd::Add { id, text }
        }
        Some("create") => {
            let (Some(kind), Some(title)) = (words.next(), words.next()) else {
                bail!("usage: harness ui create <kind> <title> [items...]");
            };
            Cmd::Create {
                kind,
                title,
                items: words.collect(),
            }
        }
        Some("rm" | "remove") => Cmd::Rm(words.next().context("usage: harness ui rm <id|all>")?),
        Some(other) => bail!("unknown command `{other}`\n{USAGE}"),
    };
    Ok((cmd, flags))
}

pub fn cli(args: &[String]) -> i32 {
    match run(args) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{error:#}");
            1
        }
    }
}

fn run(args: &[String]) -> Result<()> {
    let (cmd, flags) = parse(args)?;
    let store = match (&flags.dir, &flags.folder) {
        (Some(dir), _) => Store::at(dir.clone()),
        (None, Some(folder)) => Store::for_folder(folder),
        _ => Store::for_folder(&std::env::current_dir()?),
    };
    let reply = match cmd {
        Cmd::Watch => return watch(&store),
        Cmd::List { json: true } => serde_json::to_string_pretty(&store.list())?,
        Cmd::List { json: false } => widgets::digest(&store.list()),
        Cmd::Set { id, n, status } => widgets::digest(&[store.set_status(&id, n, status, "user")?]),
        Cmd::Add { id, text } => {
            store.apply(&json!({"action": "add", "id": id, "items": [text]}), "user")?
        }
        Cmd::Create { kind, title, items } => store.apply(
            &json!({"action": "create", "kind": kind, "title": title, "items": items}),
            "user",
        )?,
        Cmd::Rm(id) => {
            let done = store.apply(&json!({"action": "remove", "id": id}), "user")?;
            format!("{done}\n{}", widgets::digest(&store.list()))
        }
    };
    println!("{}", reply.trim_end());
    Ok(())
}

/// The cursor moves over the todo items on screen, across widgets: `(widget index, item index)` in
/// screen order. Items of a collapsed widget are not on screen.
fn targets(widgets: &[widgets::Widget], collapsed: &HashSet<String>) -> Vec<(usize, usize)> {
    widgets
        .iter()
        .enumerate()
        .filter(|(_, w)| w.kind == Kind::Todo && !collapsed.contains(&w.id))
        .flat_map(|(wi, w)| (0..w.items.len()).map(move |ii| (wi, ii)))
        .collect()
}

/// The widget a widget-wide key (`a`, `r`, `C`, `x`) acts on: the selected item's, else the first
/// todo list on screen, else any todo list.
fn focus_widget(
    widgets: &[widgets::Widget],
    spots: &[(usize, usize)],
    sel: usize,
    collapsed: &HashSet<String>,
) -> Option<usize> {
    let todo = |w: &&widgets::Widget| w.kind == Kind::Todo;
    spots.get(sel).map(|s| s.0).or_else(|| {
        let open = widgets
            .iter()
            .position(|w| todo(&w) && !collapsed.contains(&w.id));
        open.or_else(|| widgets.iter().position(|w| todo(&w)))
    })
}

#[derive(Debug, PartialEq, Eq)]
enum Act {
    None,
    Quit,
    Cycle,
    /// Remove the whole widget (after a y/n).
    Remove,
    Fold,
    Add,
    Edit,
    Rename,
    Delete,
    MoveUp,
    MoveDown,
    New,
    ClearDone,
}

/// Key handling without the terminal: moves `sel` within `count` targets, says what else to do.
fn key(sel: &mut usize, count: usize, k: KeyEvent) -> Act {
    let last = count.saturating_sub(1);
    *sel = (*sel).min(last);
    let alt = k.modifiers.contains(KeyModifiers::ALT);
    match k.code {
        KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => Act::Quit,
        KeyCode::Char('q') | KeyCode::Esc => Act::Quit,
        KeyCode::Up if alt && count > 0 => Act::MoveUp,
        KeyCode::Down if alt && count > 0 => Act::MoveDown,
        KeyCode::Char('K') if count > 0 => Act::MoveUp,
        KeyCode::Char('J') if count > 0 => Act::MoveDown,
        KeyCode::Up | KeyCode::Char('k') => {
            *sel = sel.saturating_sub(1);
            Act::None
        }
        KeyCode::Down | KeyCode::Char('j') => {
            *sel = (*sel + 1).min(last);
            Act::None
        }
        KeyCode::Char(' ') | KeyCode::Enter if count > 0 => Act::Cycle,
        KeyCode::Char('e') if count > 0 => Act::Edit,
        KeyCode::Char('d') | KeyCode::Delete if count > 0 => Act::Delete,
        KeyCode::Char('x') => Act::Remove,
        KeyCode::Char('c') => Act::Fold,
        KeyCode::Char('a') => Act::Add,
        KeyCode::Char('r') => Act::Rename,
        KeyCode::Char('n') => Act::New,
        KeyCode::Char('C') => Act::ClearDone,
        _ => Act::None,
    }
}

/// Moving the selected item one step: `(widget, from, to, new selection)`, or nothing at the edge of
/// its list (items never move across widgets).
fn step(spots: &[(usize, usize)], sel: usize, down: bool) -> Option<(usize, usize, usize, usize)> {
    let &(wi, from) = spots.get(sel)?;
    let next = if down { sel + 1 } else { sel.checked_sub(1)? };
    let &(wj, to) = spots.get(next)?;
    (wj == wi).then_some((wi, from, to, next))
}

/// The items left after clearing the done ones, as `items` for an `update` (status kept), or nothing
/// when no item is done.
fn without_done(items: &[widgets::Item]) -> Option<Vec<String>> {
    let kept: Vec<String> = items
        .iter()
        .filter_map(|i| match i.status {
            Status::Done => None,
            Status::Doing => Some(format!("[~] {}", i.text)),
            Status::Todo => Some(format!("[ ] {}", i.text)),
        })
        .collect();
    (kept.len() < items.len()).then_some(kept)
}

/// A one-line text field: the characters and a cursor between them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Input {
    chars: Vec<char>,
    cur: usize,
}

#[derive(Debug, PartialEq, Eq)]
enum Typed {
    Editing,
    Submit,
    Cancel,
}

impl Input {
    fn new(text: &str) -> Self {
        let chars: Vec<char> = text.chars().collect();
        Self {
            cur: chars.len(),
            chars,
        }
    }

    fn text(&self) -> String {
        self.chars.iter().collect::<String>().trim().to_owned()
    }

    fn key(&mut self, k: KeyEvent) -> Typed {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Enter => return Typed::Submit,
            KeyCode::Esc => return Typed::Cancel,
            KeyCode::Char('c') if ctrl => return Typed::Cancel,
            KeyCode::Char('u') if ctrl => {
                self.chars.drain(..self.cur);
                self.cur = 0;
            }
            KeyCode::Char('a') if ctrl => self.cur = 0,
            KeyCode::Char('e') if ctrl => self.cur = self.chars.len(),
            KeyCode::Home => self.cur = 0,
            KeyCode::End => self.cur = self.chars.len(),
            KeyCode::Char(c) if !ctrl && !c.is_control() => {
                self.chars.insert(self.cur, c);
                self.cur += 1;
            }
            KeyCode::Backspace if self.cur > 0 => {
                self.cur -= 1;
                self.chars.remove(self.cur);
            }
            KeyCode::Delete if self.cur < self.chars.len() => {
                self.chars.remove(self.cur);
            }
            KeyCode::Left => self.cur = self.cur.saturating_sub(1),
            KeyCode::Right => self.cur = (self.cur + 1).min(self.chars.len()),
            _ => {}
        }
        Typed::Editing
    }

    /// The field in `width` cells, scrolled to keep the cursor (a reversed cell) in view.
    fn show(&self, width: usize) -> String {
        let width = width.max(2);
        let start = self.cur.saturating_sub(width - 1);
        let end = (start + width).min(self.chars.len());
        let before: String = self.chars[start..self.cur].iter().collect();
        let at = self.chars.get(self.cur).copied().unwrap_or(' ');
        let after: String = self
            .chars
            .get(self.cur + 1..end.max(self.cur + 1))
            .map_or_else(String::new, |s| s.iter().collect());
        format!("{before}\x1b[7m{at}\x1b[27m{after}")
    }
}

/// What the viewer is doing besides showing the board.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Normal,
    /// Typing new items for widget `id`, in a field under its last item.
    Add {
        id: String,
        input: Input,
    },
    /// Rewriting item `item` (0-based) of `id` in place.
    Edit {
        id: String,
        item: usize,
        input: Input,
    },
    Rename {
        id: String,
        input: Input,
    },
    /// Typing the title of a new todo list.
    New {
        input: Input,
    },
    /// `x` was pressed: waiting for y/n before removing `id`.
    Confirm {
        id: String,
        title: String,
    },
}

impl Mode {
    fn input(&mut self) -> Option<&mut Input> {
        match self {
            Self::Add { input, .. }
            | Self::Edit { input, .. }
            | Self::Rename { input, .. }
            | Self::New { input } => Some(input),
            Self::Normal | Self::Confirm { .. } => None,
        }
    }
}

/// An item being dragged: item `from` of widget `wi`, currently over item `over`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Drag {
    wi: usize,
    from: usize,
    over: Option<usize>,
}

/// What a screen row stands for: a widget row, or the "+ add item" row under todo list `.0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Spot {
    Hit(Hit),
    Add(usize),
}

struct Line {
    text: String,
    spot: Spot,
    close_col: Option<usize>,
    /// The open text field is on this row (the view follows it).
    input: bool,
}

/// The widgets as hit-testable rows (or a hint when there are none).
fn board(
    widgets: &[widgets::Widget],
    selected: Option<(usize, usize)>,
    collapsed: &HashSet<String>,
    width: usize,
) -> Vec<widgets::Row> {
    if widgets.is_empty() {
        let plain = |text: &str| widgets::Row {
            text: text.into(),
            hit: Hit::None,
            close_col: None,
        };
        vec![
            plain(""),
            plain("  no widgets yet — press n for a new todo list, or ask the agent"),
        ]
    } else {
        widgets::render_rows(widgets, width, selected, collapsed)
    }
}

fn widget_of(hit: Hit) -> Option<usize> {
    match hit {
        Hit::Title(wi) | Hit::Item(wi, _) => Some(wi),
        Hit::None => None,
    }
}

/// The board as screen lines: the widget rows with the open field, drag markers and an "+ add item"
/// row under every open todo list. The row count does not depend on `mode` or `drag` (bar a new
/// list's field at the very end), so hits stay put while typing or dragging.
fn lines(
    widgets: &[widgets::Widget],
    selected: Option<(usize, usize)>,
    collapsed: &HashSet<String>,
    width: usize,
    mode: &Mode,
    drag: Option<Drag>,
) -> Vec<Line> {
    // While dragging, the markers stand in for the cursor.
    let rows = board(
        widgets,
        if drag.is_some() { None } else { selected },
        collapsed,
        width,
    );
    let index = |id: &str| widgets.iter().position(|w| w.id == id);
    let field = width.max(20).saturating_sub(7);
    let mut out = Vec::with_capacity(rows.len() + widgets.len());
    for (i, row) in rows.iter().enumerate() {
        let mut line = Line {
            text: row.text.clone(),
            spot: Spot::Hit(row.hit),
            close_col: row.close_col,
            input: false,
        };
        match (mode, row.hit) {
            (Mode::Edit { id, item, input }, Hit::Item(wi, ii))
                if index(id) == Some(wi) && *item == ii =>
            {
                line.text = format!(
                    "{} {} {}",
                    ui::accent("❯"),
                    ui::yellow("✎"),
                    input.show(field)
                );
                line.input = true;
            }
            (Mode::Rename { id, input }, Hit::Title(wi)) if index(id) == Some(wi) => {
                line.text = format!(
                    "{} {} {}",
                    ui::accent("▍"),
                    ui::yellow("✎"),
                    input.show(field)
                );
                line.close_col = None;
                line.input = true;
            }
            (Mode::Confirm { id, .. }, Hit::Title(wi)) if index(id) == Some(wi) => {
                line.text = format!(
                    "{} {}",
                    ui::red("▍"),
                    line.text.split_once(' ').map_or("", |(_, rest)| rest)
                );
            }
            _ => {}
        }
        if let (Some(d), Hit::Item(wi, ii)) = (drag, row.hit)
            && wi == d.wi
            && let Some(rest) = line.text.strip_prefix(' ')
        {
            if ii == d.from {
                line.text = format!("{}{rest}", ui::dim("↕"));
            } else if let Some(over) = d.over.filter(|&o| o == ii) {
                let mark = if over < d.from { "▲" } else { "▼" };
                line.text = format!("{}{rest}", ui::accent(mark));
            }
        }
        out.push(line);
        // The last row of an open todo list: its add row goes under it.
        let wi = widget_of(row.hit);
        let ends = wi.is_some() && rows.get(i + 1).and_then(|r| widget_of(r.hit)) != wi;
        if let Some(wi) = wi.filter(|_| ends)
            && widgets[wi].kind == Kind::Todo
            && !collapsed.contains(&widgets[wi].id)
        {
            let (text, input) = match mode {
                Mode::Add { id, input } if index(id) == Some(wi) => {
                    (format!("  {} {}", ui::accent("+"), input.show(field)), true)
                }
                _ => (format!("  {}", ui::dim("+ add item")), false),
            };
            out.push(Line {
                text,
                spot: Spot::Add(wi),
                close_col: None,
                input,
            });
        }
    }
    if let Mode::New { input } = mode {
        out.push(Line {
            text: String::new(),
            spot: Spot::Hit(Hit::None),
            close_col: None,
            input: false,
        });
        out.push(Line {
            text: format!(
                "{} {} {}",
                ui::accent("▍"),
                ui::bold("new list:"),
                input.show(field.saturating_sub(10))
            ),
            spot: Spot::Hit(Hit::None),
            close_col: None,
            input: true,
        });
    }
    out
}

/// What a left press does.
#[derive(Debug, PartialEq, Eq)]
enum Click {
    None,
    /// Pressed on item `.1` of widget `.0`: a click (cycle status) or the start of a drag.
    Press(usize, usize),
    /// Collapse or expand widget `.0`.
    Toggle(usize),
    /// Remove widget `.0` (the ✕ on its title row).
    Remove(usize),
    /// The "+ add item" row of widget `.0`.
    Add(usize),
}

/// The line under screen row `row`, if it is inside the `body` rows shown.
fn line_at(lines: &[Line], scroll: usize, body: usize, row: usize) -> Option<&Line> {
    if row >= body {
        None
    } else {
        lines.get(scroll + row)
    }
}

fn click(lines: &[Line], scroll: usize, body: usize, col: usize, row: usize) -> Click {
    let Some(l) = line_at(lines, scroll, body, row) else {
        return Click::None;
    };
    match l.spot {
        Spot::Add(wi) => Click::Add(wi),
        Spot::Hit(Hit::None) => Click::None,
        Spot::Hit(Hit::Item(wi, ii)) => Click::Press(wi, ii),
        // The ✕ and the column before it count, since it is a one-cell target.
        Spot::Hit(Hit::Title(wi)) if l.close_col.is_some_and(|c| col + 1 >= c) => Click::Remove(wi),
        Spot::Hit(Hit::Title(wi)) => Click::Toggle(wi),
    }
}

/// The item under the pointer, for the hover highlight.
fn hover(lines: &[Line], scroll: usize, body: usize, row: usize) -> Option<(usize, usize)> {
    match line_at(lines, scroll, body, row)?.spot {
        Spot::Hit(Hit::Item(wi, ii)) => Some((wi, ii)),
        _ => None,
    }
}

/// Where an item of widget `wi` (with `len` items) dragged to screen row `row` would land: the item
/// under the pointer, the top over the title, the bottom over the add row. Other widgets: nowhere.
fn drop_index(
    lines: &[Line],
    scroll: usize,
    body: usize,
    row: usize,
    wi: usize,
    len: usize,
) -> Option<usize> {
    match line_at(lines, scroll, body, row)?.spot {
        Spot::Hit(Hit::Item(w, ii)) if w == wi => Some(ii),
        Spot::Hit(Hit::Title(w)) if w == wi && len > 0 => Some(0),
        Spot::Add(w) if w == wi => len.checked_sub(1),
        _ => None,
    }
}

/// `scroll` moved the least that shows screen row `row` in a view of `body` rows.
fn follow(scroll: usize, row: usize, body: usize) -> usize {
    if row < scroll {
        row
    } else if row >= scroll + body {
        row + 1 - body
    } else {
        scroll
    }
}

fn clamp_scroll(scroll: usize, len: usize, body: usize) -> usize {
    scroll.min(len.saturating_sub(body))
}

/// Restores the terminal however the viewer ends, including a panic.
struct Screen;

impl Screen {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        // Built before the guard exists, so undo by hand if the escape codes cannot be written.
        if let Err(e) = execute!(
            stdout(),
            terminal::EnterAlternateScreen,
            EnableMouseCapture,
            cursor::Hide
        ) {
            let _ = execute!(
                stdout(),
                DisableMouseCapture,
                terminal::LeaveAlternateScreen
            );
            let _ = terminal::disable_raw_mode();
            return Err(e.into());
        }
        Ok(Self)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(
            stdout(),
            DisableMouseCapture,
            cursor::Show,
            terminal::LeaveAlternateScreen
        );
        let _ = terminal::disable_raw_mode();
    }
}

fn body_height(height: usize) -> usize {
    height.saturating_sub(2).max(1)
}

/// The key hints for what the viewer is doing.
fn hints(mode: &Mode, drag: Option<Drag>) -> String {
    let edit = "←→ cursor · Backspace delete · ^U clear";
    match mode {
        _ if drag.is_some() => "release on a row to drop it there · release elsewhere to cancel".into(),
        Mode::Normal => "↑↓ select · space cycle · a add · e edit · d delete · J/K move · r rename · n new list · \
                         C clear done · x remove list · c fold · q quit"
            .into(),
        Mode::Add { .. } => format!("Enter add (stays open) · Esc close · {edit}"),
        Mode::Edit { .. } | Mode::Rename { .. } => format!("Enter save · Esc cancel · {edit}"),
        Mode::New { .. } => format!("Enter create · Esc cancel · {edit}"),
        Mode::Confirm { title, .. } => format!("remove the whole list “{title}”? y yes · any other key no"),
    }
}

/// The frame as lines: `lines` from `scroll`, padded to the body, then the two footer lines.
fn frame(
    lines: &[Line],
    scroll: usize,
    width: usize,
    height: usize,
    hint: &str,
    info: &str,
) -> Vec<String> {
    let body = body_height(height);
    let start = clamp_scroll(scroll, lines.len(), body);
    let mut out: Vec<String> = lines
        .iter()
        .skip(start)
        .take(body)
        .map(|l| l.text.clone())
        .collect();
    out.resize(body, String::new());
    out.push(format!("\x1b[2m{}\x1b[0m", hint_fit(hint, width)));
    out.push(format!("\x1b[2m{}\x1b[0m", hint_fit(info, width)));
    out
}

fn hint_fit(text: &str, width: usize) -> String {
    text.chars().take(width.max(1)).collect()
}

fn draw(out: &mut impl Write, lines: &[String]) -> Result<()> {
    queue!(out, cursor::MoveTo(0, 0), terminal::Clear(ClearType::All))?;
    for (i, line) in lines.iter().enumerate() {
        queue!(out, cursor::MoveTo(0, i as u16), Print(line))?;
    }
    out.flush()?;
    Ok(())
}

/// Two clicks on one item this close together edit it.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
const WHEEL: usize = 3;

/// The viewer between frames.
#[derive(Default)]
struct State {
    sel: usize,
    scroll: usize,
    collapsed: HashSet<String>,
    mode: Mode,
    drag: Option<Drag>,
    /// The outcome of the last edit, shown in the footer until the next key.
    note: Option<String>,
    /// The last click on an item, and its status before that click (undone by a double click).
    last_click: Option<(Instant, (usize, usize), Status)>,
    follow: bool,
}

impl State {
    /// Runs an edit; a failure (say, the widget vanished) is shown in the footer.
    fn apply(&mut self, store: &Store, input: serde_json::Value) -> bool {
        match store.apply(&input, "user") {
            Ok(_) => true,
            Err(e) => {
                self.note = Some(format!("{e:#}"));
                false
            }
        }
    }

    /// Enter pressed in a text field.
    fn submit(&mut self, store: &Store) {
        let mode = std::mem::take(&mut self.mode);
        self.mode = match mode {
            Mode::Add { id, input } => match input.text() {
                text if text.is_empty() => Mode::Normal,
                text if self.apply(store, json!({"action": "add", "id": id, "items": [text]})) => {
                    Mode::Add {
                        id,
                        input: Input::default(),
                    }
                }
                _ => Mode::Add { id, input },
            },
            Mode::Edit { id, item, input } => match input.text() {
                text if text.is_empty() => {
                    self.note = Some("an item needs text (d deletes it)".into());
                    Mode::Edit { id, item, input }
                }
                text if self.apply(
                    store,
                    json!({"action": "edit", "id": id, "item": item + 1, "text": text}),
                ) =>
                {
                    Mode::Normal
                }
                _ => Mode::Edit { id, item, input },
            },
            Mode::Rename { id, input } => match input.text() {
                text if text.is_empty() => Mode::Rename { id, input },
                text if self.apply(store, json!({"action": "update", "id": id, "title": text})) => {
                    Mode::Normal
                }
                _ => Mode::Rename { id, input },
            },
            Mode::New { input } => match input.text() {
                text if text.is_empty() => Mode::New { input },
                text if self.apply(
                    store,
                    json!({"action": "create", "kind": "todo", "title": text}),
                ) =>
                {
                    // Straight on to its first item.
                    Mode::Add {
                        id: widgets::slug(&text),
                        input: Input::default(),
                    }
                }
                _ => Mode::New { input },
            },
            other => other,
        };
    }

    /// Opens the add field under widget `wi`.
    fn open_add(&mut self, widgets: &[widgets::Widget], wi: usize) {
        self.collapsed.remove(&widgets[wi].id);
        self.mode = Mode::Add {
            id: widgets[wi].id.clone(),
            input: Input::default(),
        };
    }

    fn cycle(&mut self, store: &Store, widgets: &[widgets::Widget], wi: usize, ii: usize) {
        let w = &widgets[wi];
        if let Err(e) = store.set_status(&w.id, ii + 1, w.items[ii].status.cycle(), "user") {
            self.note = Some(format!("{e:#}"));
        }
    }

    /// Handles a key; true to quit.
    fn on_key(
        &mut self,
        store: &Store,
        widgets: &[widgets::Widget],
        spots: &[(usize, usize)],
        k: KeyEvent,
    ) -> bool {
        if let Mode::Confirm { id, .. } = &self.mode {
            let id = id.clone();
            self.mode = Mode::Normal;
            if matches!(k.code, KeyCode::Char('y' | 'Y'))
                && self.apply(store, json!({"action": "remove", "id": id}))
            {
                self.note = Some(format!("removed `{id}`"));
            }
            return false;
        }
        if let Some(input) = self.mode.input() {
            self.note = None;
            match input.key(k) {
                Typed::Editing => {}
                Typed::Cancel => self.mode = Mode::Normal,
                Typed::Submit => self.submit(store),
            }
            return false;
        }
        self.note = None;
        let focus = |sel| focus_widget(widgets, spots, sel, &self.collapsed);
        match key(&mut self.sel, spots.len(), k) {
            Act::Quit => return true,
            Act::None => {}
            Act::Cycle => {
                let (wi, ii) = spots[self.sel];
                self.cycle(store, widgets, wi, ii);
            }
            Act::Fold => match spots.get(self.sel) {
                Some(&(wi, _)) => toggle(&mut self.collapsed, &widgets[wi].id),
                // Nothing selectable: bring every folded widget back.
                None => self.collapsed.clear(),
            },
            Act::Remove => {
                if let Some(wi) = focus(self.sel) {
                    let w = &widgets[wi];
                    self.mode = Mode::Confirm {
                        id: w.id.clone(),
                        title: w.title.clone(),
                    };
                }
            }
            Act::Add => match focus(self.sel) {
                Some(wi) => self.open_add(widgets, wi),
                None => self.note = Some("no todo list here; n makes one".into()),
            },
            Act::Edit => {
                let (wi, ii) = spots[self.sel];
                let w = &widgets[wi];
                self.mode = Mode::Edit {
                    id: w.id.clone(),
                    item: ii,
                    input: Input::new(&w.items[ii].text),
                };
            }
            Act::Rename => {
                if let Some(wi) = focus(self.sel) {
                    let w = &widgets[wi];
                    self.mode = Mode::Rename {
                        id: w.id.clone(),
                        input: Input::new(&w.title),
                    };
                }
            }
            Act::Delete => {
                let (wi, ii) = spots[self.sel];
                self.apply(
                    store,
                    json!({"action": "delete", "id": widgets[wi].id, "item": ii + 1}),
                );
            }
            Act::MoveUp | Act::MoveDown => {
                if let Some((wi, from, to, next)) = step(spots, self.sel, k_is_down(k)) {
                    let id = &widgets[wi].id;
                    if self.apply(
                        store,
                        json!({"action": "move", "id": id, "item": from + 1, "to": to + 1}),
                    ) {
                        self.sel = next;
                    }
                }
            }
            Act::New => {
                self.mode = Mode::New {
                    input: Input::default(),
                }
            }
            Act::ClearDone => {
                if let Some(wi) = focus(self.sel) {
                    let w = &widgets[wi];
                    match without_done(&w.items) {
                        Some(items) => {
                            self.apply(
                                store,
                                json!({"action": "update", "id": w.id, "items": items}),
                            );
                        }
                        None => self.note = Some(format!("nothing done in “{}”", w.title)),
                    }
                }
            }
        }
        false
    }

    /// Handles the mouse; true when the board needs a repaint.
    fn on_mouse(
        &mut self,
        store: &Store,
        widgets: &[widgets::Widget],
        spots: &[(usize, usize)],
        lines: &[Line],
        body: usize,
        m: event::MouseEvent,
    ) -> bool {
        let (col, row) = (usize::from(m.column), usize::from(m.row));
        let select = |state: &mut Self, at: (usize, usize)| {
            if let Some(p) = spots.iter().position(|&s| s == at) {
                state.sel = p;
            }
        };
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                // A press off the open field (or during a y/n) closes it unsaved.
                let on_field = line_at(lines, self.scroll, body, row).is_some_and(|l| l.input);
                if self.mode != Mode::Normal && !on_field {
                    self.mode = Mode::Normal;
                }
                self.note = None;
                match click(lines, self.scroll, body, col, row) {
                    Click::None => {}
                    Click::Press(wi, ii) if !on_field => {
                        select(self, (wi, ii));
                        self.drag = Some(Drag {
                            wi,
                            from: ii,
                            over: Some(ii),
                        });
                    }
                    Click::Press(..) => {}
                    Click::Toggle(wi) => toggle(&mut self.collapsed, &widgets[wi].id),
                    Click::Remove(wi) => {
                        let w = &widgets[wi];
                        self.mode = Mode::Confirm {
                            id: w.id.clone(),
                            title: w.title.clone(),
                        };
                    }
                    Click::Add(wi) if !on_field => self.open_add(widgets, wi),
                    Click::Add(_) => {}
                }
                true
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let Some(d) = self.drag else { return false };
                let over = drop_index(
                    lines,
                    self.scroll,
                    body,
                    row,
                    d.wi,
                    widgets[d.wi].items.len(),
                );
                self.drag = Some(Drag { over, ..d });
                over != d.over
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let Some(d) = self.drag.take() else {
                    return false;
                };
                if hover(lines, self.scroll, body, row) == Some((d.wi, d.from)) {
                    // A click: cycle, or on a second click edit (undoing the first click's cycle).
                    let now = Instant::now();
                    let item = &widgets[d.wi].items[d.from];
                    match self.last_click.take() {
                        Some((at, spot, before))
                            if spot == (d.wi, d.from) && now - at < DOUBLE_CLICK =>
                        {
                            let _ = store.set_status(&widgets[d.wi].id, d.from + 1, before, "user");
                            self.mode = Mode::Edit {
                                id: widgets[d.wi].id.clone(),
                                item: d.from,
                                input: Input::new(&item.text),
                            };
                        }
                        _ => {
                            self.last_click = Some((now, (d.wi, d.from), item.status));
                            self.cycle(store, widgets, d.wi, d.from);
                        }
                    }
                } else if let Some(to) = drop_index(
                    lines,
                    self.scroll,
                    body,
                    row,
                    d.wi,
                    widgets[d.wi].items.len(),
                )
                .filter(|&to| to != d.from)
                {
                    let id = &widgets[d.wi].id;
                    if self.apply(
                        store,
                        json!({"action": "move", "id": id, "item": d.from + 1, "to": to + 1}),
                    ) {
                        select(self, (d.wi, to));
                    }
                }
                self.follow = true;
                true
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let next = if m.kind == MouseEventKind::ScrollUp {
                    self.scroll.saturating_sub(WHEEL)
                } else {
                    self.scroll + WHEEL
                };
                let next = clamp_scroll(next, lines.len(), body);
                let moved = next != self.scroll;
                self.scroll = next;
                moved
            }
            // Motion arrives for every cell crossed; only a new target repaints.
            MouseEventKind::Moved => {
                let at = hover(lines, self.scroll, body, row)
                    .and_then(|t| spots.iter().position(|&s| s == t));
                match at.filter(|&p| p != self.sel) {
                    Some(p) => {
                        self.sel = p;
                        true
                    }
                    None => false,
                }
            }
            _ => false,
        }
    }

    fn lines(
        &self,
        widgets: &[widgets::Widget],
        spots: &[(usize, usize)],
        width: usize,
    ) -> Vec<Line> {
        lines(
            widgets,
            spots.get(self.sel).copied(),
            &self.collapsed,
            width,
            &self.mode,
            self.drag,
        )
    }
}

fn k_is_down(k: KeyEvent) -> bool {
    matches!(k.code, KeyCode::Down | KeyCode::Char('J'))
}

fn watch(store: &Store) -> Result<()> {
    let _screen = Screen::enter()?;
    let mut out = stdout();
    let mut st = State::default();
    let mut stamp = None;
    let mut dirty = true;
    loop {
        let (w, h) = terminal::size().unwrap_or((80, 24));
        let (width, body) = (usize::from(w), body_height(usize::from(h)));
        let now = store.stamp();
        if stamp != Some(now) || dirty {
            stamp = Some(now);
            dirty = false;
            let widgets = store.list();
            st.collapsed
                .retain(|id| widgets.iter().any(|x| &x.id == id));
            let spots = targets(&widgets, &st.collapsed);
            st.sel = st.sel.min(spots.len().saturating_sub(1));
            let lines = st.lines(&widgets, &spots, width);
            if std::mem::take(&mut st.follow) {
                let at = lines.iter().position(|l| l.input).or_else(|| {
                    let &(wi, ii) = spots.get(st.sel)?;
                    lines
                        .iter()
                        .position(|l| l.spot == Spot::Hit(Hit::Item(wi, ii)))
                });
                if let Some(at) = at {
                    st.scroll = follow(st.scroll, at, body);
                }
            }
            st.scroll = clamp_scroll(st.scroll, lines.len(), body);
            let info = st.note.clone().map_or_else(
                || format!("click ○ cycle · double-click edit · drag reorder · {} · agent sees your changes", store.dir().display()),
                |n| format!("» {n}"),
            );
            draw(
                &mut out,
                &frame(
                    &lines,
                    st.scroll,
                    width,
                    usize::from(h),
                    &hints(&st.mode, st.drag),
                    &info,
                ),
            )?;
        }
        if !event::poll(Duration::from_millis(200))? {
            continue;
        }
        let ev = event::read()?;
        let widgets = store.list();
        let spots = targets(&widgets, &st.collapsed);
        match ev {
            Event::Resize(..) => dirty = true,
            Event::Key(k) if k.kind != KeyEventKind::Release => {
                dirty = true;
                st.follow = true;
                if st.on_key(store, &widgets, &spots, k) {
                    return Ok(());
                }
            }
            Event::Mouse(m) => {
                // Hits do not depend on the highlight, so the lines can be built without it.
                let lines = lines(&widgets, None, &st.collapsed, width, &st.mode, st.drag);
                dirty |= st.on_mouse(store, &widgets, &spots, &lines, body, m);
            }
            _ => {}
        }
    }
}

fn toggle(collapsed: &mut HashSet<String>, id: &str) {
    if !collapsed.remove(id) {
        collapsed.insert(id.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_owned).collect()
    }

    fn k(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn strip(s: &str) -> String {
        let mut out = String::new();
        let mut esc = false;
        for c in s.chars() {
            match (esc, c) {
                (false, '\x1b') => esc = true,
                (true, 'm') => esc = false,
                (false, c) => out.push(c),
                _ => {}
            }
        }
        out
    }

    #[test]
    fn parses_commands_and_flags() {
        assert_eq!(parse(&[]).unwrap().0, Cmd::Watch);
        let (cmd, flags) = parse(&args("watch --dir /tmp/x")).unwrap();
        assert_eq!((cmd, flags.dir), (Cmd::Watch, Some("/tmp/x".into())));
        assert_eq!(
            parse(&args("list --json")).unwrap().0,
            Cmd::List { json: true }
        );
        assert_eq!(
            parse(&args("set t 2 done")).unwrap().0,
            Cmd::Set {
                id: "t".into(),
                n: 2,
                status: Status::Done
            }
        );
        assert_eq!(
            parse(&args("add t write the docs")).unwrap().0,
            Cmd::Add {
                id: "t".into(),
                text: "write the docs".into()
            }
        );
        assert_eq!(
            parse(&args("create todo Plan a b")).unwrap().0,
            Cmd::Create {
                kind: "todo".into(),
                title: "Plan".into(),
                items: vec!["a".into(), "b".into()]
            }
        );
        assert_eq!(parse(&args("rm all")).unwrap().0, Cmd::Rm("all".into()));
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse(&args("set t x done")).is_err());
        assert!(parse(&args("set t 1 maybe")).is_err());
        assert!(parse(&args("set t 1")).is_err());
        assert!(parse(&args("add t")).is_err());
        assert!(parse(&args("bogus")).is_err());
        assert!(parse(&args("--dir")).is_err());
    }

    #[test]
    fn keys_move_and_clamp() {
        let mut sel = 0;
        assert_eq!(key(&mut sel, 3, k(KeyCode::Up)), Act::None);
        assert_eq!(sel, 0);
        key(&mut sel, 3, k(KeyCode::Char('j')));
        key(&mut sel, 3, k(KeyCode::Down));
        key(&mut sel, 3, k(KeyCode::Down));
        assert_eq!(sel, 2);
        key(&mut sel, 3, k(KeyCode::Char('k')));
        assert_eq!(sel, 1);
        // The list shrank under the cursor.
        sel = 9;
        assert_eq!(key(&mut sel, 2, k(KeyCode::Char(' '))), Act::Cycle);
        assert_eq!(sel, 1);
    }

    #[test]
    fn keys_act_and_quit() {
        let mut sel = 0;
        assert_eq!(key(&mut sel, 1, k(KeyCode::Enter)), Act::Cycle);
        assert_eq!(key(&mut sel, 1, k(KeyCode::Char('x'))), Act::Remove);
        // `x` may still remove an empty list; item keys need an item.
        assert_eq!(key(&mut sel, 0, k(KeyCode::Char('x'))), Act::Remove);
        assert_eq!(key(&mut sel, 0, k(KeyCode::Enter)), Act::None);
        assert_eq!(key(&mut sel, 1, k(KeyCode::Esc)), Act::Quit);
        assert_eq!(key(&mut sel, 1, k(KeyCode::Char('q'))), Act::Quit);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(key(&mut sel, 1, ctrl_c), Act::Quit);
    }

    #[test]
    fn keys_edit_and_reorder() {
        let mut sel = 1;
        let alt = |c| KeyEvent::new(c, KeyModifiers::ALT);
        let shift = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::SHIFT);
        assert_eq!(key(&mut sel, 3, k(KeyCode::Char('a'))), Act::Add);
        assert_eq!(key(&mut sel, 0, k(KeyCode::Char('a'))), Act::Add);
        assert_eq!(key(&mut sel, 3, k(KeyCode::Char('e'))), Act::Edit);
        assert_eq!(key(&mut sel, 0, k(KeyCode::Char('e'))), Act::None);
        assert_eq!(key(&mut sel, 3, k(KeyCode::Char('d'))), Act::Delete);
        assert_eq!(key(&mut sel, 3, k(KeyCode::Delete)), Act::Delete);
        assert_eq!(key(&mut sel, 0, k(KeyCode::Char('d'))), Act::None);
        sel = 1;
        assert_eq!(key(&mut sel, 3, shift('J')), Act::MoveDown);
        assert_eq!(key(&mut sel, 3, shift('K')), Act::MoveUp);
        assert_eq!(key(&mut sel, 3, alt(KeyCode::Down)), Act::MoveDown);
        assert_eq!(key(&mut sel, 3, alt(KeyCode::Up)), Act::MoveUp);
        // Moving does not move the cursor by itself.
        assert_eq!(sel, 1);
        assert_eq!(key(&mut sel, 3, k(KeyCode::Char('r'))), Act::Rename);
        assert_eq!(key(&mut sel, 3, k(KeyCode::Char('n'))), Act::New);
        assert_eq!(key(&mut sel, 3, shift('C')), Act::ClearDone);
        assert_eq!(key(&mut sel, 3, k(KeyCode::Char('c'))), Act::Fold);
    }

    #[test]
    fn steps_stay_inside_a_list() {
        let spots = [(0, 0), (0, 1), (2, 0)];
        assert_eq!(step(&spots, 0, true), Some((0, 0, 1, 1)));
        assert_eq!(step(&spots, 1, false), Some((0, 1, 0, 0)));
        assert_eq!(step(&spots, 0, false), None);
        assert_eq!(step(&spots, 1, true), None);
        assert_eq!(step(&spots, 2, true), None);
        assert_eq!(step(&[], 0, true), None);
    }

    #[test]
    fn clearing_done_keeps_status_marks() {
        let items: Vec<_> = ["[x] a", "[~] b", "c"]
            .iter()
            .map(|i| widgets::Item::parse(i))
            .collect();
        assert_eq!(
            without_done(&items),
            Some(vec!["[~] b".to_owned(), "[ ] c".to_owned()])
        );
        assert_eq!(without_done(&items[1..]), None);
        let kept = without_done(&items).unwrap();
        assert_eq!(widgets::Item::parse(&kept[0]).status, Status::Doing);
    }

    #[test]
    fn text_input_edits() {
        let mut i = Input::new("ab");
        assert_eq!(i.cur, 2);
        for c in [
            KeyCode::Left,
            KeyCode::Char('X'),
            KeyCode::Right,
            KeyCode::Char('Y'),
        ] {
            assert_eq!(i.key(k(c)), Typed::Editing);
        }
        assert_eq!(i.text(), "aXbY");
        i.key(k(KeyCode::Backspace));
        i.key(k(KeyCode::Home));
        i.key(k(KeyCode::Backspace));
        i.key(k(KeyCode::Delete));
        assert_eq!(i.text(), "Xb");
        i.key(k(KeyCode::End));
        i.key(k(KeyCode::Right));
        assert_eq!(i.cur, 2);
        i.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!((i.text(), i.cur), (String::new(), 0));
        // Ctrl chords are not typed.
        i.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert_eq!(i.text(), "");
        assert_eq!(i.key(k(KeyCode::Enter)), Typed::Submit);
        assert_eq!(i.key(k(KeyCode::Esc)), Typed::Cancel);
        assert_eq!(Input::new("  hi ").text(), "hi");
    }

    #[test]
    fn text_input_scrolls_to_the_cursor() {
        let i = Input::new("abcdefghij");
        assert_eq!(strip(&i.show(4)), "hij ");
        let mut j = i.clone();
        j.key(k(KeyCode::Home));
        assert_eq!(strip(&j.show(4)), "abcd");
        assert!(j.show(4).starts_with("\x1b[7ma"));
        assert_eq!(strip(&Input::new("ab").show(10)), "ab ");
    }

    fn todo(items: &[&str]) -> widgets::Widget {
        let mut w = widgets::Widget::new("t", Kind::Todo, "T");
        w.items = items.iter().map(|i| widgets::Item::parse(i)).collect();
        w
    }

    #[test]
    fn keys_fold() {
        let mut sel = 0;
        assert_eq!(key(&mut sel, 1, k(KeyCode::Char('c'))), Act::Fold);
        assert_eq!(key(&mut sel, 0, k(KeyCode::Char('c'))), Act::Fold);
    }

    #[test]
    fn focus_falls_back_to_a_todo_list() {
        let list = vec![widgets::Widget::new("n", Kind::Note, "N"), todo(&[])];
        let none = HashSet::new();
        assert_eq!(focus_widget(&list, &[], 0, &none), Some(1));
        assert_eq!(focus_widget(&list, &[(1, 0)], 0, &none), Some(1));
        assert_eq!(
            focus_widget(&list, &[], 0, &["t".to_owned()].into()),
            Some(1)
        );
        assert_eq!(focus_widget(&list[..1], &[], 0, &none), None);
    }

    #[test]
    fn targets_skip_non_todos_collapsed_and_frame_handles_empty() {
        let mut list = vec![
            widgets::Widget::new("n", Kind::Note, "N"),
            todo(&["a", "b"]),
        ];
        let none = HashSet::new();
        assert_eq!(targets(&list, &none), vec![(1, 0), (1, 1)]);
        assert!(targets(&list, &["t".to_owned()].into()).is_empty());
        let empty = frame(
            &lines(&[], None, &none, 60, &Mode::Normal, None),
            0,
            60,
            10,
            "h",
            "i",
        );
        assert_eq!(empty.len(), 10);
        assert!(empty.iter().any(|l| l.contains("no widgets yet")));
        // A tiny terminal shows a window of the rows.
        list[1].items = (0..9)
            .map(|i| widgets::Item::parse(&format!("i{i}")))
            .collect();
        let rows = lines(&list, Some((1, 8)), &none, 60, &Mode::Normal, None);
        let small = frame(&rows, 8, 60, 5, "h", "i");
        assert_eq!(small.len(), 5);
        assert!(small.iter().any(|l| l.contains('❯')));
    }

    #[test]
    fn add_rows_and_fields_keep_the_layout() {
        let list = [
            todo(&["a", "b"]),
            widgets::Widget::new("n", Kind::Note, "N"),
        ];
        let none = HashSet::new();
        let spots = |m: &Mode| {
            lines(&list, None, &none, 40, m, None)
                .iter()
                .map(|l| l.spot)
                .collect::<Vec<_>>()
        };
        let normal = spots(&Mode::Normal);
        assert_eq!(
            normal[..4],
            [
                Spot::Hit(Hit::Title(0)),
                Spot::Hit(Hit::Item(0, 0)),
                Spot::Hit(Hit::Item(0, 1)),
                Spot::Add(0)
            ]
        );
        assert_eq!(normal[4], Spot::Hit(Hit::Title(1)));
        assert!(!normal.contains(&Spot::Add(1)), "notes have no add row");
        let t = |s: &str| s.to_owned();
        for mode in [
            Mode::Add {
                id: t("t"),
                input: Input::new("new"),
            },
            Mode::Edit {
                id: t("t"),
                item: 1,
                input: Input::new("B"),
            },
            Mode::Rename {
                id: t("t"),
                input: Input::new("Title"),
            },
        ] {
            assert_eq!(spots(&mode), normal, "{mode:?}");
            let ls = lines(&list, None, &none, 40, &mode, None);
            let field: Vec<String> = ls
                .iter()
                .filter(|l| l.input)
                .map(|l| strip(&l.text))
                .collect();
            assert_eq!(field.len(), 1, "{mode:?}");
            assert!(
                field[0].contains(&mode.clone().input().unwrap().text()),
                "{field:?}"
            );
        }
        let new = lines(
            &list,
            None,
            &none,
            40,
            &Mode::New {
                input: Input::new("Plan"),
            },
            None,
        );
        assert!(strip(&new.last().unwrap().text).contains("new list: Plan"));
        // A folded list has no add row, an empty one does.
        assert!(
            !spots_of(&lines(
                &list,
                None,
                &["t".to_owned()].into(),
                40,
                &Mode::Normal,
                None
            ))
            .contains(&Spot::Add(0))
        );
        let empty = [todo(&[])];
        assert_eq!(
            spots_of(&lines(&empty, None, &none, 40, &Mode::Normal, None)),
            [Spot::Hit(Hit::Title(0)), Spot::Add(0)]
        );
    }

    fn spots_of(ls: &[Line]) -> Vec<Spot> {
        ls.iter().map(|l| l.spot).collect()
    }

    #[test]
    fn drag_marks_and_drop_targets() {
        let list = [todo(&["a", "b", "c"]), todo(&["z"])];
        let none = HashSet::new();
        let drag = Drag {
            wi: 0,
            from: 0,
            over: Some(2),
        };
        let ls = lines(&list, Some((0, 0)), &none, 40, &Mode::Normal, Some(drag));
        let text: Vec<String> = ls.iter().map(|l| strip(&l.text)).collect();
        assert!(text[1].starts_with('↕'), "{text:?}");
        assert!(text[3].starts_with('▼'), "{text:?}");
        assert!(!text.iter().any(|t| t.contains('❯')));
        let up = lines(
            &list,
            None,
            &none,
            40,
            &Mode::Normal,
            Some(Drag {
                wi: 0,
                from: 2,
                over: Some(0),
            }),
        );
        assert!(strip(&up[1].text).starts_with('▲'));
        // Rows: 0 title, 1-3 items, 4 add, 5 other title, 6 its item, 7 its add.
        let at = |row| drop_index(&ls, 0, 20, row, 0, 3);
        assert_eq!(
            (at(0), at(1), at(3), at(4)),
            (Some(0), Some(0), Some(2), Some(2))
        );
        assert_eq!((at(5), at(6), at(30)), (None, None, None));
        // Scrolled by two, screen row 0 is item 2 ("b").
        assert_eq!(drop_index(&ls, 2, 20, 0, 0, 3), Some(1));
    }

    #[test]
    fn clicks_map_through_scroll() {
        let w = [todo(&["a", "b", "c"])];
        let rows = lines(&w, None, &HashSet::new(), 40, &Mode::Normal, None);
        let close = rows[0].close_col.unwrap();
        // Row 0 is the title, rows 1..=3 the items, row 4 the add row.
        assert_eq!(click(&rows, 0, 10, 3, 0), Click::Toggle(0));
        assert_eq!(click(&rows, 0, 10, close, 0), Click::Remove(0));
        assert_eq!(click(&rows, 0, 10, close - 1, 0), Click::Remove(0));
        assert_eq!(click(&rows, 0, 10, close - 2, 0), Click::Toggle(0));
        assert_eq!(click(&rows, 0, 10, 5, 2), Click::Press(0, 1));
        assert_eq!(click(&rows, 0, 10, 5, 4), Click::Add(0));
        // Scrolled by one, screen row 0 is the first item.
        assert_eq!(click(&rows, 1, 10, 5, 0), Click::Press(0, 0));
        // Past the content, or in the footer.
        assert_eq!(click(&rows, 0, 10, 5, 7), Click::None);
        assert_eq!(click(&rows, 0, 2, 5, 3), Click::None);
        assert_eq!(hover(&rows, 0, 10, 3), Some((0, 2)));
        assert_eq!(hover(&rows, 0, 10, 0), None);
        assert_eq!(hover(&rows, 0, 10, 4), None);
    }

    #[test]
    fn footer_follows_the_mode() {
        assert!(hints(&Mode::Normal, None).contains("a add"));
        let add = hints(
            &Mode::Add {
                id: "t".into(),
                input: Input::default(),
            },
            None,
        );
        assert!(add.contains("Enter") && add.contains("Esc"), "{add}");
        assert!(
            hints(
                &Mode::Edit {
                    id: "t".into(),
                    item: 0,
                    input: Input::default()
                },
                None
            )
            .contains("Enter save")
        );
        assert!(
            hints(
                &Mode::Confirm {
                    id: "t".into(),
                    title: "Plan".into()
                },
                None
            )
            .contains("“Plan”? y")
        );
        assert!(
            hints(
                &Mode::Normal,
                Some(Drag {
                    wi: 0,
                    from: 0,
                    over: None
                })
            )
            .contains("release")
        );
    }

    #[test]
    fn viewer_edits_reach_the_store() {
        let store =
            Store::at(std::env::temp_dir().join(format!("ui-view-{}", uuid::Uuid::new_v4())));
        store
            .apply(
                &json!({"action": "create", "id": "t", "items": ["a", "[x] b", "c"]}),
                "agent",
            )
            .unwrap();
        let mut st = State::default();
        let press = |st: &mut State, code: KeyCode| {
            let w = store.list();
            let spots = targets(&w, &st.collapsed);
            st.on_key(&store, &w, &spots, k(code))
        };
        let texts = || {
            store
                .get("t")
                .unwrap()
                .items
                .iter()
                .map(|i| i.text.clone())
                .collect::<Vec<_>>()
        };
        // Add two items, then close the field.
        press(&mut st, KeyCode::Char('a'));
        for c in "d\ne\n\n".chars() {
            press(
                &mut st,
                if c == '\n' {
                    KeyCode::Enter
                } else {
                    KeyCode::Char(c)
                },
            );
        }
        assert_eq!(st.mode, Mode::Normal);
        assert_eq!(texts(), ["a", "b", "c", "d", "e"]);
        // Edit the first, move it down, delete the new second.
        press(&mut st, KeyCode::Char('e'));
        press(&mut st, KeyCode::Char('!'));
        press(&mut st, KeyCode::Enter);
        press(&mut st, KeyCode::Char('J'));
        assert_eq!(
            (texts(), st.sel),
            (
                vec!["b".into(), "a!".into(), "c".into(), "d".into(), "e".into()],
                1
            )
        );
        press(&mut st, KeyCode::Char('d'));
        assert_eq!(texts(), ["b", "c", "d", "e"]);
        // Clear done (b), rename, then remove after a y.
        press(&mut st, KeyCode::Char('C'));
        assert_eq!(texts(), ["c", "d", "e"]);
        press(&mut st, KeyCode::Char('r'));
        press(&mut st, KeyCode::Char('2'));
        press(&mut st, KeyCode::Enter);
        assert_eq!(store.get("t").unwrap().title, "t2");
        press(&mut st, KeyCode::Char('x'));
        press(&mut st, KeyCode::Char('n'));
        assert!(store.get("t").is_ok());
        press(&mut st, KeyCode::Char('x'));
        press(&mut st, KeyCode::Char('y'));
        assert!(store.list().is_empty());
        // A new list opens its add field.
        press(&mut st, KeyCode::Char('n'));
        for c in "Plan".chars() {
            press(&mut st, KeyCode::Char(c));
        }
        press(&mut st, KeyCode::Enter);
        assert_eq!(
            st.mode,
            Mode::Add {
                id: "plan".into(),
                input: Input::default()
            }
        );
    }

    #[test]
    fn scroll_follows_and_clamps() {
        assert_eq!(follow(0, 3, 5), 0);
        assert_eq!(follow(0, 9, 5), 5);
        assert_eq!(follow(6, 2, 5), 2);
        assert_eq!(clamp_scroll(50, 12, 5), 7);
        assert_eq!(clamp_scroll(3, 2, 5), 0);
    }
}
