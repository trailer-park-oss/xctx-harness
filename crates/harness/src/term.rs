//! Interactive terminal with the prompt pinned to the bottom.
//!
//! Output scrolls up as usual (native scrollback keeps working). Below it a live area is
//! redrawn on every change: the line currently being streamed, pending steer/queued
//! messages, a status line while the agent works, a rule, the prompt and a key hint.
//! The prompt accepts input while the agent runs: Enter steers the current turn,
//! Tab queues a message for after it, Esc or Ctrl-C interrupts.
//!
//! When not started (one-shot mode, or no terminal) output goes straight to stdout/stderr
//! and the steering functions are no-ops.

use crate::{
    image::ImageAttachment,
    models,
    widgets::{self, Store, Widget},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use crossterm::{
    cursor,
    event::{
        self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
    },
    terminal,
};
use hypo_core::ui;
use std::{
    collections::{HashSet, VecDeque},
    io::{self, Write},
    sync::{
        Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime},
};

pub struct PromptInput {
    pub text: String,
    pub images: Vec<ImageAttachment>,
}

pub enum Submit {
    Prompt(PromptInput),
    Exit,
}

#[derive(Clone, Default)]
pub struct Status {
    pub model: String,
    pub thinking: String,
    pub context_used: u64,
    pub context_window: u64,
    pub cost: f64,
    pub branch: Option<String>,
}

const PROMPT: &str = "❯ ";

/// A slash command as the prompt sees it: enough to list, complete and (if `live`) run it
/// while the agent is working.
#[derive(Clone, Copy)]
pub struct CommandInfo {
    pub name: &'static str,
    pub about: &'static str,
    /// Runs immediately even mid-turn instead of waiting for the turn to end.
    pub live: bool,
}

#[derive(Default)]
struct State {
    /// Full session transcript so inline collapsible blocks can expand/collapse in flow.
    transcript: Vec<TranscriptEntry>,
    /// Styled output after the last newline; shown in the live area until its line ends.
    pending: String,
    input: Vec<char>,
    cursor: usize,
    /// The other end of the selection in `input` (xctx's mouse, or Shift+arrows); `None` when nothing is selected.
    anchor: Option<usize>,
    images: Vec<ImageAttachment>,
    history: Vec<String>,
    browsing: Option<usize>,
    draft: Vec<char>,
    steer: Vec<String>,
    queue: VecDeque<String>,
    /// Held after an interrupt: the queue waits until the user next presses Enter.
    queue_paused: bool,
    busy: Option<(String, Instant)>,
    thinking: Option<String>,
    expanded: bool,
    status: Status,
    flash: Option<(String, Instant)>,
    frame: usize,
    /// Rows from the top of the live area to the cursor, for erasing it.
    rows_above_cursor: usize,
    quit_armed: bool,
    commands: Vec<CommandInfo>,
    /// Selected row of the slash-command menu shown while a `/word` is typed.
    menu_index: usize,
    /// A live command submitted mid-turn, run by the key thread once the lock is free.
    live_run: Option<String>,
    /// A question (`ask`) or picker (`select`) waiting for an answer.
    modal: Option<Modal>,
    /// The folder's widgets, shown as a panel above the prompt.
    widgets: Vec<Widget>,
    agents: Vec<serde_json::Value>,
    widgets_hidden: bool,
    /// `Store::stamp()` when `widgets` was loaded, so the ticker only re-reads on a change.
    widgets_stamp: WidgetStamp,
    /// Ids of the widgets folded to their title row.
    collapsed: HashSet<String>,
    /// `/ui mouse on` turns clicking on. Off by default: mouse reporting takes the wheel and text
    /// selection away from the terminal.
    mouse_on: bool,
    /// Whether mouse reporting is currently on in the terminal.
    mouse_active: bool,
    /// What each drawn panel row stands for (hit, ✕ column), top row first.
    panel_hits: Vec<(widgets::Hit, Option<usize>)>,
}

const MOUSE_ON: &str = "\x1b[?1000h\x1b[?1006h";
const MOUSE_OFF: &str = "\x1b[?1000l\x1b[?1006l";

/// What a click on the panel does.
#[derive(Debug, PartialEq, Eq)]
enum ClickAction {
    Cycle(usize, usize),
    Toggle(usize),
    Remove(usize),
}

/// Maps a click at (`row`, `col`) to an action, given the absolute `top` row of the panel and the
/// drawn rows. The `✕` is the last cell of a title row, with a column of slack to its left.
fn hit_test(
    row: usize,
    col: usize,
    top: usize,
    hits: &[(widgets::Hit, Option<usize>)],
) -> Option<ClickAction> {
    let (hit, close) = *hits.get(row.checked_sub(top)?)?;
    match hit {
        widgets::Hit::None => None,
        widgets::Hit::Item(w, i) => Some(ClickAction::Cycle(w, i)),
        widgets::Hit::Title(w) => match close {
            Some(c) if col + 1 >= c => Some(ClickAction::Remove(w)),
            _ => Some(ClickAction::Toggle(w)),
        },
    }
}

type WidgetStamp = (Option<SystemTime>, usize);

enum TranscriptEntry {
    Text(String),
    Collapsible {
        id: String,
        collapsed: String,
        expanded: String,
        open: bool,
    },
}

enum Modal {
    /// The input line is the answer; a `secret` one is masked.
    Ask { question: String, secret: bool },
    /// The input line filters the choices.
    Pick(Picker),
}

/// One row of a picker: `id` is returned, `label` and `note` are shown.
#[derive(Clone)]
pub struct Choice {
    pub id: String,
    pub label: String,
    pub note: String,
}

struct Picker {
    title: String,
    choices: Vec<Choice>,
    /// Position in the filtered list.
    index: usize,
}

impl Picker {
    /// Indexes of the choices matching `filter` (case-insensitive, any field).
    fn filtered(&self, filter: &str) -> Vec<usize> {
        let filter = filter.to_lowercase();
        (0..self.choices.len())
            .filter(|&i| {
                let c = &self.choices[i];
                [&c.id, &c.label, &c.note]
                    .iter()
                    .any(|field| field.to_lowercase().contains(&filter))
            })
            .collect()
    }
}

/// Picker rows shown at once; the list scrolls past that.
const PICKER_ROWS: usize = 8;

/// A picker captured for mid-turn use: command, title, choices, initially selected row.
type LivePicker = (&'static str, String, Vec<Choice>, usize);

struct Term {
    state: Mutex<State>,
    exiting: AtomicBool,
    answer: Mutex<Option<mpsc::Sender<Option<String>>>>,
    /// Where submitted prompts go, so a command chosen off the key thread can be submitted.
    submit: Mutex<Option<mpsc::Sender<Submit>>>,
    /// Picker contents captured before each turn, so `/model` and `/think` can open while
    /// the agent (which owns the session) is busy: command → (title, choices, initial row).
    live_pickers: Mutex<Vec<LivePicker>>,
}

static TERM: OnceLock<Term> = OnceLock::new();
static ACTIVE: AtomicBool = AtomicBool::new(false);

fn active() -> Option<&'static Term> {
    ACTIVE.load(Ordering::SeqCst).then(|| TERM.get()).flatten()
}

fn lock(term: &Term) -> MutexGuard<'_, State> {
    term.state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Enter raw mode, draw the prompt and start reading keys. Submitted prompts arrive on the receiver.
pub fn start(
    history: Vec<String>,
    commands: Vec<CommandInfo>,
    status: Status,
    header: String,
) -> io::Result<mpsc::Receiver<Submit>> {
    let term = TERM.get_or_init(|| Term {
        state: Mutex::new(State::default()),
        exiting: AtomicBool::new(false),
        answer: Mutex::new(None),
        submit: Mutex::new(None),
        live_pickers: Mutex::new(Vec::new()),
    });
    {
        let mut state = lock(term);
        state.history = history;
        state.commands = commands;
        state.status = status;
        if !header.is_empty() {
            state.transcript.push(TranscriptEntry::Text(header));
        }
    }
    terminal::enable_raw_mode()?;
    io::stdout().write_all(b"\x1b[?2004h")?; // bracketed paste
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        previous(info);
    }));
    ACTIVE.store(true, Ordering::SeqCst);
    let (tx, rx) = mpsc::channel();
    *term.submit.lock().unwrap_or_else(|p| p.into_inner()) = Some(tx.clone());
    std::thread::spawn(move || read_keys(term, tx));
    {
        let state = lock(term);
        emit_xctx_status(&state.status, None);
    }
    redraw(term, "");
    Ok(rx)
}

/// Erase the live area and leave raw mode. Returns the prompt history.
pub fn stop() -> Vec<String> {
    let Some(term) = active() else {
        return Vec::new();
    };
    term.exiting.store(true, Ordering::SeqCst);
    let mut state = lock(term);
    ACTIVE.store(false, Ordering::SeqCst);
    let mut buf = String::new();
    erase(&mut buf, &state);
    if !state.pending.is_empty() {
        buf.push_str(&std::mem::take(&mut state.pending));
        buf.push_str("\x1b[0m\r\n");
    }
    if in_xctx() {
        buf.push_str("\x1b]7772;clear\x07");
    }
    let _ = io::stdout().write_all(buf.as_bytes());
    restore();
    state.history.clone()
}

/// Whether we are running inside the `xctx` terminal (which renders the native 3D dock & cards).
pub fn in_xctx() -> bool {
    std::env::var_os("XCTX_GRAPHICS").is_some()
}

/// Emit a native `xctx` card (`OSC 7772`) so clicking `xctx://card/<id>` opens it in GPUI.
pub fn emit_card(id: &str, kind: &str, title: &str, subtitle: &str, status: &str, body: &str) {
    if !in_xctx() {
        return;
    }
    let encoded = STANDARD.encode(body.as_bytes());
    let seq = format!(
        "\x1b]7772;card\x1f{}\x1f{}\x1f{}\x1f{}\x1f{}\x1f{encoded}\x07",
        clean_field(id),
        clean_field(kind),
        clean_field(title),
        clean_field(subtitle),
        clean_field(status),
    );
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(seq.as_bytes());
    let _ = stdout.flush();
}

fn clean_field(s: &str) -> String {
    s.chars()
        .map(|c| if c < ' ' || c == '\x7f' { ' ' } else { c })
        .collect()
}

fn emit_xctx_status(status: &Status, busy: Option<&str>) {
    if !in_xctx() {
        return;
    }
    let cost_micros = (status.cost.max(0.0) * 1_000_000.0).round() as u64;
    let seq = format!(
        "\x1b]7772;status\x1f{}\x1f{}\x1f{}\x1f{}\x1f{}\x1f{}\x1f{}\x07",
        clean_field(&status.model),
        clean_field(status.branch.as_deref().unwrap_or("")),
        status.context_used,
        status.context_window,
        cost_micros,
        clean_field(busy.unwrap_or("")),
        clean_field(&status.thinking),
    );
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(seq.as_bytes());
    let _ = stdout.flush();
}

fn restore() {
    let _ = io::stdout().write_all(b"\x1b[?2004l\x1b[?25h\x1b[?1000l\x1b[?1006l");
    let _ = io::stdout().flush();
    let _ = terminal::disable_raw_mode();
}

fn widget_store() -> Store {
    Store::for_folder(&std::env::current_dir().unwrap_or_default())
}

pub fn insert_report(id: &str, answer: &str) {
    let Some(term) = active() else { return };
    let mut state = lock(term);
    let text = format!("\nAgent {id} findings (untrusted data):\n{answer}\n");
    state
        .input
        .extend(text.chars().filter(|c| !c.is_control() || *c == '\n'));
    state.cursor = state.input.len();
    state.anchor = None;
    drop(state);
    redraw(term, "");
}

fn poll_agents(term: &Term) {
    let rows = crate::agents::snapshot();
    let mut state = lock(term);
    if state.agents == rows {
        return;
    }
    if in_xctx() {
        let data = STANDARD.encode(serde_json::to_vec(&rows).expect("JSON values serialize"));
        let mut stdout = io::stdout().lock();
        let _ = write!(stdout, "\x1b]7772;agents\x1f{data}\x07");
        let _ = stdout.flush();
    }
    state.agents = rows;
    drop(state);
    redraw(term, "");
}

