//! Small live UI elements (a todo list, a note, a progress bar) the agent creates on the fly.
//!
//! The interface layer between the terminal and the harness is a folder of JSON files, one per widget,
//! scoped to the working folder. Everything that shows or changes a widget goes through [`Store`]:
//!
//! - the agent's `ui` tool (create, update, check off, remove),
//! - the panel pinned above the prompt (`term.rs`),
//! - a detached viewer in any other pane (`harness ui watch`), where the user can also edit.
//!
//! Because they share the files, a widget pulled out of the terminal is still the same widget, and the
//! agent sees the user's changes: [`digest`] is appended to its system prompt on every model step.
//! Sessions running in the same folder share the widgets too, which is what a swarm needs as a board.

use anyhow::{Context, Result, bail, ensure};
use hypo_core::{store::data_dir, ui};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// Widgets one folder may hold; the panel is for glanceable things.
const MAX_WIDGETS: usize = 8;
const MAX_ITEMS: usize = 60;
const MAX_TEXT: usize = 4_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// A checklist: `items` with a status each.
    Todo,
    /// Free text (markdown-ish lines) in `text`.
    Note,
    /// A bar: `value` from 0 to 1, with `text` as its label.
    Progress,
}

impl Kind {
    pub fn parse(name: &str) -> Result<Self> {
        match name {
            "todo" | "list" | "checklist" => Ok(Self::Todo),
            "note" | "text" => Ok(Self::Note),
            "progress" | "bar" => Ok(Self::Progress),
            other => bail!("unknown widget kind `{other}`; expected todo, note or progress"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Todo,
    Doing,
    Done,
}

impl Status {
    pub fn parse(name: &str) -> Result<Self> {
        match name {
            "todo" | "open" | "pending" | " " | "" => Ok(Self::Todo),
            "doing" | "active" | "in_progress" | "wip" | "~" => Ok(Self::Doing),
            "done" | "complete" | "completed" | "x" => Ok(Self::Done),
            other => bail!("unknown status `{other}`; expected todo, doing or done"),
        }
    }

    /// The next status when the user presses space on an item.
    pub fn cycle(self) -> Self {
        match self {
            Self::Todo => Self::Doing,
            Self::Doing => Self::Done,
            Self::Done => Self::Todo,
        }
    }

    fn mark(self) -> &'static str {
        match self {
            Self::Todo => "[ ]",
            Self::Doing => "[~]",
            Self::Done => "[x]",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub text: String,
    pub status: Status,
}

impl Item {
    /// `"[x] write tests"`, `"[~] run them"`, `"[ ] ship"`, or plain text for a todo.
    pub fn parse(line: &str) -> Self {
        let line = clean_line(line);
        let line = line.as_str();
        for (mark, status) in [
            ("[x]", Status::Done),
            ("[X]", Status::Done),
            ("[~]", Status::Doing),
            ("[ ]", Status::Todo),
        ] {
            if let Some(rest) = line.strip_prefix(mark) {
                return Self {
                    text: rest.trim().to_owned(),
                    status,
                };
            }
        }
        Self {
            text: line.to_owned(),
            status: Status::Todo,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Widget {
    pub id: String,
    pub kind: Kind,
    pub title: String,
    #[serde(default)]
    pub items: Vec<Item>,
    #[serde(default)]
    pub text: String,
    /// Progress, 0 to 1.
    #[serde(default)]
    pub value: f64,
    /// Bumped on every change, so viewers know to redraw.
    #[serde(default)]
    pub rev: u64,
    /// Milliseconds since the epoch; widgets show in creation order.
    #[serde(default)]
    pub created: u128,
    /// Who changed it last: `agent` or `user`.
    #[serde(default)]
    pub by: String,
}

impl Widget {
    pub fn new(id: &str, kind: Kind, title: &str) -> Self {
        Self {
            id: id.to_owned(),
            kind,
            title: title.to_owned(),
            items: Vec::new(),
            text: String::new(),
            value: 0.0,
            rev: 0,
            created: now_ms(),
            by: String::new(),
        }
    }

    /// Done items over all items, for a todo's header.
    pub fn counts(&self) -> (usize, usize) {
        let done = self
            .items
            .iter()
            .filter(|i| i.status == Status::Done)
            .count();
        (done, self.items.len())
    }
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

/// One line of text with control characters removed, so a widget can never carry a terminal escape.
pub fn clean_line(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Like [`clean_line`], but keeps line breaks and tabs (note text).
fn clean_text(text: &str) -> String {
    text.chars()
        .filter(|&c| c == '\n' || c == '\t' || !c.is_control())
        .collect()
}

/// Letters, digits and dashes only, so an id is always a safe file name.
pub fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_end_matches('-').chars().take(40).collect()
}

/// A folder of widgets. Cheap to create; every call reads or writes the disk.
#[derive(Clone, Debug)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// The widgets of the folder `cwd`. `HARNESS_WIDGETS` points at another store (for tests, or to
    /// attach a viewer to a session's folder from anywhere).
    pub fn for_folder(cwd: &Path) -> Self {
        if let Some(dir) = std::env::var_os("HARNESS_WIDGETS").filter(|d| !d.is_empty()) {
            return Self { dir: dir.into() };
        }
        let name = slug(
            &cwd.file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
        );
        // The path hash tells two folders with the same name apart.
        let hash = cwd
            .to_string_lossy()
            .bytes()
            .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
            });
        Self {
            dir: data_dir()
                .join("widgets")
                .join(format!("{name}-{hash:08x}")),
        }
    }

    pub fn at(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// All widgets, oldest first. Unreadable files are skipped: a half-written widget must not
    /// blank the panel.
    pub fn list(&self) -> Vec<Widget> {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut widgets: Vec<Widget> = entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| serde_json::from_slice(&fs::read(e.path()).ok()?).ok())
            .collect();
        widgets.sort_by(|a, b| (a.created, &a.id).cmp(&(b.created, &b.id)));
        widgets
    }

    pub fn get(&self, id: &str) -> Result<Widget> {
        let bytes = fs::read(self.file(id)).with_context(|| {
            let known: Vec<String> = self.list().into_iter().map(|w| w.id).collect();
            format!("no widget `{id}`; existing: [{}]", known.join(", "))
        })?;
        serde_json::from_slice(&bytes).with_context(|| format!("widget `{id}` is unreadable"))
    }

    /// Saves `widget` (bumping its revision) atomically, so a viewer never sees half a file.
    pub fn put(&self, widget: &mut Widget, by: &str) -> Result<()> {
        ensure!(!widget.id.is_empty(), "a widget needs an id");
        fs::create_dir_all(&self.dir)?;
        widget.rev += 1;
        widget.by = by.to_owned();
        let tmp = self
            .dir
            .join(format!(".{}.{}.tmp", widget.id, std::process::id()));
        fs::write(&tmp, serde_json::to_vec_pretty(widget)?)?;
        fs::rename(&tmp, self.file(&widget.id))?;
        Ok(())
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        fs::remove_file(self.file(id)).with_context(|| format!("no widget `{id}`"))
    }

    pub fn clear(&self) {
        for widget in self.list() {
            let _ = self.remove(&widget.id);
        }
    }

    /// Changes whenever any widget does: the newest file time and the count. Viewers poll this.
    pub fn stamp(&self) -> (Option<SystemTime>, usize) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return (None, 0);
        };
        entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .fold((None, 0), |(newest, n), e| {
                let time = e.metadata().and_then(|m| m.modified()).ok();
                (newest.max(time), n + 1)
            })
    }

    /// Sets item `index` (1-based) to `status`.
    pub fn set_status(&self, id: &str, index: usize, status: Status, by: &str) -> Result<Widget> {
        let mut widget = self.get(id)?;
        let count = widget.items.len();
        let item = index
            .checked_sub(1)
            .and_then(|i| widget.items.get_mut(i))
            .with_context(|| format!("`{id}` has {count} items; there is no item {index}"))?;
        item.status = status;
        self.put(&mut widget, by)?;
        Ok(widget)
    }

    /// What the agent's `ui` tool does. `input` is the tool call; the reply is for the model.
    pub fn apply(&self, input: &serde_json::Value, by: &str) -> Result<String> {
        let action = input["action"].as_str().context("missing `action`")?;
        let id = input["id"].as_str().map(slug).filter(|s| !s.is_empty());
        let text_of = |key: &str| input[key].as_str().map(str::to_owned);
        let items: Option<Vec<Item>> = input["items"].as_array().map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(Item::parse)
                .filter(|i| !i.text.is_empty())
                .collect()
        });
        match action {
            "list" | "read" => {
                let widgets = self.list();
                Ok(if widgets.is_empty() {
                    "no widgets".into()
                } else {
                    digest(&widgets)
                })
            }
            "create" => {
                let kind = Kind::parse(input["kind"].as_str().unwrap_or("todo"))?;
                let title = text_of("title").unwrap_or_default();
                let id = id
                    .or_else(|| Some(slug(&title)).filter(|s| !s.is_empty()))
                    .context("`create` needs a `title` or an `id`")?;
                ensure!(self.get(&id).is_err(), "widget `{id}` exists; use `update`");
                ensure!(
                    self.list().len() < MAX_WIDGETS,
                    "at most {MAX_WIDGETS} widgets; remove one first"
                );
                let title = clean_line(&title);
                let mut widget =
                    Widget::new(&id, kind, if title.is_empty() { &id } else { &title });
                fill(&mut widget, input, items)?;
                self.put(&mut widget, by)?;
                Ok(format!("created `{id}`\n{}", digest(&[widget])))
            }
            "update" | "add" | "set" | "edit" | "delete" | "move" => {
                let id = id.context("`id` is required")?;
                let mut widget = self.get(&id)?;
                let count = widget.items.len();
                // `item` is 1-based, as the agent and the user count.
                let index = |key: &str| -> Result<usize> {
                    let n = input[key]
                        .as_u64()
                        .with_context(|| format!("`{action}` needs `{key}` (from 1)"))?
                        as usize;
                    n.checked_sub(1)
                        .filter(|&i| i < count)
                        .with_context(|| format!("`{id}` has {count} items; there is no item {n}"))
                };
                match action {
                    "add" => {
                        let items = items.context("`add` needs `items`")?;
                        ensure!(
                            count + items.len() <= MAX_ITEMS,
                            "at most {MAX_ITEMS} items"
                        );
                        widget.items.extend(items);
                    }
                    "set" => {
                        let i = index("item")?;
                        widget.items[i].status = Status::parse(
                            input["status"].as_str().context("`set` needs `status`")?,
                        )?;
                        if let Some(text) = text_of("text")
                            .map(|t| clean_line(&t))
                            .filter(|t| !t.is_empty())
                        {
                            widget.items[i].text = text;
                        }
                    }
                    "edit" => {
                        let i = index("item")?;
                        let text = text_of("text")
                            .filter(|t| !clean_line(t).is_empty())
                            .context("`edit` needs `text`")?;
                        widget.items[i].text = clean_line(&text);
                    }
                    "delete" => {
                        let i = index("item")?;
                        widget.items.remove(i);
                    }
                    "move" => {
                        let from = index("item")?;
                        let to = index("to")?;
                        let item = widget.items.remove(from);
                        widget.items.insert(to, item);
                    }
                    _ => fill(&mut widget, input, items)?,
                }
                self.put(&mut widget, by)?;
                Ok(digest(&[widget]))
            }
            "remove" => {
                if input["id"].as_str() == Some("all") {
                    self.clear();
                    return Ok("removed all widgets".into());
                }
                let id = id.context("`id` is required")?;
                self.remove(&id)?;
                Ok(format!("removed `{id}`"))
            }
            other => bail!(
                "unknown action `{other}`; expected create, update, add, set, edit, delete, move, remove or list"
            ),
        }
    }
}

/// Applies the fields a `create` or `update` call carries.
fn fill(widget: &mut Widget, input: &serde_json::Value, items: Option<Vec<Item>>) -> Result<()> {
    if let Some(title) = input["title"]
        .as_str()
        .map(clean_line)
        .filter(|t| !t.is_empty())
    {
        widget.title = title;
    }
    if let Some(items) = items {
        ensure!(items.len() <= MAX_ITEMS, "at most {MAX_ITEMS} items");
        widget.items = items;
    }
    if let Some(text) = input["text"].as_str() {
        ensure!(text.len() <= MAX_TEXT, "`text` is over {MAX_TEXT} bytes");
        widget.text = clean_text(text);
    }
    if let Some(value) = input["value"].as_f64() {
        widget.value = value.clamp(0.0, 1.0);
    }
    Ok(())
}

/// The widgets as plain text, for the agent: tool results and the system prompt.
pub fn digest(widgets: &[Widget]) -> String {
    let mut out = String::new();
    for w in widgets {
        out.push_str(&format!("## {} (id `{}`, {:?}", w.title, w.id, w.kind).to_lowercase());
        out.push_str(&format!(
            ", last changed by {})\n",
            if w.by.is_empty() { "?" } else { &w.by }
        ));
        match w.kind {
            Kind::Todo => {
                for (i, item) in w.items.iter().enumerate() {
                    out.push_str(&format!(
                        "{}. {} {}\n",
                        i + 1,
                        item.status.mark(),
                        item.text
                    ));
                }
            }
            Kind::Note => {
                out.push_str(&w.text);
                out.push('\n');
            }
            Kind::Progress => {
                out.push_str(&format!("{:.0}% {}\n", w.value * 100.0, w.text));
            }
        }
    }
    out
}

/// The system-prompt section naming what is on screen, or nothing when nothing is.
pub fn context(widgets: &[Widget]) -> String {
    if widgets.is_empty() {
        return String::new();
    }
    format!(
        "\n\nThese widgets are on the user's screen right now (they may have changed them since you last looked). \
         Keep them current with the `ui` tool as you work:\n{}",
        digest(widgets)
    )
}

/// What a screen row of a rendered widget stands for, so a click can be mapped back to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    None,
    /// The title row of widget `.0`: click to collapse or expand it.
    Title(usize),
    /// Item `.1` of widget `.0`: click to cycle its status.
    Item(usize, usize),
}

