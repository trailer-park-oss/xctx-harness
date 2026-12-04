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

pub enum Submit {
    Prompt(String),
    Exit,
}

const PROMPT: &str = "❯ ";

#[derive(Default)]
struct State {
    /// Styled output after the last newline; shown in the live area until its line ends.
    pending: String,
    input: Vec<char>,
    cursor: usize,
    history: Vec<String>,
    browsing: Option<usize>,
    draft: Vec<char>,
    steer: Vec<String>,
    queue: VecDeque<String>,
    busy: Option<(String, Instant)>,
    frame: usize,
    /// Rows from the top of the live area to the cursor, for erasing it.
    rows_above_cursor: usize,
    quit_armed: bool,
    commands: Vec<&'static str>,
    /// A question (`ask`) or picker (`select`) waiting for an answer.
    modal: Option<Modal>,
}

enum Modal {
    /// The input line is the answer; a `secret` one is masked.
    Ask { question: String, secret: bool },
    /// The input line filters the choices.
    Pick(Picker),
}

/// One row of a picker: `id` is returned, `label` and `note` are shown.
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

struct Term {
    state: Mutex<State>,
    exiting: AtomicBool,
    answer: Mutex<Option<mpsc::Sender<Option<String>>>>,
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
    commands: Vec<&'static str>,
) -> io::Result<mpsc::Receiver<Submit>> {
    let term = TERM.get_or_init(|| Term {
        state: Mutex::new(State::default()),
        exiting: AtomicBool::new(false),
        answer: Mutex::new(None),
    });
    {
        let mut state = lock(term);
        state.history = history;
        state.commands = commands;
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
    std::thread::spawn(move || read_keys(term, tx));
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
    let _ = io::stdout().write_all(buf.as_bytes());
    restore();
    state.history.clone()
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
    {
        let mut state = lock(term);
        state.busy = label.map(|label| {
            let since = state
                .busy
                .as_ref()
                .map_or_else(Instant::now, |(_, since)| *since);
            (label.to_owned(), since)
        });
    }
    redraw(term, "");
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

pub fn next_queued() -> Option<String> {
    let term = active()?;
    let next = lock(term).queue.pop_front();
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
    let mut state = lock(term);
    if !ACTIVE.load(Ordering::SeqCst) {
        return;
    }
    let cols = terminal::size().map_or(80, |(c, _)| c as usize).max(20);
    let mut buf = String::from("\x1b[?2026h\x1b[?25l"); // synchronized update, hide cursor
    erase(&mut buf, &state);
    if !text.is_empty() {
        let mut all = std::mem::take(&mut state.pending);
        all.push_str(&text.replace('\r', "").replace('\t', "    "));
        match all.rfind('\n') {
            Some(end) => {
                buf.push_str(&all[..=end].replace('\n', "\r\n"));
                state.pending = all[end + 1..].to_owned();
            }
            None => state.pending = all,
        }
    }
    draw(&mut buf, &mut state, cols);
    buf.push_str("\x1b[?25h\x1b[?2026l");
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(buf.as_bytes());
    let _ = stdout.flush();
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
    if let Some(Modal::Pick(picker)) = &mut state.modal {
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
    if let Some(Modal::Ask { question, .. }) = &state.modal {
        let question = ui::fit(question, line_cols.saturating_sub(4));
        line(
            buf,
            format!("  {} {}", ui::accent("?"), ui::bold(&question)),
        );
    }
    line(buf, ui::dim(&"─".repeat(line_cols)));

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
    buf.push_str(&ui::dim(&ui::fit(&hint(state), line_cols)));

    let before: String = shown.chars().take(state.cursor).collect();
    let offset = ui::display_width(PROMPT) + ui::display_width(&before);
    let (row, col) = (offset / cols, offset % cols);
    buf.push_str(&format!("\x1b[{}A\r", input_rows - row));
    if col > 0 {
        buf.push_str(&format!("\x1b[{col}C"));
    }
    state.rows_above_cursor = rows + row;
}

fn hint(state: &State) -> String {
    match state.modal {
        Some(Modal::Pick(_)) => return "  ↑↓ move · ⏎ select · type to filter · esc cancel".into(),
        Some(Modal::Ask { .. }) => return "  ⏎ answer · esc cancel".into(),
        None => {}
    }
    if state.busy.is_some() {
        "  ⏎ steer this turn · tab queue for after · esc interrupt".into()
    } else if state.quit_armed {
        "  press ctrl-c again to quit".into()
    } else if let Some(matches) = command_matches(state) {
        format!("  {}  · tab complete", matches.join("  "))
    } else {
        "  ⏎ send · ↑ history · tab complete · ctrl-j newline · ctrl-d quit".into()
    }
}

/// The commands the typed `/word` could still become, shown as the user types.
fn command_matches(state: &State) -> Option<Vec<&'static str>> {
    let typed: String = state.input.iter().collect();
    if !typed.starts_with('/') || typed.contains(char::is_whitespace) {
        return None;
    }
    let matches: Vec<&'static str> = state
        .commands
        .iter()
        .copied()
        .filter(|c| c.starts_with(&typed))
        .collect();
    (!matches.is_empty()).then_some(matches)
}

fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn visible_width(styled: &str) -> usize {
    let mut plain = String::with_capacity(styled.len());
    let mut chars = styled.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // CSI: ESC [ params final-byte
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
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
                    let submit = handle_key(term, key);
                    redraw(term, "");
                    if let Some(submit) = submit {
                        let exit = matches!(submit, Submit::Exit);
                        let _ = tx.send(submit);
                        if exit {
                            return;
                        }
                    }
                }
                Ok(Event::Paste(text)) => {
                    let mut state = lock(term);
                    for c in text.replace("\r\n", "\n").replace('\r', "\n").chars() {
                        insert(&mut state, c);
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

fn handle_key(term: &Term, key: KeyEvent) -> Option<Submit> {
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
        Some(Submit::Exit)
    };
    if !(ctrl && key.code == KeyCode::Char('c')) {
        state.quit_armed = false;
    }
    if state.modal.is_some() && cancel_key {
        answer_with(term, state, None);
        return None;
    }
    if let Some(Modal::Pick(picker)) = &mut state.modal {
        let shown = picker.filtered(&state.input.iter().collect::<String>());
        let step = match key.code {
            KeyCode::Up => -1,
            KeyCode::Down => 1,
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
        return None;
    }
    if state.modal.is_some() {
        match key.code {
            KeyCode::Enter if !alt && !key.modifiers.contains(KeyModifiers::SHIFT) => {
                let text: String = state.input.iter().collect();
                answer_with(term, state, Some(text.trim().to_owned()));
                return None;
            }
            KeyCode::Tab | KeyCode::Up | KeyCode::Down => return None,
            _ => {}
        }
    }
    match key.code {
        KeyCode::Char('c') if ctrl => {
            if busy {
                crate::interrupt::cancel();
            } else if !state.input.is_empty() {
                clear_input(state);
            } else if state.quit_armed {
                return exit();
            } else {
                state.quit_armed = true;
            }
        }
        KeyCode::Char('d') if ctrl => {
            if state.input.is_empty() {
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
            if text.is_empty() {
                return None;
            }
            clear_input(state);
            // An inline `/key <provider> <key>` must not be saved to the history file.
            if state.history.last() != Some(&text) && crate::repl::mask_key(&text) == text {
                state.history.push(text.clone());
            }
            if !busy {
                return Some(Submit::Prompt(text));
            }
            // Commands can't run mid-turn; they wait for it to finish.
            if text.starts_with('/') {
                state.queue.push_back(text);
            } else {
                state.steer.push(text);
            }
        }
        KeyCode::Tab => {
            let text: String = state.input.iter().collect();
            if busy && !text.trim().is_empty() {
                clear_input(state);
                state.queue.push_back(text.trim().to_owned());
            } else if text.starts_with('/') && !text.contains(' ') {
                complete(state, &text);
            }
        }
        KeyCode::Esc => {
            if busy {
                crate::interrupt::cancel();
            } else {
                clear_input(state);
            }
        }
        KeyCode::Backspace => backspace(state),
        KeyCode::Delete => delete(state),
        KeyCode::Left => state.cursor = state.cursor.saturating_sub(1),
        KeyCode::Right => state.cursor = (state.cursor + 1).min(state.input.len()),
        KeyCode::Up => {
            if state.history.is_empty() {
                return None;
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
    None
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

/// Complete a `/command` to the longest prefix all matches share.
fn complete(state: &mut State, typed: &str) {
    let matches: Vec<&str> = state
        .commands
        .iter()
        .copied()
        .filter(|c| c.starts_with(typed))
        .collect();
    let Some(first) = matches.first() else { return };
    let mut common = first.to_string();
    for other in &matches[1..] {
        while !other.starts_with(&common) {
            common.pop();
        }
    }
    if matches.len() == 1 {
        common.push(' ');
    }
    state.input = common.chars().collect();
    state.cursor = state.input.len();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_width_skips_escapes() {
        assert_eq!(visible_width("\x1b[1;38;5;141mab\x1b[0mc"), 3);
    }

    #[test]
    fn completion_uses_the_shared_prefix() {
        let mut state = State {
            commands: vec!["/exit", "/explain", "/clear"],
            ..State::default()
        };
        complete(&mut state, "/c");
        assert_eq!(state.input.iter().collect::<String>(), "/clear ");
        complete(&mut state, "/e");
        assert_eq!(state.input.iter().collect::<String>(), "/ex");
    }

    #[test]
    fn typing_a_slash_lists_the_matching_commands() {
        let mut state = State {
            commands: vec!["/help", "/login", "/key", "/model"],
            ..State::default()
        };
        state.input = "/".chars().collect();
        assert_eq!(
            command_matches(&state).unwrap(),
            ["/help", "/login", "/key", "/model"]
        );
        state.input = "/l".chars().collect();
        assert_eq!(command_matches(&state).unwrap(), ["/login"]);
        state.input = "/x".chars().collect();
        assert!(command_matches(&state).is_none());
        state.input = "/key sk".chars().collect();
        assert!(command_matches(&state).is_none());
        state.input = "fix /key".chars().collect();
        assert!(command_matches(&state).is_none());
    }
}