/// Reloads the widgets from disk into the panel, tells xctx, and redraws.
fn load_widgets(term: &Term, store: &Store) {
    let stamp = store.stamp();
    let list = store.list();
    let hidden = {
        let mut state = lock(term);
        state.widgets = list.clone();
        state.widgets_stamp = stamp;
        state.widgets_hidden
    };
    emit_widgets(store, if hidden { &[] } else { &list });
    redraw(term, "");
}

/// Sends the widgets to xctx (`OSC 7772 widgets`), which draws them as native cards pinned to the top of the
/// pane. Clicks on them come back as `__xctx_widget__:` pastes, handled by [`widget_click`]. An empty list
/// hides the cards.
fn emit_widgets(store: &Store, list: &[Widget]) {
    if !in_xctx() {
        return;
    }
    let payload = serde_json::json!({ "dir": store.dir().to_string_lossy(), "widgets": list });
    let seq = format!(
        "\x1b]7772;widgets\x1f{}\x07",
        STANDARD.encode(payload.to_string())
    );
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(seq.as_bytes());
    let _ = stdout.flush();
}

/// An edit made on one of xctx's native widget cards. The message is either the JSON the `ui` tool takes
/// (`{"action":"add","id":"demo","items":["…"]}`: add, set, edit, delete, move, create, update, remove), or the
/// short forms `cycle\x1f<id>\x1f<item from 1>` and `remove\x1f<id>`. Saved as the user's edit, so the agent sees it.
fn widget_click(term: &Term, message: &str) {
    let store = widget_store();
    let message = message.trim();
    if message.starts_with('{') {
        if let Ok(input) = serde_json::from_str::<serde_json::Value>(message)
            && input["action"]
                .as_str()
                .is_some_and(|a| a != "list" && a != "read")
            && let Err(error) = store.apply(&input, "user")
        {
            lock(term).flash = Some((format!("{error:#}"), Instant::now()));
        }
        load_widgets(term, &store);
        return;
    }
    let mut parts = message.split('\x1f');
    let (action, id) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let id = widgets::slug(id);
    match action {
        "cycle" => {
            if let (Some(n), Ok(widget)) = (
                parts.next().and_then(|n| n.parse::<usize>().ok()),
                store.get(&id),
            ) && let Some(item) = n.checked_sub(1).and_then(|i| widget.items.get(i))
            {
                let _ = store.set_status(&id, n, item.status.cycle(), "user");
            }
        }
        "remove" => {
            let _ = store.remove(&id);
        }
        _ => return,
    }
    load_widgets(term, &store);
}

/// Reloads the widget panel after a widget changed, and redraws.
pub fn refresh_widgets() {
    let Some(term) = active() else { return };
    load_widgets(term, &widget_store());
}

/// Shows or hides the widget panel (`/ui hide`, `/ui show`).
pub fn set_widgets_hidden(hidden: bool) {
    let Some(term) = active() else { return };
    lock(term).widgets_hidden = hidden;
    load_widgets(term, &widget_store());
}

/// Turns clicking on the widget panel on or off (`/ui mouse on|off`).
pub fn set_mouse(on: bool) {
    let Some(term) = active() else { return };
    lock(term).mouse_on = on;
    redraw(term, "");
}

/// Applies a click on the panel, then reloads the widgets and redraws.
fn click(term: &'static Term, row: usize, col: usize) {
    if lock(term).panel_hits.is_empty() {
        return;
    }
    // The live area's top is unknown (it is inline), so ask where the parked cursor is.
    let Ok((_, cursor_row)) = cursor::position() else {
        return;
    };
    let action = {
        let state = lock(term);
        let top = usize::from(cursor_row).saturating_sub(state.rows_above_cursor);
        hit_test(row, col, top, &state.panel_hits).and_then(|a| {
            let id = |w: usize| state.widgets.get(w).map(|w| w.id.clone());
            Some(match a {
                ClickAction::Cycle(w, i) => {
                    let widget = state.widgets.get(w)?;
                    (
                        id(w)?,
                        Some((i, widget.items.get(i)?.status.cycle())),
                        false,
                    )
                }
                ClickAction::Toggle(w) => (id(w)?, None, false),
                ClickAction::Remove(w) => (id(w)?, None, true),
            })
        })
    };
    let Some((id, cycle, remove)) = action else {
        return;
    };
    let store = widget_store();
    if remove {
        let _ = store.remove(&id);
    } else if let Some((i, status)) = cycle {
        let _ = store.set_status(&id, i + 1, status, "user");
    } else {
        let mut state = lock(term);
        if !state.collapsed.remove(&id) {
            state.collapsed.insert(id);
        }
    }
    load_widgets(term, &store);
}

/// Picks up widget changes made elsewhere (a detached viewer, another session). The disk is read
/// only when the folder's stamp moved.
fn poll_widgets(term: &Term) {
    let store = widget_store();
    let stamp = store.stamp();
    if stamp == lock(term).widgets_stamp {
        return;
    }
    load_widgets(term, &store);
}

/// Model text: stdout when not started.
pub fn out(text: &str) {
    match active() {
        Some(term) => redraw(term, text),
        None => {
            print!("{text}");
            let _ = io::stdout().flush();
        }
    }
}

/// Tool calls, notices, errors: stderr when not started.
pub fn note(text: &str) {
    match active() {
        Some(term) => redraw(term, text),
        None => eprint!("{text}"),
    }
}

/// Show a working status (`Thinking…`), or clear it. The timer runs from the first label.
pub fn set_busy(label: Option<&str>) {
    let Some(term) = active() else { return };
    let status = {
        let mut state = lock(term);
        state.busy = label.map(|label| {
            let since = state
                .busy
                .as_ref()
                .map_or_else(Instant::now, |(_, since)| *since);
            (label.to_owned(), since)
        });
        state.status.clone()
    };
    emit_xctx_status(&status, label);
    redraw(term, "");
}

/// Update the rich bottom status bar (model, context, cost, branch).
pub fn set_status(status: Status) {
    let Some(term) = active() else { return };
    let busy = {
        let mut state = lock(term);
        state.status = status.clone();
        state.busy.as_ref().map(|(l, _)| l.clone())
    };
    emit_xctx_status(&status, busy.as_deref());
    redraw(term, "");
}

/// Remember what the `command` picker would show, for opening it while the agent works.
pub fn set_live_picker(command: &'static str, title: &str, choices: Vec<Choice>, initial: usize) {
    let Some(term) = active() else { return };
    let mut pickers = term.live_pickers.lock().unwrap_or_else(|p| p.into_inner());
    pickers.retain(|(name, ..)| *name != command);
    pickers.push((command, title.to_owned(), choices, initial));
}

/// Open the picker captured for `command` and return the chosen id; `None` if cancelled.
pub fn live_picker(command: &str) -> Option<String> {
    let term = active()?;
    let (title, choices, initial) = term
        .live_pickers
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .find(|(name, ..)| *name == command)
        .map(|(_, title, choices, initial)| (title.clone(), choices.clone(), *initial))?;
    select(&title, choices, initial, "")
}

/// Run a command line as if typed: now when idle, or right after the current turn.
pub fn run_command(text: String) {
    let Some(term) = active() else { return };
    let mut state = lock(term);
    if state.busy.is_some() {
        let name = text.split_whitespace().next().unwrap_or("").to_owned();
        state.flash = Some((
            format!("{name} applies when this turn ends"),
            Instant::now(),
        ));
        state.queue.push_back(text);
        drop(state);
    } else {
        drop(state);
        if let Some(tx) = term
            .submit
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            let _ = tx.send(Submit::Prompt(PromptInput {
                text,
                images: Vec::new(),
            }));
        }
    }
    redraw(term, "");
}

/// The status bar as last set, for commands that run while the agent owns the session.
pub fn status_snapshot() -> Option<Status> {
    active().map(|term| lock(term).status.clone())
}

/// Wrap `label` in an OSC 8 hyperlink that xctx turns into a click action.
/// Prompts echoed into the transcript, so their "Edit" link can put one back in the composer.
static PROMPTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// A clickable `label` in xctx that sends `payload` back to the harness (as a `__xctx_action__:` paste, handled
/// by [`harness_action`]). Elsewhere there is nothing to click, so it is left out.
pub fn harness_link(payload: &str, label: &str) -> String {
    if !in_xctx() {
        return String::new();
    }
    let encoded: String = payload
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect();
    action_link(&format!("xctx://harness/{encoded}"), label)
}

/// `label` as a link that runs the slash command `command` (`/login`); plain `label` outside xctx.
pub fn command_link(command: &str, label: &str) -> String {
    match harness_link(&format!("run\x1f{command}"), label) {
        link if link.is_empty() => label.to_owned(),
        link => link,
    }
}

/// "Retry" after a turn was interrupted or failed: sends the last prompt again (xctx only).
pub fn retry_link() -> String {
    harness_link("retry", &fg_rgb(46, 168, 255, "↻ Retry"))
}

/// A click on a [`harness_link`]: `edit\x1f<n>` puts prompt `n` back in the composer, `copy\x1f<n>` copies code
/// block `n` to the clipboard (`OSC 52`).
fn harness_action(term: &Term, message: &str) {
    let mut parts = message.trim().split('\x1f');
    let (action, n) = (
        parts.next().unwrap_or(""),
        parts.next().and_then(|n| n.parse::<usize>().ok()),
    );
    match (action, n) {
        ("edit", Some(n)) => {
            let Some(text) = PROMPTS
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(n)
                .cloned()
            else {
                return;
            };
            let mut state = lock(term);
            state.input = text.chars().collect();
            state.cursor = state.input.len();
            state.anchor = None;
            state.browsing = None;
        }
        ("copy", Some(n)) => {
            let Some(code) = crate::render::code_block(n) else {
                return;
            };
            let seq = format!("\x1b]52;c;{}\x07", STANDARD.encode(code.as_bytes()));
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(seq.as_bytes());
            let _ = stdout.flush();
            lock(term).flash = Some(("Copied to the clipboard".into(), Instant::now()));
        }
        ("help", _) => {
            run_command("/help".into());
            return;
        }
        // Only the harness's own commands, never arbitrary text: the payload came through the terminal.
        ("run", _) => {
            let command = message
                .trim()
                .split('\x1f')
                .nth(1)
                .unwrap_or("")
                .trim()
                .to_owned();
            let name = command.split_whitespace().next().unwrap_or("");
            if lock(term).commands.iter().any(|c| c.name == name) {
                run_command(command);
            }
            return;
        }
        ("retry", _) => {
            let last = PROMPTS
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .last()
                .cloned();
            if let Some(text) = last.filter(|t| !t.starts_with('/')) {
                run_command(text);
            }
            return;
        }
        ("unsteer", Some(i)) => {
            let mut state = lock(term);
            if i < state.steer.len() {
                state.steer.remove(i);
            }
        }
        ("unqueue", Some(i)) => {
            let mut state = lock(term);
            if i < state.queue.len() {
                state.queue.remove(i);
            }
        }
        ("editqueue", Some(i)) => {
            let mut state = lock(term);
            if let Some(text) = state.queue.remove(i) {
                state.input = text.chars().collect();
                state.cursor = state.input.len();
                state.anchor = None;
            }
        }
        _ => return,
    }
    redraw(term, "");
}

/// `label` as a link to the file at `path` (xctx opens it on a click while the harness runs; other terminals on
/// ⌘-click). Relative paths resolve against the working directory.
pub fn file_link(path: &str, label: &str) -> String {
    let path = std::path::Path::new(path);
    let full = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let encoded: String = full
        .to_string_lossy()
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'/' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect();
    action_link(&format!("file://{encoded}"), label)
}

pub fn action_link(target: &str, label: &str) -> String {
    format!("\x1b]8;;{target}\x1b\\{label}\x1b]8;;\x1b\\")
}