/// One styled screen row. A title row ends in a `✕` at column `close_col` (click to remove the widget).
pub struct Row {
    pub text: String,
    pub hit: Hit,
    pub close_col: Option<usize>,
}

/// The widgets as screen rows, `width` columns at most. Widgets whose id is in `collapsed` show only
/// their title. `selected` marks `(widget index, item index)` for the viewer's keyboard cursor.
pub fn render_rows(
    widgets: &[Widget],
    width: usize,
    selected: Option<(usize, usize)>,
    collapsed: &std::collections::HashSet<String>,
) -> Vec<Row> {
    let width = width.max(20);
    let mut rows = Vec::new();
    for (wi, w) in widgets.iter().enumerate() {
        let meta = match w.kind {
            Kind::Todo => {
                let (done, total) = w.counts();
                format!("{done}/{total}")
            }
            Kind::Progress => format!("{:.0}%", w.value * 100.0),
            Kind::Note => String::new(),
        };
        let shut = collapsed.contains(&w.id);
        let title = ui::fit(&w.title, width.saturating_sub(meta.len() + 10));
        let used = 4 + ui::display_width(&title) + 2 + meta.len();
        let gap = width.saturating_sub(used + 1).max(1);
        rows.push(Row {
            text: format!(
                "{} {} {}  {}{}{}",
                ui::accent("▍"),
                ui::dim(if shut { "▸" } else { "▾" }),
                ui::bold(&title),
                ui::dim(&meta),
                " ".repeat(gap),
                ui::dim("✕"),
            ),
            hit: Hit::Title(wi),
            close_col: Some(used + gap),
        });
        if shut {
            continue;
        }
        let inner = width.saturating_sub(4);
        let body = |text: String, hit| Row {
            text,
            hit,
            close_col: None,
        };
        match w.kind {
            Kind::Todo => {
                for (ii, item) in w.items.iter().enumerate() {
                    let text = ui::fit(&item.text, inner.saturating_sub(4));
                    let (mark, shown) = match item.status {
                        Status::Done => (ui::green("✔"), ui::dim(&text)),
                        Status::Doing => (ui::yellow("◐"), ui::bold(&text)),
                        Status::Todo => (ui::dim("○"), text),
                    };
                    let cursor = if selected == Some((wi, ii)) {
                        ui::accent("❯")
                    } else {
                        " ".into()
                    };
                    rows.push(body(format!("{cursor} {mark} {shown}"), Hit::Item(wi, ii)));
                }
            }
            Kind::Note => {
                for line in w.text.lines().take(12) {
                    rows.push(body(format!("  {}", ui::fit(line, inner)), Hit::None));
                }
            }
            Kind::Progress => {
                let bar = inner.saturating_sub(2).clamp(8, 40);
                let filled = (w.value * bar as f64).round() as usize;
                rows.push(body(
                    format!(
                        "  {}{} {}",
                        ui::accent(&"█".repeat(filled)),
                        ui::dim(&"░".repeat(bar - filled)),
                        ui::fit(&w.text, inner.saturating_sub(bar + 2))
                    ),
                    Hit::None,
                ));
            }
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store() -> Store {
        let dir = std::env::temp_dir().join(format!("widgets-test-{}", uuid::Uuid::new_v4()));
        Store::at(dir)
    }

    #[test]
    fn create_set_and_read_back() {
        let s = store();
        s.apply(
            &json!({"action":"create","title":"Ship it","items":["write code","[~] test","[x] plan"]}),
            "agent",
        )
        .unwrap();
        let w = s.get("ship-it").unwrap();
        assert_eq!(w.items.len(), 3);
        assert_eq!(w.items[1].status, Status::Doing);
        s.apply(
            &json!({"action":"set","id":"ship-it","item":1,"status":"done"}),
            "agent",
        )
        .unwrap();
        assert_eq!(s.get("ship-it").unwrap().counts(), (2, 3));
        let text = s.apply(&json!({"action":"list"}), "agent").unwrap();
        assert!(text.contains("1. [x] write code"), "{text}");
        assert!(context(&s.list()).contains("ship-it"));
    }

    #[test]
    fn user_edit_is_seen_by_the_agent() {
        let s = store();
        s.apply(
            &json!({"action":"create","id":"t","items":["a","b"]}),
            "agent",
        )
        .unwrap();
        s.set_status("t", 2, Status::Done, "user").unwrap();
        let w = s.get("t").unwrap();
        assert_eq!(w.by, "user");
        assert!(digest(&[w]).contains("2. [x] b"));
    }

    #[test]
    fn errors_name_the_fix() {
        let s = store();
        assert!(
            s.apply(&json!({"action":"update","id":"nope"}), "agent")
                .is_err()
        );
        s.apply(&json!({"action":"create","id":"t","items":["a"]}), "agent")
            .unwrap();
        let e = s
            .apply(
                &json!({"action":"set","id":"t","item":9,"status":"done"}),
                "agent",
            )
            .unwrap_err();
        assert!(e.to_string().contains("1 items"), "{e}");
        assert!(
            s.apply(&json!({"action":"create","id":"t"}), "agent")
                .is_err()
        );
        assert!(
            s.apply(&json!({"action":"create","kind":"bogus","id":"x"}), "agent")
                .is_err()
        );
    }

    #[test]
    fn ids_are_safe_file_names() {
        assert_eq!(slug("../../etc/passwd"), "etc-passwd");
        assert_eq!(slug("Fix the Bug!"), "fix-the-bug");
    }

    #[test]
    fn progress_and_remove() {
        let s = store();
        s.apply(
            &json!({"action":"create","kind":"progress","id":"p","value":2.0,"text":"build"}),
            "agent",
        )
        .unwrap();
        assert_eq!(s.get("p").unwrap().value, 1.0);
        s.apply(&json!({"action":"remove","id":"all"}), "agent")
            .unwrap();
        assert!(s.list().is_empty());
    }

    #[test]
    fn render_fits_the_width() {
        let s = store();
        s.apply(&json!({"action":"create","id":"t","title":"A very long title indeed","items":["x".repeat(200)]}), "agent").unwrap();
        for row in render_rows(&s.list(), 40, Some((0, 0)), &Default::default()) {
            assert!(ui::display_width(&strip(&row.text)) <= 40, "{:?}", row.text);
        }
    }

    #[test]
    fn rows_map_back_to_widgets_and_collapse() {
        let s = store();
        s.apply(
            &json!({"action":"create","id":"t","items":["a","b"]}),
            "agent",
        )
        .unwrap();
        let w = s.list();
        let rows = render_rows(&w, 40, None, &Default::default());
        assert_eq!(
            rows.iter().map(|r| r.hit).collect::<Vec<_>>(),
            [Hit::Title(0), Hit::Item(0, 0), Hit::Item(0, 1)]
        );
        let close = rows[0].close_col.unwrap();
        assert!(
            close < 40 && strip(&rows[0].text).chars().nth(close) == Some('✕'),
            "{close} {:?}",
            strip(&rows[0].text)
        );
        let shut = render_rows(&w, 40, None, &["t".to_owned()].into());
        assert_eq!(shut.len(), 1);
    }

    #[test]
    fn edit_delete_and_move_items() {
        let s = store();
        s.apply(
            &json!({"action":"create","id":"t","items":["a","b","[x] c"]}),
            "agent",
        )
        .unwrap();
        s.apply(
            &json!({"action":"edit","id":"t","item":1,"text":" A "}),
            "user",
        )
        .unwrap();
        s.apply(&json!({"action":"move","id":"t","item":3,"to":1}), "user")
            .unwrap();
        let texts = |s: &Store| {
            s.get("t")
                .unwrap()
                .items
                .iter()
                .map(|i| i.text.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(texts(&s), ["c", "A", "b"]);
        assert_eq!(s.get("t").unwrap().items[0].status, Status::Done);
        s.apply(&json!({"action":"delete","id":"t","item":2}), "user")
            .unwrap();
        assert_eq!(texts(&s), ["c", "b"]);
        assert!(
            s.apply(&json!({"action":"move","id":"t","item":1,"to":5}), "user")
                .is_err()
        );
        assert!(
            s.apply(
                &json!({"action":"edit","id":"t","item":1,"text":"  "}),
                "user"
            )
            .is_err()
        );
    }

    #[test]
    fn control_characters_never_reach_a_widget() {
        let s = store();
        s.apply(&json!({"action":"create","id":"t","title":"T\u{1b}]0;x\u{7}","items":["a\u{1b}[201~b"],}), "user").unwrap();
        s.apply(
            &json!({"action":"edit","id":"t","item":1,"text":"c\u{1b}[2Jd"}),
            "user",
        )
        .unwrap();
        let w = s.get("t").unwrap();
        assert!(
            !w.title.contains('\u{1b}') && !w.items[0].text.contains('\u{1b}'),
            "{w:?}"
        );
        assert_eq!(w.items[0].text, "c[2Jd");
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
}
