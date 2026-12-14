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

use crate::{image::ImageAttachment, models};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    terminal,
};
use hypo_core::ui;
use std::{
    collections::VecDeque,
    io::{self, Write},
    sync::{
        Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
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
}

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
    let _ = io::stdout().write_all(b"\x1b[?2004l\x1b[?25h");
    let _ = io::stdout().flush();
    let _ = terminal::disable_raw_mode();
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
        "\x1b]7772;composer\x1f{encoded}\x1f{}\x1f{secret}\x1f{}\x1f{}\x1f{images}\x1f{}\x07",
        state.cursor,
        clean_field(&hint),
        clean_field(&modal_title),
        clean_field(flash),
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
            clean_field(item.about)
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
    for text in &state.steer {
        let body = ui::fit(&flat(text), line_cols.saturating_sub(12));
        line(
            buf,
            format!("  {} {}  {}", ui::accent("↳"), ui::dim("steer"), body),
        );
    }
    for text in &state.queue {
        let body = ui::fit(&flat(text), line_cols.saturating_sub(13));
        line(
            buf,
            format!(
                "  {} {}  {}",
                ui::dim("⇥"),
                ui::dim("queued"),
                ui::dim(&body)
            ),
        );
    }
    if let Some(thinking) = &state.thinking {
        let lines: Vec<&str> = thinking.lines().filter(|l| !l.trim().is_empty()).collect();
        let count = lines.len();
        let meta = format!("{count} line{}", if count == 1 { "" } else { "s" });
        let header = format!(
            "{} {} {}",
            fg_rgb(108, 118, 138, "▾"),
            fg_rgb(156, 163, 176, "Thinking"),
            fg_rgb(104, 114, 132, &format!("· {meta}"))
        );
        line(buf, format!("  {}", action_link("xctx://toggle", &header)));
        let max_show = 12;
        let start = lines.len().saturating_sub(max_show);
        if start > 0 {
            line(
                buf,
                format!(
                    "  {} {}",
                    fg_rgb(52, 58, 72, "│"),
                    fg_rgb(104, 114, 132, &format!("… {start} earlier lines"))
                ),
            );
        }
        for tline in &lines[start..] {
            line(
                buf,
                format!(
                    "  {} {}",
                    fg_rgb(52, 58, 72, "│"),
                    fg_rgb(132, 142, 162, &ui::fit(tline, line_cols.saturating_sub(4)))
                ),
            );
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
            let name = ui::pad(item.name, name_cols);
            let about = ui::fit(item.about, line_cols.saturating_sub(name_cols + 6));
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
    std::env::var_os("NO_COLOR").is_none()
}

pub(crate) fn fg_rgb(r: u8, g: u8, b: u8, text: &str) -> String {
    if color_on() {
        format!("\x1b[38;2;{r};{g};{b}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

pub(crate) fn hairline(cols: usize) -> String {
    fg_rgb(52, 58, 72, &"─".repeat(cols))
}

/// Format a user prompt as a crisp left-railed slab block aligned with the transcript.
pub(crate) fn format_user_turn(text: &str, badges: &[String]) -> String {
    let width = ui::width().saturating_sub(4).max(20);
    let mut out = String::from("\n");
    let rail = fg_rgb(46, 168, 255, "┃");
    if !badges.is_empty() {
        let joined = badges.join("  ");
        out.push_str(&format!("  {rail} {}\n", fg_rgb(103, 210, 232, &joined)));
    }
    for raw in text.lines() {
        if color_on() {
            let pad = width.saturating_sub(ui::display_width(raw) + 2);
            out.push_str(&format!(
                "  \x1b[48;2;28;32;41m\x1b[38;2;46;168;255m┃\x1b[0m\x1b[48;2;28;32;41m\x1b[1;38;2;232;236;244m {raw}{}\x1b[0m\n",
                " ".repeat(pad.min(width))
            ));
        } else {
            out.push_str(&format!("  | {raw}\n"));
        }
    }
    if text.is_empty() && badges.is_empty() {
        return String::new();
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
fn command_matches(state: &State) -> Option<Vec<CommandInfo>> {
    if state.modal.is_some() {
        return None;
    }
    let typed: String = state.input.iter().collect();
    if !typed.starts_with('/') || typed.contains(char::is_whitespace) {
        return None;
    }
    let matches: Vec<CommandInfo> = state
        .commands
        .iter()
        .copied()
        .filter(|c| c.name.starts_with(&typed))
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
                Ok(_) => {}
                Err(_) => return,
            },
            Ok(false) => {
                let busy = {
                    let mut state = lock(term);
                    state.frame += 1;
                    state.busy.is_some()
                };
                if busy {
                    redraw(term, "");
                }
            }
            Err(_) => return,
        }
    }
}

fn insert(state: &mut State, c: char) {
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
    let exit = || {
        term.exiting.store(true, Ordering::SeqCst);
        crate::interrupt::cancel();
        (Some(Submit::Exit), false)
    };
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
            let mut name = items[index].name.to_owned();
            if with_space {
                name.push(' ');
            }
            state.input = name.chars().collect();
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
                pick(state, false);
            }
            _ => {}
        }
    }
    state.menu_index = 0;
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
        KeyCode::Backspace => {
            if state.input.is_empty() && !state.images.is_empty() {
                state.images.pop();
            } else {
                backspace(state);
            }
        }
        KeyCode::Delete => delete(state),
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
    state.browsing = None;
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

    fn names(state: &State) -> Vec<&'static str> {
        command_matches(state)
            .unwrap()
            .iter()
            .map(|c| c.name)
            .collect()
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
}