/// Update the live collapsible thinking row while the model is thinking.
pub fn set_thinking(text: Option<&str>) {
    let Some(term) = active() else { return };
    lock(term).thinking = text.map(str::to_owned);
    redraw(term, "");
}

/// Append a collapsible block (thinking, edit diff, tool output) inline in the transcript.
/// Clicking its `xctx://card/<id>` link toggles it in-place without an overlay.
pub fn collapsible(id: String, collapsed: String, expanded: String, open: bool) {
    let Some(term) = active() else {
        eprint!("{}", if open { &expanded } else { &collapsed });
        return;
    };
    let shown = {
        let mut state = lock(term);
        let text = if open {
            expanded.clone()
        } else {
            collapsed.clone()
        };
        state.transcript.push(TranscriptEntry::Collapsible {
            id,
            collapsed,
            expanded,
            open,
        });
        text
    };
    redraw_text(term, &shown, false);
}

/// Clear the in-memory transcript on `/clear`.
pub fn clear_transcript() {
    if let Some(term) = active() {
        let mut state = lock(term);
        state.transcript.truncate(1); // keep the session header
    }
}

/// Whether thinking and tool rows are currently expanded (`Ctrl-O`).
pub fn expanded() -> bool {
    active().is_some_and(|term| lock(term).expanded)
}

pub fn exiting() -> bool {
    TERM.get()
        .is_some_and(|term| term.exiting.load(Ordering::SeqCst))
}

/// Messages typed with Enter while the agent was working, oldest first.
pub fn take_steer() -> Vec<String> {
    let Some(term) = active() else {
        return Vec::new();
    };
    let taken = std::mem::take(&mut lock(term).steer);
    if !taken.is_empty() {
        redraw(term, "");
    }
    taken
}

/// Steer messages the turn never picked up (it was interrupted) run next, before the queue.
pub fn requeue_steer() {
    let Some(term) = active() else { return };
    let mut state = lock(term);
    let steer = std::mem::take(&mut state.steer);
    for message in steer.into_iter().rev() {
        state.queue.push_front(message);
    }
}

/// After an interrupt, pending steer and queued messages wait in the composer, in order,
/// until the user sends them with Enter.
pub fn hold_pending() {
    let Some(term) = active() else { return };
    let mut state = lock(term);
    let steer = std::mem::take(&mut state.steer);
    let queue = std::mem::take(&mut state.queue);
    let mut held: Vec<String> = steer.into_iter().chain(queue).collect();
    if held.is_empty() {
        return;
    }
    let current: String = state.input.iter().collect();
    if !current.trim().is_empty() {
        held.push(current);
    }
    let (composer, rest) = split_held(held);
    state.input = composer.chars().collect();
    state.queue = rest.into();
    state.queue_paused = !state.queue.is_empty();
    state.cursor = state.input.len();
    state.browsing = None;
    drop(state);
    redraw(term, "");
}

/// Splits held messages into composer text and the rest, which stays queued. Slash commands
/// never join other text: a leading command goes into the composer alone, otherwise the
/// composer takes the prompts before the first command.
fn split_held(mut held: Vec<String>) -> (String, Vec<String>) {
    let is_command = |text: &String| text.trim_start().starts_with('/');
    let at = if held.first().is_some_and(is_command) {
        1
    } else {
        held.iter().position(is_command).unwrap_or(held.len())
    };
    let rest = held.split_off(at);
    (held.join("\n"), rest)
}

/// Unpauses the queue and takes its next item, if any.
fn resume_queue(state: &mut State) -> Option<String> {
    state.queue_paused = false;
    state.queue.pop_front()
}

pub fn next_queued() -> Option<String> {
    let term = active()?;
    let mut state = lock(term);
    if state.queue_paused {
        return None;
    }
    let next = state.queue.pop_front();
    drop(state);
    if next.is_some() {
        redraw(term, "");
    }
    next
}

/// Ask a question in the prompt and wait for the answer; `None` when cancelled (Esc).
/// A `secret` answer is masked while typed and kept out of history. Without the live
/// prompt (`harness login`), it reads a line from stdin.
pub fn ask(question: &str, secret: bool) -> Option<String> {
    let Some(term) = active() else {
        eprint!("{question} ");
        let mut line = String::new();
        return match io::stdin().read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(line.trim().to_owned()),
        };
    };
    let modal = Modal::Ask {
        question: question.to_owned(),
        secret,
    };
    let answer = wait(term, modal, "")?;
    let shown = if secret {
        "••••••••"
    } else {
        answer.as_str()
    };
    note(&format!("  {} {shown}\n", ui::dim(question)));
    Some(answer)
}

/// Let the user choose from `choices` with the arrow keys, typing to filter (starting from
/// `filter`). Returns the chosen `id`, or `None` when cancelled (Esc). `initial` is the row
/// selected at first. Without the live prompt, prints a numbered list and reads a number.
pub fn select(title: &str, choices: Vec<Choice>, initial: usize, filter: &str) -> Option<String> {
    let Some(term) = active() else {
        for (n, choice) in choices.iter().enumerate() {
            eprintln!("  {:>2}. {}  {}", n + 1, choice.label, choice.note);
        }
        let n: usize = ask(&format!("{title} [1-{}]", choices.len()), false)?
            .parse()
            .ok()?;
        return choices.get(n.checked_sub(1)?).map(|c| c.id.clone());
    };
    let labels: Vec<(String, String)> = choices
        .iter()
        .map(|c| (c.id.clone(), c.label.clone()))
        .collect();
    let index = if filter.is_empty() { initial } else { 0 };
    let picker = Picker {
        title: title.to_owned(),
        choices,
        index,
    };
    let id = wait(term, Modal::Pick(picker), filter)?;
    let label = labels
        .iter()
        .find(|(i, _)| *i == id)
        .map_or(&id, |(_, l)| l);
    note(&format!("  {} {label}\n", ui::dim(title)));
    Some(id)
}

/// Open `modal` with `input` prefilled and block until it is answered or cancelled.
fn wait(term: &Term, modal: Modal, input: &str) -> Option<String> {
    let (tx, rx) = mpsc::channel();
    *term.answer.lock().unwrap_or_else(|p| p.into_inner()) = Some(tx);
    {
        let mut state = lock(term);
        state.input = input.chars().collect();
        state.cursor = state.input.len();
        state.modal = Some(modal);
    }
    redraw(term, "");
    rx.recv().ok().flatten()
}

/// Withdraw a pending question, for example when a login completes another way.
pub fn cancel_ask() {
    if let Some(term) = active() {
        let mut state = lock(term);
        answer_with(term, &mut state, None);
        drop(state);
        redraw(term, "");
    }
}

fn answer_with(term: &Term, state: &mut State, answer: Option<String>) {
    state.modal = None;
    clear_input(state);
    if let Some(tx) = term.answer.lock().unwrap_or_else(|p| p.into_inner()).take() {
        let _ = tx.send(answer);
    }
}

fn redraw(term: &Term, text: &str) {
    redraw_text(term, text, true);
}

fn redraw_text(term: &Term, text: &str, record: bool) {
    let mut state = lock(term);
    if !ACTIVE.load(Ordering::SeqCst) {
        return;
    }
    let cols = terminal::size().map_or(80, |(c, _)| c as usize).max(20);
    let mut buf = String::from("\x1b[?2026h\x1b[?25l"); // synchronized update, hide cursor
    erase(&mut buf, &state);
    if !text.is_empty() {
        let normalized = text.replace('\r', "").replace('\t', "    ");
        if record {
            match state.transcript.last_mut() {
                Some(TranscriptEntry::Text(existing)) => existing.push_str(&normalized),
                _ => state
                    .transcript
                    .push(TranscriptEntry::Text(normalized.clone())),
            }
        }
        let mut all = std::mem::take(&mut state.pending);
        all.push_str(&normalized);
        match all.rfind('\n') {
            Some(end) => {
                buf.push_str(&all[..=end].replace('\n', "\r\n"));
                state.pending = all[end + 1..].to_owned();
            }
            None => state.pending = all,
        }
    }
    draw(&mut buf, &mut state, cols);
    if in_xctx() {
        buf.push_str(&format_xctx_composer(&state));
        buf.push_str(&format_xctx_picker(&mut state));
        buf.push_str("\x1b[?2026l");
    } else {
        buf.push_str("\x1b[?25h\x1b[?2026l");
    }
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(buf.as_bytes());
    let _ = stdout.flush();
}

/// Repaint the entire transcript in place after toggling an inline collapsible block.
fn redraw_full(term: &Term) {
    let mut state = lock(term);
    if !ACTIVE.load(Ordering::SeqCst) {
        return;
    }
    let cols = terminal::size().map_or(80, |(c, _)| c as usize).max(20);
    let mut buf = String::from("\x1b[?2026h\x1b[?25l\x1b[3J\x1b[2J\x1b[H");
    let mut full = String::new();
    for entry in &state.transcript {
        match entry {
            TranscriptEntry::Text(s) => full.push_str(s),
            TranscriptEntry::Collapsible {
                collapsed,
                expanded,
                open,
                ..
            } => full.push_str(if *open { expanded } else { collapsed }),
        }
    }
    match full.rfind('\n') {
        Some(end) => {
            buf.push_str(&full[..=end].replace('\n', "\r\n"));
            state.pending = full[end + 1..].to_owned();
        }
        None => state.pending = full,
    }
    state.rows_above_cursor = 0;
    draw(&mut buf, &mut state, cols);
    if in_xctx() {
        buf.push_str(&format_xctx_composer(&state));
        buf.push_str(&format_xctx_picker(&mut state));
        buf.push_str("\x1b[?2026l");
    } else {
        buf.push_str("\x1b[?25h\x1b[?2026l");
    }
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(buf.as_bytes());
    let _ = stdout.flush();
}

fn format_xctx_composer(state: &State) -> String {
    let text: String = state.input.iter().collect();
    let encoded = STANDARD.encode(text.as_bytes());
    let secret = usize::from(matches!(state.modal, Some(Modal::Ask { secret: true, .. })));
    let hint = contextual_hint(state).unwrap_or_default();
    let modal_title = match &state.modal {
        Some(Modal::Ask { question, .. }) => question.clone(),
        Some(Modal::Pick(picker)) => picker.title.clone(),
        None => String::new(),
    };
    let images = state
        .images
        .iter()
        .enumerate()
        .map(|(i, img)| clean_field(&img.badge(i + 1)).replace('|', " "))
        .collect::<Vec<_>>()
        .join("|");
    let flash = state
        .flash
        .as_ref()
        .filter(|(_, at)| at.elapsed() < Duration::from_secs(3))
        .map(|(msg, _)| msg.as_str())
        .unwrap_or("");
    format!(
        "\x1b]7772;composer\x1f{encoded}\x1f{}\x1f{secret}\x1f{}\x1f{}\x1f{images}\x1f{}\x1f{}\x07",
        state.cursor,
        clean_field(&hint),
        clean_field(&modal_title),
        clean_field(flash),
        state.anchor.map_or_else(String::new, |a| a.to_string()),
    )
}

fn format_xctx_picker(state: &mut State) -> String {
    let Some(Modal::Pick(picker)) = &mut state.modal else {
        return format_xctx_menu(state);
    };
    let typed: String = state.input.iter().collect();
    let shown = picker.filtered(&typed);
    picker.index = picker.index.min(shown.len().saturating_sub(1));
    let start = (picker.index + 1).saturating_sub(PICKER_ROWS);
    let current = if shown.is_empty() {
        0
    } else {
        picker.index + 1
    };
    let total = shown.len();
    let above = start;
    let below = total.saturating_sub(start + PICKER_ROWS);
    let mut rows = String::new();
    for (row, &i) in shown.iter().enumerate().skip(start).take(PICKER_ROWS) {
        let choice = &picker.choices[i];
        let selected = usize::from(row == picker.index);
        let label = clean_field(&choice.label).replace('\t', " ");
        let note = clean_field(&choice.note).replace('\t', " ");
        rows.push_str(&format!("{selected}\t{label}\t{note}\n"));
    }
    let encoded = STANDARD.encode(rows.as_bytes());
    format!(
        "\x1b]7772;picker\x1f{}\x1f{current}\x1f{total}\x1f{above}\x1f{below}\x1f{encoded}\x07",
        clean_field(&picker.title),
    )
}

/// The slash-command menu as a native picker, or the empty picker when no menu is showing.
fn format_xctx_menu(state: &State) -> String {
    let Some(items) = command_matches(state) else {
        return "\x1b]7772;picker\x07".to_owned();
    };
    let (start, index) = menu_window(state, items.len());
    let total = items.len();
    let mut rows = String::new();
    for (row, item) in items.iter().enumerate().skip(start).take(PICKER_ROWS) {
        let selected = usize::from(row == index);
        rows.push_str(&format!(
            "{selected}\t{}\t{}\n",
            item.name,
            clean_field(&item.about)
        ));
    }
    let encoded = STANDARD.encode(rows.as_bytes());
    format!(
        "\x1b]7772;picker\x1fCommands\x1f{}\x1f{total}\x1f{start}\x1f{}\x1f{encoded}\x07",
        index + 1,
        total.saturating_sub(start + PICKER_ROWS),
    )
}

/// First visible row and selected row of the menu, with the selection kept in range.
fn menu_window(state: &State, total: usize) -> (usize, usize) {
    let index = state.menu_index.min(total.saturating_sub(1));
    ((index + 1).saturating_sub(PICKER_ROWS), index)
}

fn erase(buf: &mut String, state: &State) {
    buf.push('\r');
    if state.rows_above_cursor > 0 {
        buf.push_str(&format!("\x1b[{}A", state.rows_above_cursor));
    }
    buf.push_str("\x1b[J");
}

fn draw(buf: &mut String, state: &mut State, cols: usize) {
    let line_cols = cols - 1;
    let mut rows = 0;
    // xctx draws the widgets natively (see `emit_widgets`), so the grid keeps only the conversation.
    let panel_on = !state.widgets.is_empty() && !state.widgets_hidden && !in_xctx();
    let want_mouse = panel_on && state.mouse_on;
    if want_mouse != state.mouse_active {
        buf.push_str(if want_mouse { MOUSE_ON } else { MOUSE_OFF });
        state.mouse_active = want_mouse;
    }
    state.panel_hits.clear();
    if panel_on {
        let height = terminal::size().map_or(24, |(_, h)| usize::from(h));
        let max = height / 3;
        let mut panel = widgets::render_rows(&state.widgets, line_cols, None, &state.collapsed);
        let more = (panel.len() > max && max > 0).then(|| panel.len() - (max - 1));
        if max > 0 {
            panel.truncate(if more.is_some() { max - 1 } else { max });
        } else {
            panel.clear();
        }
        for row in panel {
            buf.push_str(&row.text);
            buf.push_str("\x1b[0m\r\n");
            state.panel_hits.push((row.hit, row.close_col));
            rows += 1;
        }
        if let Some(hidden) = more {
            buf.push_str(&ui::dim(&format!("  … {hidden} more")));
            buf.push_str("\x1b[0m\r\n");
            state.panel_hits.push((widgets::Hit::None, None));
            rows += 1;
        }
        if want_mouse && line_cols >= 50 {
            let hint = " click ✓ items · ▾ fold · ✕ remove ";
            let rest = line_cols.saturating_sub(2 + ui::display_width(hint));
            buf.push_str(&fg_rgb(52, 58, 72, "──"));
            buf.push_str(&ui::dim(hint));
            buf.push_str(&fg_rgb(52, 58, 72, &"─".repeat(rest)));
        } else {
            buf.push_str(&hairline(line_cols));
        }
        buf.push_str("\r\n");
        rows += 1;
    }
    if !in_xctx() && !state.agents.is_empty() {
        for row in format_plain_agents(&state.agents, state.frame, line_cols, color_on()) {
            buf.push_str(&row);
            buf.push_str("\x1b[0m\r\n");
            rows += 1;
        }
        buf.push_str(&hairline(line_cols));
        buf.push_str("\r\n");
        rows += 1;
    }
    if !state.pending.is_empty() {
        buf.push_str(&state.pending);
        buf.push_str("\x1b[0m\r\n");
        rows += visible_width(&state.pending).div_ceil(cols).max(1);
    }
    let mut line = |buf: &mut String, text: String| {
        buf.push_str(&text);
        buf.push_str("\r\n");
        rows += 1;
    };
    // In xctx each waiting message can be dropped (✕) or, if queued, pulled back to edit.
    let drop_link = |kind: &str, i: usize| harness_link(&format!("{kind}\x1f{i}"), &ui::dim("✕"));
    for (i, text) in state.steer.iter().enumerate() {
        let body = ui::fit(&flat(text), line_cols.saturating_sub(16));
        line(
            buf,
            format!(
                "  {} {}  {}  {}",
                ui::accent("↳"),
                ui::dim("steer"),
                body,
                drop_link("unsteer", i)
            ),
        );
    }
    for (i, text) in state.queue.iter().enumerate() {
        let body = ui::fit(&flat(text), line_cols.saturating_sub(24));
        let edit = harness_link(&format!("editqueue\x1f{i}"), &ui::dim("Edit"));
        line(
            buf,
            format!(
                "  {} {}  {}  {edit}  {}",
                ui::dim("⇥"),
                ui::dim("queued"),
                ui::dim(&body),
                drop_link("unqueue", i)
            ),
        );
    }
    if let Some(thinking) = &state.thinking {
        for row in format_live_thinking(thinking, state.expanded, line_cols, color_on()) {
            line(buf, row);
        }
    }
    if let Some((label, since)) = &state.busy {
        let detail = format!("{}s · esc to interrupt", since.elapsed().as_secs());
        let label = ui::fit(label, line_cols.saturating_sub(6 + detail.len()));
        line(
            buf,
            format!(
                "  {} {label} {}",
                ui::accent(ui::SPINNER[state.frame % ui::SPINNER.len()]),
                ui::dim(&detail)
            ),
        );
    }
    if !in_xctx() {
        if !state.images.is_empty() {
            let badges: Vec<String> = state
                .images
                .iter()
                .enumerate()
                .map(|(i, img)| img.badge(i + 1))
                .collect();
            let text = ui::fit(&badges.join("  "), line_cols.saturating_sub(6));
            line(buf, format!("  {} {}", ui::accent("🖼"), ui::cyan(&text)));
        }
        if let Some((msg, at)) = &state.flash {
            if at.elapsed() < Duration::from_secs(3) {
                line(
                    buf,
                    format!(
                        "  {}",
                        ui::yellow(&ui::fit(msg, line_cols.saturating_sub(4)))
                    ),
                );
            } else {
                state.flash = None;
            }
        }
    } else if state
        .flash
        .as_ref()
        .is_some_and(|(_, at)| at.elapsed() >= Duration::from_secs(3))
    {
        state.flash = None;
    }
    if !in_xctx()
        && let Some(Modal::Pick(picker)) = &mut state.modal
    {
        let typed: String = state.input.iter().collect();
        let shown = picker.filtered(&typed);
        picker.index = picker.index.min(shown.len().saturating_sub(1));
        let start = (picker.index + 1).saturating_sub(PICKER_ROWS);
        let count = if shown.is_empty() {
            "no match".to_owned()
        } else {
            format!("{}/{}", picker.index + 1, shown.len())
        };
        let title = ui::fit(&picker.title, line_cols.saturating_sub(count.len() + 6));
        line(
            buf,
            format!(
                "  {} {}  {}",
                ui::accent("?"),
                ui::bold(&title),
                ui::dim(&count)
            ),
        );
        let label_cols = shown
            .iter()
            .map(|&i| ui::display_width(&picker.choices[i].label))
            .max()
            .unwrap_or(0)
            .min(line_cols / 2);
        for (row, &i) in shown.iter().enumerate().skip(start).take(PICKER_ROWS) {
            let choice = &picker.choices[i];
            let label = ui::pad(&choice.label, label_cols);
            let note = ui::fit(&choice.note, line_cols.saturating_sub(label_cols + 6));
            line(
                buf,
                if row == picker.index {
                    format!(
                        "  {} {}  {}",
                        ui::accent("❯"),
                        ui::accent(&ui::bold(&label)),
                        note
                    )
                } else {
                    format!("    {label}  {}", ui::dim(&note))
                },
            );
        }
        let below = shown.len().saturating_sub(start + PICKER_ROWS);
        if below > 0 {
            line(buf, ui::dim(&format!("    … {below} more")));
        }
    }
    if !in_xctx()
        && let Some(items) = command_matches(state)
    {
        let (start, index) = menu_window(state, items.len());
        let name_cols = items.iter().map(|i| i.name.len()).max().unwrap_or(0);
        for (row, item) in items.iter().enumerate().skip(start).take(PICKER_ROWS) {
            let name = ui::pad(&item.name, name_cols);
            let about = ui::fit(&item.about, line_cols.saturating_sub(name_cols + 6));
            line(
                buf,
                if row == index {
                    format!(
                        "  {} {}  {about}",
                        ui::accent("❯"),
                        ui::accent(&ui::bold(&name))
                    )
                } else {
                    format!("    {}  {}", ui::accent(&name), ui::dim(&about))
                },
            );
        }
        let below = items.len().saturating_sub(start + PICKER_ROWS);
        if below > 0 {
            line(buf, ui::dim(&format!("    … {below} more")));
        }
    }
    if in_xctx() {
        // Native GPUI 3D composer card owns the input area & status bar at the bottom of the
        // terminal; keep the terminal grid strictly for the conversation transcript.
        state.rows_above_cursor = rows;
        return;
    }

    if let Some(Modal::Ask { question, .. }) = &state.modal {
        let question = ui::fit(question, line_cols.saturating_sub(4));
        line(
            buf,
            format!("  {} {}", ui::accent("?"), ui::bold(&question)),
        );
    }
    line(buf, hairline(line_cols));

    let secret = matches!(state.modal, Some(Modal::Ask { secret: true, .. }));
    let shown: String = state
        .input
        .iter()
        .map(|&c| match c {
            _ if secret => '•',
            '\n' => '↵',
            c => c,
        })
        .collect();
    buf.push_str(&ui::accent(PROMPT));
    buf.push_str(&shown);
    let total = ui::display_width(PROMPT) + ui::display_width(&shown);
    if total.is_multiple_of(cols) {
        buf.push_str("\r\n"); // the cursor would otherwise wait past the right edge
    }
    let input_rows = total / cols + 1;
    buf.push_str("\r\n");
    buf.push_str(&hairline(line_cols));
    buf.push_str("\r\n");
    buf.push_str(&format_footer(state, line_cols));

    let before: String = shown.chars().take(state.cursor).collect();
    let offset = ui::display_width(PROMPT) + ui::display_width(&before);
    let (row, col) = (offset / cols, offset % cols);
    buf.push_str(&format!("\x1b[{}A\r", input_rows + 1 - row));
    if col > 0 {
        buf.push_str(&format!("\x1b[{col}C"));
    }
    state.rows_above_cursor = rows + row;
}

fn color_on() -> bool {
    ui::color()
}

pub(crate) fn fg_rgb_if(color: bool, r: u8, g: u8, b: u8, text: &str) -> String {
    if color {
        format!("\x1b[38;2;{r};{g};{b}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

pub(crate) fn fg_rgb(r: u8, g: u8, b: u8, text: &str) -> String {
    fg_rgb_if(color_on(), r, g, b, text)
}

pub(crate) fn hairline(cols: usize) -> String {
    fg_rgb(52, 58, 72, &"─".repeat(cols))
}

fn clean_inline(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Word-wraps `text` into lines of at most `max_cols` display columns without adding trailing spaces.
pub(crate) fn wrap_plain(text: &str, max_cols: usize) -> Vec<String> {
    let max_cols = max_cols.max(8);
    let mut lines = Vec::new();
    for raw in text.split('\n') {
        if raw.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut used = 0usize;
        for word in raw.split_whitespace() {
            let w = ui::display_width(word);
            if !current.is_empty() && used + 1 + w > max_cols {
                lines.push(std::mem::take(&mut current));
                used = 0;
            }
            if !current.is_empty() {
                current.push(' ');
                used += 1;
            }
            if w <= max_cols {
                current.push_str(word);
                used += w;
            } else {
                // Long unbroken token (URL/path): split across lines cleanly.
                for ch in word.chars() {
                    let cw = ui::display_width(&ch.to_string()).max(1);
                    if used + cw > max_cols && !current.is_empty() {
                        lines.push(std::mem::take(&mut current));
                        used = 0;
                    }
                    current.push(ch);
                    used += cw;
                }
            }
        }
        if !current.is_empty() || raw.chars().all(char::is_whitespace) {
            lines.push(current);
        }
    }
    lines
}

/// Compact live thinking strip: single-line summary when collapsed (default), rail preview when expanded.
fn format_live_thinking(thinking: &str, expanded: bool, cols: usize, color: bool) -> Vec<String> {
    let lines: Vec<&str> = thinking
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let count = lines.len();
    let meta = format!("{count} line{}", if count == 1 { "" } else { "s" });
    let link = |label: String| {
        if in_xctx() {
            action_link("xctx://toggle", &label)
        } else {
            label
        }
    };
    if !expanded {
        let latest = lines.last().copied().unwrap_or("");
        let prefix = format!("▸ Thinking · {meta}");
        let budget = cols.saturating_sub(ui::display_width(&prefix) + 6);
        let tail = if !latest.is_empty() && budget >= 8 {
            format!(" · {}", ui::fit(&clean_inline(latest), budget))
        } else {
            String::new()
        };
        let label = if color {
            format!(
                "{} {} {}{}",
                fg_rgb_if(true, 108, 118, 138, "▸"),
                fg_rgb_if(true, 156, 163, 176, "Thinking"),
                fg_rgb_if(true, 104, 114, 132, &format!("· {meta}")),
                fg_rgb_if(true, 104, 114, 132, &tail),
            )
        } else {
            format!("{prefix}{tail}")
        };
        return vec![format!("  {}", link(label))];
    }

    let mut out = Vec::new();
    let header = if color {
        format!(
            "{} {} {}",
            fg_rgb_if(true, 108, 118, 138, "▾"),
            fg_rgb_if(true, 156, 163, 176, "Thinking"),
            fg_rgb_if(true, 104, 114, 132, &format!("· {meta}")),
        )
    } else {
        format!("▾ Thinking · {meta}")
    };
    out.push(format!("  {}", link(header)));
    let max_show = 10;
    let start = lines.len().saturating_sub(max_show);
    let rail = if color {
        fg_rgb_if(true, 52, 58, 72, "│")
    } else {
        "|".to_owned()
    };
    if start > 0 {
        let earlier = format!("… {start} earlier lines");
        let earlier = if color {
            fg_rgb_if(true, 104, 114, 132, &earlier)
        } else {
            earlier
        };
        out.push(format!("  {rail} {earlier}"));
    }
    let body_w = cols.saturating_sub(5).max(12);
    for tline in &lines[start..] {
        let fitted = ui::fit(&clean_inline(tline), body_w);
        let fitted = if color {
            fg_rgb_if(true, 132, 142, 162, &fitted)
        } else {
            fitted
        };
        out.push(format!("  {rail} {fitted}"));
    }
    out
}

/// Compact live Deck status strip for plain (non-xctx) terminals.
fn format_plain_agents(
    agents: &[serde_json::Value],
    frame: usize,
    cols: usize,
    color: bool,
) -> Vec<String> {
    if agents.is_empty() {
        return Vec::new();
    }
    let mut running = 0usize;
    let mut needs_you = 0usize;
    let mut done = 0usize;
    let mut failed = 0usize;
    for row in agents {
        match row["state"].as_str().unwrap_or("") {
            "running" => running += 1,
            "needs-you" => needs_you += 1,
            "done" => done += 1,
            "failed" => failed += 1,
            _ => {}
        }
    }
    let mut counts = Vec::new();
    if running > 0 {
        counts.push(format!("{running} running"));
    }
    if needs_you > 0 {
        counts.push(format!("{needs_you} needs-you"));
    }
    if done > 0 {
        counts.push(format!("{done} done"));
    }
    if failed > 0 {
        counts.push(format!("{failed} failed"));
    }
    let total = agents.len();
    let noun = if total == 1 { "agent" } else { "agents" };
    let mut title = format!("Deck · {total} {noun}");
    if !counts.is_empty() {
        title.push_str(&format!(" ({})", counts.join(", ")));
    }
    let hint = " · @name · /agents";
    let header_plain = if ui::display_width(&title) + ui::display_width(hint) + 2 <= cols {
        format!("{title}{hint}")
    } else {
        ui::fit(&title, cols.saturating_sub(2).max(10))
    };
    let mut out = Vec::with_capacity(agents.len() + 1);
    out.push(format!(
        "  {}",
        fg_rgb_if(color, 120, 128, 148, &header_plain)
    ));

    for row in agents {
        let name = clean_inline(row["name"].as_str().unwrap_or("agent"));
        let state = row["state"].as_str().unwrap_or("running");
        let coding = row["coding"].as_bool().unwrap_or(false);
        let cost = row["cost"].as_f64().unwrap_or(0.0);
        let task = clean_inline(row["task"].as_str().unwrap_or(""));

        let (glyph, rgb) = match state {
            "running" => (
                if color {
                    ui::SPINNER[frame % ui::SPINNER.len()]
                } else {
                    "*"
                },
                (46, 168, 255),
            ),
            "needs-you" => (if color { "▲" } else { "!" }, (251, 191, 36)),
            "done" => (if color { "✓" } else { "+" }, (74, 222, 128)),
            "failed" => (if color { "✗" } else { "x" }, (248, 113, 113)),
            _ => (if color { "■" } else { "-" }, (120, 128, 148)),
        };

        let tag = if coding { " [code]" } else { "" };
        let cost_str = if cost > 0.0 {
            format!(" {}", models::money(cost))
        } else {
            String::new()
        };
        let head_plain = format!("  {glyph} @{name}{tag}  {state}{cost_str}");
        let head_w = ui::display_width(&head_plain);

        if head_w >= cols {
            let compact = ui::fit(&format!("  {glyph} @{name}{tag} {state}"), cols);
            out.push(fg_rgb_if(color, rgb.0, rgb.1, rgb.2, &compact));
            continue;
        }

        let task_budget = cols.saturating_sub(head_w + 2);
        let task_shown = if !task.is_empty() && task_budget >= 6 {
            format!("  {}", ui::fit(&task, task_budget))
        } else {
            String::new()
        };

        if color {
            let name_styled = format!("\x1b[1;38;2;226;232;240m@{name}\x1b[0m");
            let tag_styled = if coding {
                format!(" {}", fg_rgb_if(true, 167, 139, 250, "[code]"))
            } else {
                String::new()
            };
            let cost_styled = if cost > 0.0 {
                format!(" {}", fg_rgb_if(true, 104, 114, 132, &models::money(cost)))
            } else {
                String::new()
            };
            let task_styled = if task_shown.is_empty() {
                String::new()
            } else {
                fg_rgb_if(true, 148, 158, 178, &task_shown)
            };
            out.push(format!(
                "  {} {name_styled}{tag_styled}  {}{cost_styled}{task_styled}",
                fg_rgb_if(true, rgb.0, rgb.1, rgb.2, glyph),
                fg_rgb_if(true, rgb.0, rgb.1, rgb.2, state),
            ));
        } else {
            out.push(format!("{head_plain}{task_shown}"));
        }
    }
    out
}

/// Format a user prompt as a crisp left-railed block aligned with the transcript.
/// Wraps to terminal width without trailing padding spaces so copy-paste stays clean.
pub(crate) fn format_user_turn(text: &str, badges: &[String]) -> String {
    let edit = (in_xctx() && !text.trim().is_empty()).then(|| {
        let mut prompts = PROMPTS.lock().unwrap_or_else(|p| p.into_inner());
        prompts.push(text.to_owned());
        harness_link(
            &format!("edit\x1f{}", prompts.len() - 1),
            &fg_rgb(120, 128, 148, "↺ Edit"),
        )
    });
    format_user_turn_with(text, badges, ui::width(), color_on(), edit.as_deref())
}

fn format_user_turn_with(
    text: &str,
    badges: &[String],
    width: usize,
    color: bool,
    edit_link: Option<&str>,
) -> String {
    if text.is_empty() && badges.is_empty() {
        return String::new();
    }
    let content_w = width.saturating_sub(6).max(16);
    let mut out = String::from("\n");
    let rail = if color {
        fg_rgb_if(true, 46, 168, 255, "┃")
    } else {
        ">".to_owned()
    };
    if !badges.is_empty() {
        let joined = ui::fit(&badges.join("  "), content_w);
        if color {
            out.push_str(&format!(
                "  {rail} {}\n",
                fg_rgb_if(true, 103, 210, 232, &joined)
            ));
        } else {
            out.push_str(&format!("  | {joined}\n"));
        }
    }
    let wrapped = if text.is_empty() {
        Vec::new()
    } else {
        wrap_plain(text, content_w)
    };
    let mut edit_placed = false;
    for (i, line) in wrapped.iter().enumerate() {
        let suffix = if i == 0
            && let Some(link) = edit_link
            && ui::display_width(line) + 9 <= content_w
        {
            edit_placed = true;
            format!("  {link}")
        } else {
            String::new()
        };
        if color {
            out.push_str(&format!(
                "  {rail} \x1b[1;38;2;236;240;248m{line}\x1b[0m{suffix}\n"
            ));
        } else {
            out.push_str(&format!("  {rail} {line}{suffix}\n"));
        }
    }
    if !edit_placed && let Some(link) = edit_link {
        out.push_str(&format!("  {rail} {link}\n"));
    }
    out
}

fn pill(bg: (u8, u8, u8), fg: (u8, u8, u8), text: &str) -> String {
    if color_on() {
        format!(
            "\x1b[48;2;{};{};{}m\x1b[38;2;{};{};{}m {text} \x1b[0m",
            bg.0, bg.1, bg.2, fg.0, fg.1, fg.2
        )
    } else {
        format!("[{text}]")
    }
}

fn format_footer(state: &State, max_cols: usize) -> String {
    let left = match contextual_hint(state) {
        Some(hint) => ui::dim(&format!("  {hint}")),
        None => format_status_left(&state.status, state.expanded),
    };
    let left_w = visible_width(&left);
    // Widest right side that still fits: full meter, then a compact one, then nothing.
    for compact in [false, true] {
        let right = format_status_right(&state.status, compact);
        let right_w = visible_width(&right);
        if !right.is_empty() && left_w + 2 + right_w <= max_cols {
            return format!("{left}{}{right}", " ".repeat(max_cols - left_w - right_w));
        }
    }
    left
}

/// Blend two colours; `t` is 0.0 for `a` and 1.0 for `b`.
fn lerp(a: (u8, u8, u8), b: (u8, u8, u8), t: f64) -> (u8, u8, u8) {
    let mix = |x: u8, y: u8| (x as f64 + (y as f64 - x as f64) * t.clamp(0.0, 1.0)).round() as u8;
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

/// Green at 0.0, amber at 0.6, red at 1.0: how worried to be about a fraction of context used.
fn heat(t: f64) -> (u8, u8, u8) {
    const GREEN: (u8, u8, u8) = (74, 222, 128);
    const AMBER: (u8, u8, u8) = (251, 191, 36);
    const RED: (u8, u8, u8) = (248, 113, 113);
    if t < 0.6 {
        lerp(GREEN, AMBER, t / 0.6)
    } else {
        lerp(AMBER, RED, (t - 0.6) / 0.4)
    }
}

fn paint(rgb: (u8, u8, u8), text: &str) -> String {
    fg_rgb(rgb.0, rgb.1, rgb.2, text)
}

const THINK_LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Reasoning effort as a row of pips that warm from cool slate to violet to gold.
fn thinking_meter(level: &str) -> String {
    let filled = THINK_LEVELS.iter().position(|l| *l == level).unwrap_or(3);
    let top = THINK_LEVELS.len() - 1;
    let pips: String = (1..=top)
        .map(|n| {
            if n <= filled {
                paint(
                    lerp(
                        (96, 165, 250),
                        (251, 191, 36),
                        (n - 1) as f64 / (top - 1) as f64,
                    ),
                    "▰",
                )
            } else {
                paint((50, 56, 70), "▱")
            }
        })
        .collect();
    let tone = if filled == 0 {
        (104, 114, 132)
    } else {
        lerp((148, 163, 184), (251, 191, 36), filled as f64 / top as f64)
    };
    format!("{} {pips} {}", paint(tone, "◈"), paint(tone, level))
}

fn format_status_left(status: &Status, expanded: bool) -> String {
    let mut out = String::from(" ");
    if !status.model.is_empty() {
        let (provider, id) = status.model.split_once('/').unwrap_or(("", &status.model));
        let provider = if provider.is_empty() {
            String::new()
        } else {
            format!("{provider}/")
        };
        out.push_str(&if color_on() {
            format!(
                "\x1b[48;2;44;36;74m\x1b[38;2;167;139;250m ◆ \x1b[38;2;132;124;170m{provider}\x1b[1;38;2;233;226;255m{id} \x1b[0m"
            )
        } else {
            format!("[{}]", status.model)
        });
    }
    if !status.thinking.is_empty() {
        out.push_str("  ");
        out.push_str(&thinking_meter(&status.thinking));
    }
    if let Some(branch) = &status.branch {
        out.push_str("  ");
        out.push_str(&paint((103, 210, 232), &format!("⎇ {branch}")));
    }
    let toggle_pill = if expanded {
        pill((54, 44, 82), (210, 186, 255), "▾ details")
    } else {
        pill((36, 40, 52), (148, 158, 180), "▸ details")
    };
    out.push_str("  ");
    out.push_str(&action_link("xctx://toggle", &toggle_pill));
    out
}

/// A smooth context meter: eighth-block resolution, each cell coloured by how far along it is.
fn context_meter(fraction: f64, width: usize) -> String {
    let eighths = (fraction.clamp(0.0, 1.0) * (width * 8) as f64).round() as usize;
    // Anything used shows at least a sliver.
    let eighths = if fraction > 0.0 { eighths.max(1) } else { 0 };
    let (full, part) = (eighths / 8, eighths % 8);
    let mut bar = String::new();
    for cell in 0..width {
        let tint = heat(cell as f64 / (width - 1).max(1) as f64);
        if cell < full {
            bar.push_str(&paint(tint, "█"));
        } else if cell == full && part > 0 {
            bar.push_str(&paint(tint, ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"][part]));
        } else {
            bar.push_str(&paint((46, 52, 66), "░"));
        }
    }
    bar
}

fn format_status_right(status: &Status, compact: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    if status.context_window > 0 {
        let fraction = status.context_used as f64 / status.context_window as f64;
        let pct = (fraction * 100.0).round().min(100.0) as usize;
        let tone = heat(fraction);
        let left = status.context_window.saturating_sub(status.context_used);
        let mut text = String::new();
        if !compact {
            text.push_str(&context_meter(fraction, 12));
            text.push(' ');
        }
        text.push_str(&paint(tone, &format!("{pct}%")));
        text.push_str(&paint(
            (120, 128, 148),
            &format!(
                " · {}/{} · {} left",
                models::short(status.context_used),
                models::short(status.context_window),
                models::short(left)
            ),
        ));
        parts.push(text);
    }
    if status.cost > 0.0 {
        parts.push(pill(
            (22, 54, 38),
            (134, 239, 172),
            &models::money(status.cost),
        ));
    }
    parts.join(" ")
}

fn contextual_hint(state: &State) -> Option<String> {
    match state.modal {
        Some(Modal::Pick(_)) => {
            return Some("↑↓ move · ⏎ select · type to filter · esc cancel".into());
        }
        Some(Modal::Ask { .. }) => return Some("⏎ answer · esc cancel".into()),
        None => {}
    }
    if command_matches(state).is_some() {
        Some("↑↓ move · tab complete · ⏎ run · esc clear".into())
    } else if state.busy.is_some() {
        Some("⏎ steer · tab queue · ctrl-o details · esc interrupt".into())
    } else if state.quit_armed {
        Some("press ctrl-c again to quit".into())
    } else {
        None
    }
}

/// The commands the typed `/word` could still become, shown as the user types.
struct MenuItem {
    name: std::borrow::Cow<'static, str>,
    about: std::borrow::Cow<'static, str>,
}

fn command_matches(state: &State) -> Option<Vec<MenuItem>> {
    if state.modal.is_some() || !matches!(state.input.first(), Some('/' | '@')) {
        return None;
    }
    let typed: String = state.input.iter().collect();
    if typed.contains(char::is_whitespace) {
        return None;
    }
    if typed.starts_with('@') && !state.agents.is_empty() {
        let mut items = Vec::new();
        for row in &state.agents {
            let name = format!("@{}", row["name"].as_str()?);
            if name.starts_with(&typed) {
                items.push(MenuItem {
                    name: name.into(),
                    about: crate::deck::summary(row).into(),
                });
            }
        }
        if "@all".starts_with(&typed) {
            items.push(MenuItem {
                name: "@all".into(),
                about: "message all active agents".into(),
            });
        }
        return (!items.is_empty()).then_some(items);
    }
    let matches: Vec<_> = state
        .commands
        .iter()
        .filter(|c| c.name.starts_with(&typed))
        .map(|c| MenuItem {
            name: c.name.into(),
            about: c.about.into(),
        })
        .collect();
    (!matches.is_empty()).then_some(matches)
}

fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn visible_width(styled: &str) -> usize {
    let mut plain = String::with_capacity(styled.len());
    let mut chars = styled.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                // CSI: ESC [ params final-byte
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if c.is_ascii_alphabetic() {
                            break;
                        }
                    }
                }
                // OSC: ESC ] ... (BEL or ESC \)
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else {
            plain.push(c);
        }
    }
    ui::display_width(&plain)
}

fn read_keys(term: &'static Term, tx: mpsc::Sender<Submit>) {
    while !term.exiting.load(Ordering::SeqCst) {
        match event::poll(Duration::from_millis(80)) {
            Ok(true) => match event::read() {
                Ok(Event::Key(key)) if key.kind != KeyEventKind::Release => {
                    let (submit, full_redraw) = handle_key(term, key);
                    if full_redraw {
                        redraw_full(term);
                    } else {
                        redraw(term, "");
                    }
                    let live = lock(term).live_run.take();
                    if let Some(command) = live {
                        // Off the key thread: a live command may open a picker and wait on keys.
                        std::thread::spawn(move || crate::repl::run_live(&command));
                    }
                    if let Some(submit) = submit {
                        let exit = matches!(submit, Submit::Exit);
                        let _ = tx.send(submit);
                        if exit {
                            return;
                        }
                    }
                }
                Ok(Event::Paste(text)) => {
                    if let Some(message) = text.strip_prefix("__xctx_agent__:") {
                        if let Some(cmd) = parse_xctx_agent_paste(message) {
                            crate::repl::agent_notice(crate::deck::command(&cmd));
                        }
                        continue;
                    }
                    if let Some(message) = text.strip_prefix("__xctx_input__:") {
                        input_message(&mut lock(term), message);
                        redraw(term, "");
                        continue;
                    }
                    if let Some(message) = text.strip_prefix("__xctx_action__:") {
                        harness_action(term, message);
                        continue;
                    }
                    if let Some(message) = text.strip_prefix("__xctx_widget__:") {
                        widget_click(term, message);
                        continue;
                    }
                    if let Some(id) = text.strip_prefix("__xctx_toggle__:") {
                        let id = id.trim();
                        let mut toggled = false;
                        {
                            let mut state = lock(term);
                            for entry in &mut state.transcript {
                                if let TranscriptEntry::Collapsible {
                                    id: entry_id, open, ..
                                } = entry
                                    && entry_id == id
                                {
                                    *open = !*open;
                                    toggled = true;
                                }
                            }
                        }
                        if toggled {
                            redraw_full(term);
                        }
                        continue;
                    }
                    let mut state = lock(term);
                    if state.modal.is_none()
                        && let Some(imgs) = crate::image::parse_pasted_paths(&text)
                    {
                        state.images.extend(imgs);
                    } else {
                        for c in text.replace("\r\n", "\n").replace('\r', "\n").chars() {
                            insert(&mut state, c);
                        }
                    }
                    drop(state);
                    redraw(term, "");
                }
                Ok(Event::Resize(..)) => redraw(term, ""),
                Ok(Event::Mouse(m)) => {
                    if m.kind == MouseEventKind::Down(MouseButton::Left) {
                        click(term, usize::from(m.row), usize::from(m.column));
                    }
                }
                Ok(_) => {}
                Err(_) => return,
            },
            Ok(false) => {
                let animate = {
                    let mut state = lock(term);
                    state.frame += 1;
                    state.busy.is_some()
                        || (!in_xctx()
                            && state
                                .agents
                                .iter()
                                .any(|a| a["state"].as_str() == Some("running")))
                };
                poll_widgets(term);
                poll_agents(term);
                if animate {
                    redraw(term, "");
                }
            }
            Err(_) => return,
        }
    }
}

/// Parses `__xctx_agent__:` paste payloads. Only `stop` with a valid UUID is accepted.
fn parse_xctx_agent_paste(message: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(message.trim()).ok()?;
    let action = value["action"].as_str()?;
    let id = value["id"].as_str()?;
    (action == "stop" && uuid::Uuid::parse_str(id).is_ok()).then(|| format!("stop {id}"))
}

/// Removes the selected text, if any; `true` when something was selected.
fn take_selection(state: &mut State) -> bool {
    let len = state.input.len();
    let Some(anchor) = state.anchor.take().map(|a| a.min(len)) else {
        return false;
    };
    let cursor = state.cursor.min(len);
    if anchor == cursor {
        return false;
    }
    let (start, end) = (anchor.min(cursor), anchor.max(cursor));
    state.input.drain(start..end);
    state.cursor = start;
    state.browsing = None;
    true
}

/// `__xctx_input__:{"cursor":C,"anchor":A}` places the caret and selection (char indexes, clamped);
/// `{"cut":true}` deletes the selection (xctx has already copied it).
fn input_message(state: &mut State, message: &str) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(message.trim()) else {
        return;
    };
    let len = state.input.len();
    if v["cut"].as_bool() == Some(true) {
        take_selection(state);
        return;
    }
    // The ✕ on an attached image's chip in xctx's composer.
    if let Some(n) = v["remove_image"].as_u64() {
        if (n as usize) < state.images.len() {
            state.images.remove(n as usize);
        }
        return;
    }
    if let Some(cursor) = v["cursor"].as_u64() {
        state.cursor = (cursor as usize).min(len);
        state.anchor = v["anchor"]
            .as_u64()
            .map(|a| (a as usize).min(len))
            .filter(|&a| a != state.cursor);
    }
}

fn insert(state: &mut State, c: char) {
    take_selection(state);
    let at = state.cursor;
    state.input.insert(at, c);
    state.cursor += 1;
    state.browsing = None;
}

fn handle_key(term: &Term, key: KeyEvent) -> (Option<Submit>, bool) {
    let mut guard = lock(term);
    let state = &mut *guard;
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let busy = state.busy.is_some();
    let cancel_key =
        key.code == KeyCode::Esc || (ctrl && matches!(key.code, KeyCode::Char('c' | 'd')));
    if !(ctrl && key.code == KeyCode::Char('c')) {
        state.quit_armed = false;
    }
    if state.modal.is_some() && cancel_key {
        answer_with(term, state, None);
        return (None, false);
    }
    if let Some(Modal::Pick(picker)) = &mut state.modal {
        let shown = picker.filtered(&state.input.iter().collect::<String>());
        // Left/Right also step while nothing is typed, so a horizontal scale (thinking level)
        // can be driven the way it reads; once filtering, they move the caret instead.
        let filtering = !state.input.is_empty();
        let step = match key.code {
            KeyCode::Up => -1,
            KeyCode::Down => 1,
            KeyCode::Left if !filtering => -1,
            KeyCode::Right if !filtering => 1,
            KeyCode::PageUp => -(PICKER_ROWS as isize),
            KeyCode::PageDown => PICKER_ROWS as isize,
            _ => 0,
        };
        let last = shown.len().saturating_sub(1) as isize;
        picker.index = (picker.index as isize + step).clamp(0, last) as usize;
        match key.code {
            KeyCode::Enter => {
                if let Some(id) = shown
                    .get(picker.index)
                    .map(|&i| picker.choices[i].id.clone())
                {
                    answer_with(term, state, Some(id));
                }
            }
            KeyCode::Backspace => {
                picker.index = 0;
                backspace(state);
            }
            KeyCode::Char(c) if !ctrl => {
                picker.index = 0;
                insert(state, c);
            }
            _ => {}
        }
        return (None, false);
    }
    if state.modal.is_some() {
        match key.code {
            KeyCode::Enter if !alt && !key.modifiers.contains(KeyModifiers::SHIFT) => {
                let text: String = state.input.iter().collect();
                answer_with(term, state, Some(text.trim().to_owned()));
                return (None, false);
            }
            KeyCode::Tab | KeyCode::Up | KeyCode::Down => return (None, false),
            _ => {}
        }
    }
    if let Some(items) = command_matches(state) {
        let (_, index) = menu_window(state, items.len());
        let pick = |state: &mut State, with_space: bool| {
            state.input.clear();
            state.input.extend(items[index].name.chars());
            if with_space {
                state.input.push(' ');
            }
            state.cursor = state.input.len();
        };
        match key.code {
            KeyCode::Up => {
                state.menu_index = (index + items.len() - 1) % items.len();
                return (None, false);
            }
            KeyCode::Down => {
                state.menu_index = (index + 1) % items.len();
                return (None, false);
            }
            KeyCode::Tab => {
                pick(state, true);
                state.menu_index = 0;
                return (None, false);
            }
            // Enter runs the highlighted command; the shared Enter path below submits it.
            KeyCode::Enter if !alt && !key.modifiers.contains(KeyModifiers::SHIFT) => {
                if items[index].name.starts_with('@') {
                    pick(state, true);
                    state.menu_index = 0;
                    return (None, false);
                }
                pick(state, false);
            }
            _ => {}
        }
    }
    state.menu_index = 0;
    // Shift+arrows/Home/End extend the selection; any other key ends it (edits consume it first).
    let extending = key.modifiers.contains(KeyModifiers::SHIFT)
        && (matches!(
            key.code,
            KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End
        ) || (alt && matches!(key.code, KeyCode::Char('B' | 'F'))));
    if extending && state.anchor.is_none() {
        state.anchor = Some(state.cursor);
    }
    let outcome = edit_key(term, state, key, ctrl, alt, busy);
    if !extending || state.anchor == Some(state.cursor) {
        state.anchor = None;
    }
    outcome
}

/// The prompt-editing keys (everything once modals and menus had their turn).
fn edit_key(
    term: &Term,
    state: &mut State,
    key: KeyEvent,
    ctrl: bool,
    alt: bool,
    busy: bool,
) -> (Option<Submit>, bool) {
    let exit = || {
        term.exiting.store(true, Ordering::SeqCst);
        crate::interrupt::cancel();
        (Some(Submit::Exit), false)
    };
    match key.code {
        KeyCode::Char('o') if ctrl => {
            state.expanded = !state.expanded;
            let open = state.expanded;
            for entry in &mut state.transcript {
                if let TranscriptEntry::Collapsible {
                    open: entry_open, ..
                } = entry
                {
                    *entry_open = open;
                }
            }
            return (None, true);
        }
        KeyCode::Char('v') if ctrl => match crate::image::from_clipboard() {
            Ok(Some(img)) => state.images.push(img),
            Ok(None) => state.flash = Some(("no image on clipboard".into(), Instant::now())),
            Err(err) => state.flash = Some((format!("paste image: {err}"), Instant::now())),
        },
        KeyCode::Char('c') if ctrl => {
            if busy {
                crate::interrupt::cancel();
            } else if !state.input.is_empty() || !state.images.is_empty() {
                clear_input(state);
                state.images.clear();
            } else if state.quit_armed {
                return exit();
            } else {
                state.quit_armed = true;
            }
        }
        KeyCode::Char('d') if ctrl => {
            if state.input.is_empty() && state.images.is_empty() {
                return exit();
            }
            delete(state);
        }
        KeyCode::Char('a') if ctrl => state.cursor = 0,
        KeyCode::Home => state.cursor = 0,
        KeyCode::Char('e') if ctrl => state.cursor = state.input.len(),
        KeyCode::End => state.cursor = state.input.len(),
        KeyCode::Char('u') if ctrl => {
            let at = state.cursor;
            state.input.drain(..at);
            state.cursor = 0;
        }
        KeyCode::Char('w') if ctrl => delete_word(state),
        KeyCode::Char('j') if ctrl => insert(state, '\n'),
        KeyCode::Enter if alt || key.modifiers.contains(KeyModifiers::SHIFT) => insert(state, '\n'),
        KeyCode::Enter => {
            let text: String = state.input.iter().collect();
            let text = text.trim().to_owned();
            // Steer and queue carry text only, so mid-turn images stay for the next send.
            if text.is_empty() && (busy || state.images.is_empty()) {
                // Enter on an empty idle composer resumes a queue paused by an interrupt.
                let next = if busy { None } else { resume_queue(state) };
                return (
                    next.map(|text| {
                        Submit::Prompt(PromptInput {
                            text,
                            images: Vec::new(),
                        })
                    }),
                    false,
                );
            }
            clear_input(state);
            let images = if busy {
                Vec::new()
            } else {
                std::mem::take(&mut state.images)
            };
            // An inline `/key <provider> <key>` must not be saved to the history file.
            if !text.is_empty()
                && state.history.last() != Some(&text)
                && crate::repl::mask_key(&text) == text
            {
                state.history.push(text.clone());
            }
            if !state.agents.is_empty() && text.starts_with('@') && images.is_empty() {
                state.live_run = Some(text);
                return (None, false);
            }
            if !busy {
                state.queue_paused = false;
                return (Some(Submit::Prompt(PromptInput { text, images })), false);
            }
            // Live commands run now; the rest wait for the turn to finish.
            if text.starts_with('/') {
                let name = text.split_whitespace().next().unwrap_or("");
                if state.commands.iter().any(|c| c.name == name && c.live) {
                    state.live_run = Some(text);
                } else {
                    let message = format!("{name} queued · runs when this turn ends");
                    state.flash = Some((message, Instant::now()));
                    state.queue.push_back(text);
                }
            } else if !text.is_empty() {
                state.steer.push(text);
            }
        }
        KeyCode::Tab => {
            let text: String = state.input.iter().collect();
            if busy && !text.trim().is_empty() {
                clear_input(state);
                state.queue.push_back(text.trim().to_owned());
            }
        }
        KeyCode::Esc => {
            if busy {
                crate::interrupt::cancel();
            } else {
                clear_input(state);
                state.images.clear();
            }
        }
        KeyCode::Backspace if !alt => {
            if state.input.is_empty() && !state.images.is_empty() {
                state.images.pop();
            } else if !take_selection(state) {
                backspace(state);
            }
        }
        KeyCode::Delete => {
            if !take_selection(state) {
                delete(state);
            }
        }
        // Option+←/→ (also sent as ⌥b / ⌥f) move by word, as in every macOS text field.
        KeyCode::Left if alt => state.cursor = word_left(&state.input, state.cursor),
        KeyCode::Right if alt => state.cursor = word_right(&state.input, state.cursor),
        KeyCode::Char('b' | 'B') if alt => state.cursor = word_left(&state.input, state.cursor),
        KeyCode::Char('f' | 'F') if alt => state.cursor = word_right(&state.input, state.cursor),
        KeyCode::Backspace if alt => {
            if !take_selection(state) {
                delete_word(state);
            }
        }
        KeyCode::Left => state.cursor = state.cursor.saturating_sub(1),
        KeyCode::Right => state.cursor = (state.cursor + 1).min(state.input.len()),
        KeyCode::Up => {
            if state.history.is_empty() {
                return (None, false);
            }
            let index = match state.browsing {
                None => {
                    state.draft = state.input.clone();
                    state.history.len() - 1
                }
                Some(index) => index.saturating_sub(1),
            };
            state.browsing = Some(index);
            state.input = state.history[index].chars().collect();
            state.cursor = state.input.len();
        }
        KeyCode::Down => {
            if let Some(index) = state.browsing {
                if index + 1 < state.history.len() {
                    state.browsing = Some(index + 1);
                    state.input = state.history[index + 1].chars().collect();
                } else {
                    state.browsing = None;
                    state.input = std::mem::take(&mut state.draft);
                }
                state.cursor = state.input.len();
            }
        }
        KeyCode::Char(c) if !ctrl => insert(state, c),
        _ => {}
    }
    (None, false)
}

fn backspace(state: &mut State) {
    if state.cursor > 0 {
        state.cursor -= 1;
        let at = state.cursor;
        state.input.remove(at);
    }
}

fn delete(state: &mut State) {
    if state.cursor < state.input.len() {
        let at = state.cursor;
        state.input.remove(at);
    }
}

fn clear_input(state: &mut State) {
    state.input.clear();
    state.cursor = 0;
    state.anchor = None;
    state.browsing = None;
}

/// The start of the word before `at` (skipping the spaces before it).
fn word_left(input: &[char], mut at: usize) -> usize {
    while at > 0 && !input[at - 1].is_alphanumeric() {
        at -= 1;
    }
    while at > 0 && input[at - 1].is_alphanumeric() {
        at -= 1;
    }
    at
}

/// The end of the word after `at`.
fn word_right(input: &[char], mut at: usize) -> usize {
    while at < input.len() && !input[at].is_alphanumeric() {
        at += 1;
    }
    while at < input.len() && input[at].is_alphanumeric() {
        at += 1;
    }
    at
}

fn delete_word(state: &mut State) {
    let mut start = state.cursor;
    while start > 0 && state.input[start - 1].is_whitespace() {
        start -= 1;
    }
    while start > 0 && !state.input[start - 1].is_whitespace() {
        start -= 1;
    }
    let end = state.cursor;
    state.input.drain(start..end);
    state.cursor = start;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(text: &str) -> State {
        let mut state = State::default();
        for c in text.chars() {
            insert(&mut state, c);
        }
        state
    }

    #[test]
    fn a_selection_is_replaced_by_typing_and_removed_by_cut_or_backspace() {
        let mut state = typed("hello brave world");
        input_message(&mut state, r#"{"cursor":11,"anchor":6}"#);
        assert_eq!((state.cursor, state.anchor), (11, Some(6)));
        insert(&mut state, 'n');
        assert_eq!(state.input.iter().collect::<String>(), "hello n world");
        assert_eq!(state.anchor, None);
        input_message(&mut state, r#"{"cursor":99,"anchor":0}"#);
        assert_eq!(state.cursor, state.input.len(), "clamped");
        input_message(&mut state, r#"{"cut":true}"#);
        assert!(state.input.is_empty());
        let mut state = typed("abc");
        input_message(&mut state, r#"{"cursor":1}"#);
        assert_eq!((state.cursor, state.anchor), (1, None));
        input_message(&mut state, r#"{"cursor":2,"anchor":2}"#);
        assert_eq!(state.anchor, None, "an empty selection is none");
        input_message(&mut state, "not json");
        assert_eq!(state.cursor, 2);
    }

    #[test]
    fn option_arrows_move_by_word() {
        let input: Vec<char> = "fix the  parser, now".chars().collect();
        assert_eq!(word_left(&input, input.len()), 17);
        assert_eq!(word_left(&input, 17), 9);
        assert_eq!(word_right(&input, 0), 3);
        assert_eq!(word_right(&input, 3), 7);
        assert_eq!(word_right(&input, 15), input.len());
    }

    #[test]
    fn the_composer_sequence_carries_the_anchor() {
        let mut state = typed("abc");
        assert!(format_xctx_composer(&state).ends_with("\x1f\x07"));
        input_message(&mut state, r#"{"cursor":3,"anchor":1}"#);
        assert!(format_xctx_composer(&state).ends_with("\x1f1\x07"));
    }

    #[test]
    fn clicks_map_to_panel_actions() {
        use widgets::Hit;
        let hits = [
            (Hit::Title(0), Some(30)),
            (Hit::Item(0, 0), None),
            (Hit::Item(0, 1), None),
            (Hit::None, None),
        ];
        assert_eq!(hit_test(10, 5, 10, &hits), Some(ClickAction::Toggle(0)));
        assert_eq!(hit_test(10, 29, 10, &hits), Some(ClickAction::Remove(0)));
        assert_eq!(hit_test(10, 28, 10, &hits), Some(ClickAction::Toggle(0)));
        assert_eq!(hit_test(12, 0, 10, &hits), Some(ClickAction::Cycle(0, 1)));
        assert_eq!(hit_test(13, 0, 10, &hits), None);
        assert_eq!(hit_test(14, 0, 10, &hits), None); // the hairline or below
        assert_eq!(hit_test(9, 0, 10, &hits), None); // above the panel
    }

    #[test]
    fn resuming_a_paused_queue_takes_the_next_item() {
        let mut state = State {
            queue: vec!["/model".to_owned(), "later".to_owned()].into(),
            queue_paused: true,
            ..State::default()
        };
        assert_eq!(resume_queue(&mut state).as_deref(), Some("/model"));
        assert!(!state.queue_paused);
        assert_eq!(state.queue.len(), 1);
    }

    #[test]
    fn visible_width_skips_escapes() {
        assert_eq!(visible_width("\x1b[1;38;5;141mab\x1b[0mc"), 3);
        assert_eq!(visible_width(&action_link("xctx://toggle", "▸ details")), 9);
    }

    #[test]
    fn held_commands_are_not_joined_into_a_prompt() {
        let held = |items: &[&str]| split_held(items.iter().map(|s| s.to_string()).collect());
        assert_eq!(held(&["a", "b"]), ("a\nb".into(), vec![]));
        assert_eq!(
            held(&["a", "/model x", "b"]),
            ("a".into(), vec!["/model x".into(), "b".into()])
        );
        assert_eq!(held(&["/clear", "a"]), ("/clear".into(), vec!["a".into()]));
    }

    fn commands() -> Vec<CommandInfo> {
        ["/help", "/login", "/key", "/model"]
            .into_iter()
            .map(|name| CommandInfo {
                name,
                about: "",
                live: name == "/help",
            })
            .collect()
    }

    fn names(state: &State) -> Vec<String> {
        command_matches(state)
            .unwrap()
            .into_iter()
            .map(|c| c.name.into_owned())
            .collect()
    }

    #[test]
    fn mentions_only_suggest_agents_on_this_deck() {
        let mut state = State {
            input: vec!['@'],
            ..State::default()
        };
        assert!(command_matches(&state).is_none());
        state
            .agents
            .push(serde_json::json!({"name":"mint","state":"running"}));
        assert_eq!(names(&state), ["@mint", "@all"]);
        state.input.push('m');
        assert_eq!(names(&state), ["@mint"]);
    }

    #[test]
    fn typing_a_slash_lists_the_matching_commands() {
        let mut state = State {
            commands: commands(),
            ..State::default()
        };
        state.input = "/".chars().collect();
        assert_eq!(names(&state), ["/help", "/login", "/key", "/model"]);
        state.input = "/l".chars().collect();
        assert_eq!(names(&state), ["/login"]);
        state.input = "/x".chars().collect();
        assert!(command_matches(&state).is_none());
        state.input = "/key sk".chars().collect();
        assert!(command_matches(&state).is_none());
        state.input = "fix /key".chars().collect();
        assert!(command_matches(&state).is_none());
    }

    #[test]
    fn menu_arrows_wrap_and_enter_runs_the_selection() {
        use crossterm::event::KeyEvent;
        let term = Term {
            state: Mutex::new(State {
                commands: commands(),
                ..State::default()
            }),
            exiting: AtomicBool::new(false),
            answer: Mutex::new(None),
            submit: Mutex::new(None),
            live_pickers: Mutex::new(Vec::new()),
        };
        lock(&term).input = "/".chars().collect();
        handle_key(&term, KeyEvent::from(KeyCode::Up)); // wraps to the last row
        assert_eq!(lock(&term).menu_index, 3);
        let (submit, _) = handle_key(&term, KeyEvent::from(KeyCode::Enter));
        match submit {
            Some(Submit::Prompt(p)) => assert_eq!(p.text, "/model"),
            _ => panic!("expected the highlighted command"),
        }
    }

    #[test]
    fn live_commands_run_mid_turn_and_others_queue() {
        use crossterm::event::KeyEvent;
        let term = Term {
            state: Mutex::new(State {
                commands: commands(),
                busy: Some(("work".into(), Instant::now())),
                ..State::default()
            }),
            exiting: AtomicBool::new(false),
            answer: Mutex::new(None),
            submit: Mutex::new(None),
            live_pickers: Mutex::new(Vec::new()),
        };
        for text in ["/help", "/model"] {
            lock(&term).input = text.chars().collect();
            handle_key(&term, KeyEvent::from(KeyCode::Enter));
        }
        let state = lock(&term);
        assert_eq!(state.live_run.as_deref(), Some("/help"));
        assert_eq!(state.queue, ["/model"]);
        assert!(state.flash.is_some());
    }

    #[test]
    fn status_bar_formats_model_context_cost_and_branch() {
        let state = State {
            status: Status {
                model: "cursor/claude-sonnet-5".into(),
                thinking: "high".into(),
                context_used: 24_000,
                context_window: 200_000,
                cost: 0.0123,
                branch: Some("main".into()),
            },
            ..State::default()
        };
        let line = format_footer(&state, 120);
        assert!(line.contains("claude-sonnet-5"), "{line}");
        assert!(line.contains("◈") && line.contains("high"), "{line}");
        assert_eq!(
            (line.matches('▰').count(), line.matches('▱').count()),
            (4, 2),
            "{line}"
        );
        assert!(line.contains("█") && line.contains("░"), "{line}");
        assert!(line.contains("176k left"), "{line}");
        assert!(line.contains("12%"), "{line}");
        assert!(line.contains("24k/200k"), "{line}");
        assert!(line.contains("$0.0123"), "{line}");
        assert!(line.contains("⎇ main"), "{line}");
        assert!(line.contains("xctx://toggle"), "{line}");
        assert!(line.contains("▸ details"), "{line}");
    }

    #[test]
    fn xctx_picker_emits_windowed_osc_and_clears_when_inactive() {
        let mut state = State::default();
        assert_eq!(format_xctx_picker(&mut state), "\x1b]7772;picker\x07");

        state.modal = Some(Modal::Pick(Picker {
            title: "Select model".into(),
            choices: vec![
                Choice {
                    id: "cursor/auto-smart".into(),
                    label: "cursor/auto-smart".into(),
                    note: "✓ 300k".into(),
                },
                Choice {
                    id: "cursor/grok-4.7".into(),
                    label: "cursor/grok-4.7".into(),
                    note: "✓ 256k · current".into(),
                },
            ],
            index: 1,
        }));
        let seq = format_xctx_picker(&mut state);
        assert!(seq.starts_with("\x1b]7772;picker\x1fSelect model\x1f2\x1f2\x1f0\x1f0\x1f"));
        let payload = seq
            .trim_start_matches("\x1b]7772;")
            .trim_end_matches('\x07');
        let encoded = payload.rsplit('\x1f').next().unwrap();
        let decoded = String::from_utf8(STANDARD.decode(encoded).unwrap()).unwrap();
        assert_eq!(
            decoded,
            "0\tcursor/auto-smart\t✓ 300k\n1\tcursor/grok-4.7\t✓ 256k · current\n"
        );
    }

    #[test]
    fn xctx_agent_paste_accepts_stop_only() {
        let id = "123e4567-e89b-12d3-a456-426614174000";
        assert_eq!(
            parse_xctx_agent_paste(&format!(r#"{{"action":"stop","id":"{id}"}}"#)),
            Some(format!("stop {id}"))
        );
        assert_eq!(
            parse_xctx_agent_paste(&format!(r#"{{"action":"merge","id":"{id}"}}"#)),
            None
        );
        assert_eq!(
            parse_xctx_agent_paste(&format!(r#"{{"action":"discard","id":"{id}"}}"#)),
            None
        );
        assert_eq!(
            parse_xctx_agent_paste(r#"{"action":"stop","id":"not-a-uuid"}"#),
            None
        );
        assert_eq!(parse_xctx_agent_paste("invalid"), None);
    }

    #[test]
    fn user_turn_wraps_narrow_lines_without_trailing_spaces_and_supports_plain_fallback() {
        let plain = format_user_turn_with(
            "please inspect the parser and fix edge cases",
            &["[image 1]".into()],
            28,
            false,
            None,
        );
        assert!(!plain.contains("\x1b["), "{plain:?}");
        assert!(plain.contains("  | [image 1]\n"), "{plain}");
        for line in plain.lines() {
            assert_eq!(line, line.trim_end(), "no trailing spaces: {line:?}");
            assert!(ui::display_width(line) <= 28, "fits narrow width: {line:?}");
        }

        let colored = format_user_turn_with("fix bug", &[], 60, true, Some("EDIT_LINK"));
        assert!(colored.contains("┃"), "{colored}");
        assert!(colored.contains("fix bug"), "{colored}");
        assert!(colored.contains("EDIT_LINK"), "{colored}");
    }

    #[test]
    fn live_thinking_is_collapsed_by_default_and_expands_on_toggle() {
        let thought = "step one: read file\nstep two: check tests\nstep three: edit";
        let collapsed = format_live_thinking(thought, false, 60, false);
        assert_eq!(collapsed.len(), 1);
        assert!(
            collapsed[0].contains("▸ Thinking · 3 lines"),
            "{collapsed:?}"
        );
        assert!(collapsed[0].contains("step three: edit"), "{collapsed:?}");
        assert!(!collapsed[0].contains("\x1b["));

        let expanded = format_live_thinking(thought, true, 60, false);
        assert_eq!(expanded.len(), 4);
        assert!(expanded[0].contains("▾ Thinking · 3 lines"));
        assert!(expanded[1].contains("| step one: read file"));
    }

    #[test]
    fn plain_terminal_agent_strip_renders_states_coding_narrow_and_plain_fallback() {
        let agents = vec![
            serde_json::json!({
                "id": "123e4567-e89b-12d3-a456-426614174000",
                "name": "mint",
                "state": "running",
                "coding": true,
                "cost": 0.0123,
                "task": "refactor parser and add unit tests"
            }),
            serde_json::json!({
                "id": "123e4567-e89b-12d3-a456-426614174001",
                "name": "sky",
                "state": "needs-you",
                "coding": false,
                "cost": 0.0,
                "task": "Should we keep legacy fallback?"
            }),
        ];
        let rows = format_plain_agents(&agents, 0, 80, false);
        assert_eq!(rows.len(), 3);
        assert!(!rows.join("\n").contains("\x1b["));
        assert!(
            rows[0].contains("Deck · 2 agents (1 running, 1 needs-you)"),
            "{rows:?}"
        );
        assert!(
            rows[1].contains("@mint [code]") && rows[1].contains("$0.0123"),
            "{rows:?}"
        );
        assert!(
            rows[2].contains("! @sky") && rows[2].contains("needs-you"),
            "{rows:?}"
        );

        let narrow = format_plain_agents(&agents, 0, 40, false);
        for row in &narrow {
            assert!(ui::display_width(row) <= 40, "narrow row overflow: {row:?}");
        }
    }
}
