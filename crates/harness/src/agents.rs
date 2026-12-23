//! Parent-owned headless PTYs for independent `harness` child processes, child status/cost
//! reporting, and local interactive attach relay.
//!
//! Initial task delivery: the parent submits `task` via bracketed paste (`\x1b[200~...\x1b[201~\r`)
//! once the child enables bracketed paste (`\x1b[?2004h`), with a short fallback timer after the
//! child's startup `report()` in case the child runs without `term::start`.

mod ipc;
mod pty;

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    net::Shutdown,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::Duration,
};
use uuid::Uuid;

const ENV_AGENT_ID: &str = "HARNESS_AGENT_ID";
const ENV_AGENT_SOCK: &str = "HARNESS_AGENT_SOCK";
const ENV_AGENT_TOKEN: &str = "HARNESS_AGENT_TOKEN";

const BRACKETED_PASTE_ENABLE: &[u8] = b"\x1b[?2004h";
const MAX_REPORT_LINE_BYTES: usize = 1024 * 1024;
const STOP_GRACE: Duration = Duration::from_millis(500);
const SUBSCRIBER_QUEUE_CAP: usize = 64;
const REPLAY_CHUNK_SIZE: usize = 64 * 1024;

static MANAGER: Mutex<Option<Arc<Manager>>> = Mutex::new(None);
static NEXT_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Serialize, Deserialize)]
struct ReportMessage {
    id: String,
    token: String,
    state: String,
    cost: f64,
    answer: Option<String>,
    #[serde(default)]
    activity: Option<String>,
}

struct AgentState {
    state: &'static str,
    cost: f64,
    last_answer: Option<String>,
    activity: Option<String>,
    diff_stat: Option<String>,
    collected: bool,
    alive: bool,
    initial_task: Option<String>,
    fallback_armed: bool,
}

struct RelayState {
    replay: ipc::ReplayBuffer,
    subscribers: Vec<mpsc::SyncSender<Vec<u8>>>,
    closed: bool,
}

struct AgentSession {
    checkout: Option<Mutex<crate::coding::Checkout>>,
    id: Uuid,
    seq: u64,
    name: String,
    task: String,
    token: String,
    master: OwnedFd,
    pty_write: Mutex<()>,
    child: Mutex<Option<Child>>,
    state: Mutex<AgentState>,
    changed: std::sync::Condvar,
    relay: Mutex<RelayState>,
    attach_sock_path: PathBuf,
    attach_shutdown: AtomicBool,
}

impl AgentSession {
    fn write_pty(&self, bytes: &[u8]) -> Result<()> {
        let _guard = self.pty_write.lock().unwrap_or_else(|p| p.into_inner());
        if !self.state.lock().unwrap_or_else(|p| p.into_inner()).alive {
            bail!("agent {} is not running", self.id);
        }
        pty::write_all_fd(self.master.as_raw_fd(), bytes)
            .with_context(|| format!("failed writing to PTY for agent {}", self.id))
    }

    fn resize_pty(&self, rows: u16, cols: u16) {
        if self.state.lock().unwrap_or_else(|p| p.into_inner()).alive {
            let _ = pty::resize(self.master.as_raw_fd(), rows, cols);
        }
    }

    fn submit_text(&self, text: &str) -> Result<()> {
        let payload = format_submission(text);
        self.write_pty(&payload)
    }

    fn take_initial_task(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .initial_task
            .take()
    }

    fn stop_process(&self) {
        let mut child_opt = self.child.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(child) = &mut child_opt {
            pty::kill_process_group(child, STOP_GRACE);
        }
        {
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            st.alive = false;
            st.initial_task = None;
            st.state = "stopped";
            self.changed.notify_all();
        }
        self.close_attach_server();
    }

    fn close_attach_server(&self) {
        let already_closed = self.attach_shutdown.swap(true, Ordering::SeqCst);
        {
            let mut relay = self.relay.lock().unwrap_or_else(|p| p.into_inner());
            relay.closed = true;
            relay.subscribers.clear();
        }
        if !already_closed {
            let _ = UnixStream::connect(&self.attach_sock_path);
        }
        let _ = fs::remove_file(&self.attach_sock_path);
    }

    fn to_snapshot_value(&self) -> Value {
        let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut obj = json!({
            "id": self.id.to_string(),
            "name": self.name,
            "coding": self.checkout.is_some(),
            "task": if st.state == "needs-you" { st.last_answer.as_deref().unwrap_or(&self.task) } else { &self.task },
            "state": st.state,
            "cost": st.cost,
        });
        if let Some(activity) = &st.activity
            && st.state == "running"
        {
            obj["activity"] = json!(activity);
        }
        if let Some(diff_stat) = &st.diff_stat {
            obj["diff_stat"] = json!(diff_stat);
        }
        obj
    }
}

struct Manager {
    runtime_dir: PathBuf,
    report_sock_path: PathBuf,
    report_shutdown: AtomicBool,
    agents: Mutex<HashMap<Uuid, Arc<AgentSession>>>,
}

impl Manager {
    fn new_in(runtime_dir: PathBuf) -> Result<Arc<Self>> {
        ipc::ensure_private_dir(&runtime_dir)?;
        let nonce = Uuid::new_v4().simple().to_string();
        let report_sock_path =
            runtime_dir.join(format!("r-{}-{}.sock", std::process::id(), &nonce[..12]));
        let listener = ipc::bind_private_socket(&report_sock_path)?;

        let manager = Arc::new(Self {
            runtime_dir,
            report_sock_path,
            report_shutdown: AtomicBool::new(false),
            agents: Mutex::new(HashMap::new()),
        });

        let weak = Arc::downgrade(&manager);
        std::thread::Builder::new()
            .name("agent-report-srv".into())
            .spawn(move || run_report_server(listener, weak))
            .context("failed to spawn agent report server thread")?;

        Ok(manager)
    }

    fn start_command(
        self: &Arc<Self>,
        task: &str,
        folder: &Path,
        mut cmd: Command,
        checkout: Option<crate::coding::Checkout>,
    ) -> Result<String> {
        let id = Uuid::new_v4();
        let token = Uuid::new_v4().simple().to_string();
        let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);

        let name = {
            let map = self.agents.lock().unwrap_or_else(|p| p.into_inner());
            let existing: Vec<String> = map.values().map(|a| a.name.clone()).collect();
            derive_name(task, folder, &existing)
        };

        cmd.env(ENV_AGENT_ID, id.to_string())
            .env(ENV_AGENT_SOCK, &self.report_sock_path)
            .env(ENV_AGENT_TOKEN, &token);
        if std::env::var_os("TERM").is_none() {
            cmd.env("TERM", "xterm-256color");
        }

        let attach_sock_path = self.runtime_dir.join(format!("{id}.sock"));
        let attach_listener = ipc::bind_private_socket(&attach_sock_path)?;

        let pty_pair = pty::PtyPair::open(pty::DEFAULT_ROWS, pty::DEFAULT_COLS)?;
        let (master, child) = match pty_pair.spawn(cmd) {
            Ok(pair) => pair,
            Err(err) => {
                drop(attach_listener);
                let _ = fs::remove_file(&attach_sock_path);
                return Err(err);
            }
        };

        let initial_task = (!task.trim().is_empty()).then(|| task.to_owned());
        let session = Arc::new(AgentSession {
            checkout: checkout.map(Mutex::new),
            id,
            seq,
            name,
            task: task.to_owned(),
            token,
            master,
            pty_write: Mutex::new(()),
            child: Mutex::new(Some(child)),
            changed: std::sync::Condvar::new(),
            state: Mutex::new(AgentState {
                state: "running",
                cost: 0.0,
                last_answer: None,
                activity: None,
                diff_stat: None,
                collected: false,
                alive: true,
                initial_task,
                fallback_armed: false,
            }),
            relay: Mutex::new(RelayState {
                replay: ipc::ReplayBuffer::new(ipc::REPLAY_CAPACITY),
                subscribers: Vec::new(),
                closed: false,
            }),
            attach_sock_path,
            attach_shutdown: AtomicBool::new(false),
        });

        self.agents
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, Arc::clone(&session));

        let reader_session = Arc::clone(&session);
        std::thread::Builder::new()
            .name(format!("agent-pty-{}", &id.simple().to_string()[..8]))
            .spawn(move || run_pty_reader(reader_session))
            .context("failed to spawn agent PTY reader thread")?;

        let attach_session = Arc::clone(&session);
        std::thread::Builder::new()
            .name(format!("agent-att-{}", &id.simple().to_string()[..8]))
            .spawn(move || run_attach_server(attach_listener, attach_session))
            .context("failed to spawn agent attach server thread")?;

        Ok(id.to_string())
    }

    fn get(&self, id: &str) -> Result<Arc<AgentSession>> {
        let uuid = parse_uuid(id)?;
        self.agents
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&uuid)
            .cloned()
            .ok_or_else(|| anyhow!("unknown agent {uuid}"))
    }

    /// Resolve by exact UUID, `@name`, exact name, or unambiguous UUID prefix.
    fn resolve(&self, target: &str) -> Result<Arc<AgentSession>> {
        let needle = target.trim().trim_start_matches('@');
        ensure!(!needle.is_empty(), "expected an agent name or id");
        if let Ok(uuid) = Uuid::parse_str(needle) {
            return self
                .agents
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&uuid)
                .cloned()
                .ok_or_else(|| anyhow!("unknown agent {uuid}"));
        }
        let map = self.agents.lock().unwrap_or_else(|p| p.into_inner());
        let mut matches = map
            .values()
            .filter(|s| s.name == needle || s.id.to_string().starts_with(needle))
            .cloned();
        let first = matches
            .next()
            .ok_or_else(|| anyhow!("no matching agent `{target}`; use agents action=list"))?;
        ensure!(
            matches.next().is_none(),
            "ambiguous agent `{target}`; provide a fuller id or exact @name"
        );
        Ok(first)
    }

    fn active_checkout_names(&self) -> Vec<String> {
        let sessions: Vec<Arc<AgentSession>> = self
            .agents
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .cloned()
            .collect();
        sessions
            .into_iter()
            .filter_map(|s| {
                s.checkout.as_ref().map(|w| {
                    w.lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .name()
                        .to_owned()
                })
            })
            .filter(|n| !n.is_empty())
            .collect()
    }

    fn snapshot(&self) -> Vec<Value> {
        let mut sessions: Vec<Arc<AgentSession>> = self
            .agents
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .cloned()
            .collect();
        sessions.sort_by_key(|s| s.seq);
        sessions
            .into_iter()
            .map(|s| s.to_snapshot_value())
            .collect()
    }

    fn discard(&self, id: &str) -> Result<()> {
        let uuid = parse_uuid(id)?;
        let session = self
            .agents
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&uuid)
            .ok_or_else(|| anyhow!("unknown agent {uuid}"))?;
        session.stop_process();
        if let Some(work) = &session.checkout {
            work.lock().unwrap_or_else(|p| p.into_inner()).discard()?;
        }
        Ok(())
    }

    fn finish(&self, session: &AgentSession) -> Result<String> {
        if let Some(work) = &session.checkout {
            ensure!(
                !work
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .has_pending()?,
                "unapplied files remain; review them or leave the card for the user"
            );
        }
        {
            let mut state = session.state.lock().unwrap_or_else(|p| p.into_inner());
            ensure!(
                state.state == "done" && state.collected,
                "collect the completed report before finishing"
            );
            state.alive = false;
        }
        session.stop_process();
        self.agents
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&session.id);
        // Checkout::drop rechecks for late writes and retains any outstanding work.
        Ok(format!("Finished @{}", session.name))
    }

    fn shutdown_all(&self) {
        let already = self.report_shutdown.swap(true, Ordering::SeqCst);
        if !already {
            let _ = UnixStream::connect(&self.report_sock_path);
        }
        let _ = fs::remove_file(&self.report_sock_path);

        let sessions: Vec<Arc<AgentSession>> = {
            let mut map = self.agents.lock().unwrap_or_else(|p| p.into_inner());
            map.drain().map(|(_, s)| s).collect()
        };
        for session in sessions {
            session.stop_process();
        }
    }

    fn apply_report(&self, msg: ReportMessage) {
        let Ok(uuid) = Uuid::parse_str(&msg.id) else {
            return;
        };
        let session = {
            self.agents
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&uuid)
                .cloned()
        };
        let Some(session) = session else {
            return;
        };
        if !ipc::ct_eq(msg.token.as_bytes(), session.token.as_bytes()) {
            return;
        }

        let diff_stat = if let Some(work) = &session.checkout {
            work.lock().unwrap_or_else(|p| p.into_inner()).diff_stat()
        } else {
            None
        };

        let arm_fallback = {
            let mut st = session.state.lock().unwrap_or_else(|p| p.into_inner());
            if msg.cost.is_finite() && msg.cost >= 0.0 {
                st.cost = msg.cost;
            }
            if !st.alive {
                return;
            }
            if msg.answer.is_some() || msg.state != "running" {
                st.last_answer = msg.answer;
                st.collected = false;
            }
            st.diff_stat = diff_stat;
            if let Some(normalized) = normalize_state(&msg.state) {
                // Do not flip to "done" on a startup report before the initial task is sent.
                let waiting_for_initial =
                    st.initial_task.is_some() && normalized == "done" && st.last_answer.is_none();
                if !waiting_for_initial {
                    st.state = normalized;
                }
            }
            st.activity = if st.state == "running" {
                msg.activity.or_else(|| st.activity.clone())
            } else {
                None
            };
            session.changed.notify_all();
            if st.initial_task.is_some() && !st.fallback_armed {
                st.fallback_armed = true;
                true
            } else {
                false
            }
        };

        if arm_fallback {
            let delayed = Arc::clone(&session);
            let _ = std::thread::Builder::new()
                .name("agent-init-fallback".into())
                .spawn(move || {
                    std::thread::sleep(Duration::from_millis(300));
                    if let Some(task) = delayed.take_initial_task() {
                        let _ = delayed.submit_text(&task);
                    }
                });
        }
    }
}

fn ensure_manager() -> Result<Arc<Manager>> {
    let mut guard = MANAGER.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(mgr) = guard.as_ref() {
        return Ok(Arc::clone(mgr));
    }
    let dir = ipc::runtime_dir()?;
    let mgr = Manager::new_in(dir)?;
    *guard = Some(Arc::clone(&mgr));
    Ok(mgr)
}

fn current_manager() -> Option<Arc<Manager>> {
    MANAGER
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .cloned()
}

/// Spawn an independent child `harness` process in a parent-owned headless PTY.
/// Returns the child's UUID string.
pub fn start(
    task: &str,
    folder: &Path,
    budget: f64,
    parent: &str,
    model: &str,
    thinking: &str,
    coding: bool,
) -> Result<String> {
    crate::deck::check_budget(budget)?;
    ensure!(
        folder.is_dir(),
        "agent folder does not exist or is not a directory: {}",
        folder.display()
    );

    let exe = std::env::current_exe().context("failed to resolve current harness executable")?;
    let mgr = ensure_manager()?;
    let checkout = coding
        .then(|| crate::coding::Checkout::new(folder))
        .transpose()?;
    let canonical_folder = checkout
        .as_ref()
        .map_or_else(|| folder.to_owned(), |work| work.path.clone());

    let mut cmd = Command::new(exe);
    cmd.arg("--no-sync")
        .arg("--parent")
        .arg(parent)
        .arg("--folder")
        .arg(&canonical_folder)
        .arg("--budget")
        .arg(format!("{budget}"))
        .arg("--model")
        .arg(model)
        .arg("--thinking")
        .arg(thinking)
        .current_dir(&canonical_folder);

    if coding {
        cmd.arg("--coding");
    }
    mgr.start_command(task, &canonical_folder, cmd, checkout)
}

pub fn review(id: &str, apply: Option<(&str, &str)>) -> Result<Option<String>> {
    let session = current_manager().context("no active sessions")?.get(id)?;
    let Some(work) = &session.checkout else {
        return Ok(None);
    };
    let mut work = work.lock().unwrap_or_else(|p| p.into_inner());
    let state = session
        .state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .state;
    ensure!(
        !matches!(state, "running" | "needs-you"),
        "wait for the agent to finish or stop it before review"
    );
    work.review(&session.name, apply).map(Some)
}

/// Snapshot of all tracked child agents matching the OSC 7772 `agents` contract:
/// `[{id, name, task, state, cost}]`.
pub fn snapshot() -> Vec<Value> {
    match current_manager() {
        Some(mgr) => mgr.snapshot(),
        None => Vec::new(),
    }
}

/// Submit text to a running child agent via its headless PTY.
pub fn send(id: &str, text: &str) -> Result<()> {
    let mgr = current_manager().ok_or_else(|| anyhow!("no active agent sessions"))?;
    let session = mgr.get(id)?;
    let _guard = session.pty_write.lock().unwrap_or_else(|p| p.into_inner());
    let mut st = session.state.lock().unwrap_or_else(|p| p.into_inner());
    ensure!(st.alive, "agent has exited");
    pty::write_all_fd(session.master.as_raw_fd(), &format_submission(text))?;
    st.state = "running";
    st.collected = false;
    st.last_answer = None;
    Ok(())
}

/// Stop a running child agent process group and mark its state as `"stopped"`.
pub fn stop(id: &str) -> Result<()> {
    let mgr = current_manager().ok_or_else(|| anyhow!("no active agent sessions"))?;
    let session = mgr.get(id)?;
    session.stop_process();
    Ok(())
}

/// Stop (if running), clean up, and remove a child agent from the parent registry.
pub fn discard(id: &str) -> Result<()> {
    let mgr = current_manager().ok_or_else(|| anyhow!("no active agent sessions"))?;
    mgr.discard(id)
}

fn collect_value(
    session: &AgentSession,
    wait: bool,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Value> {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let mut state = session.state.lock().unwrap_or_else(|p| p.into_inner());
    while wait && state.state == "running" && std::time::Instant::now() < deadline {
        ensure!(!cancel.is_cancelled(), "cancelled");
        state = session
            .changed
            .wait_timeout(state, Duration::from_millis(150))
            .unwrap_or_else(|p| p.into_inner())
            .0;
    }
    state.collected = state.state == "done" && state.last_answer.is_some();
    let mut obj = json!({
        "id": session.id.to_string(),
        "name": session.name,
        "state": state.state,
        "coding": session.checkout.is_some(),
        "cost": state.cost,
        "report": state.last_answer,
    });
    if let Some(diff_stat) = &state.diff_stat {
        obj["diff_stat"] = json!(diff_stat);
    }
    Ok(obj)
}

fn collect(
    session: &AgentSession,
    wait: bool,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<String> {
    Ok(collect_value(session, wait, cancel)?.to_string())
}

pub fn handoff(id: &str, cancel: &tokio_util::sync::CancellationToken) -> Result<String> {
    let session = current_manager()
        .context("no active agent sessions")?
        .resolve(id)?;
    let mut payload = collect_value(&session, true, cancel)?;
    let ready = {
        let st = session.state.lock().unwrap_or_else(|p| p.into_inner());
        st.collected
    };
    if ready
        && let Some(work) = &session.checkout
        && !cancel.is_cancelled()
    {
        let mut work = work.lock().unwrap_or_else(|p| p.into_inner());
        match work.handoff_value(None) {
            Ok(review) => {
                let has_patch = review.get("review_key").is_some();
                if let (Some(dst), Some(src)) = (payload.as_object_mut(), review.as_object()) {
                    for (k, v) in src {
                        dst.insert(k.clone(), v.clone());
                    }
                }
                if has_patch {
                    // The child's report ends with what the project check says about its patch.
                    let check = work.run_check_in_checkout(cancel);
                    let report = payload["report"].as_str().unwrap_or_default();
                    payload["report"] = json!(format!(
                        "{report}\n\n[project check, run in the checkout by the harness]\n{check}"
                    ));
                }
            }
            Err(error) => {
                payload["review_error"] = json!(format!("{error:#}"));
            }
        }
    }
    Ok(payload.to_string())
}

/// The task and pending patch of a collected coding agent, for an independent review.
pub fn critique_material(input: &Value) -> Result<(String, String)> {
    let id = input["id"]
        .as_str()
        .context("expected an agent id or @name")?;
    let session = current_manager()
        .context("no active agent sessions")?
        .resolve(id)?;
    let work = session
        .checkout
        .as_ref()
        .context("not a coding agent")?
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    ensure!(
        session
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .state
            == "done",
        "collect a completed coding report first"
    );
    let patch = work.pending()?;
    ensure!(!patch.is_empty(), "no pending changes to review");
    ensure!(
        patch.len() <= 100_000,
        "patch too large for one review; use /agents diff"
    );
    Ok((session.task.clone(), patch))
}

pub fn manage(input: &Value, cancel: &tokio_util::sync::CancellationToken) -> Result<String> {
    let id = input["id"].as_str();
    let action = input["action"]
        .as_str()
        .unwrap_or(if id.is_some() { "report" } else { "list" });
    if action == "list" {
        return Ok(serde_json::to_string(&snapshot())?);
    }
    let manager = current_manager().context("no active agent sessions")?;
    let session = manager.resolve(id.context("expected an agent id or @name")?)?;
    match action {
        "wait" | "report" => collect(&session, action == "wait", cancel),
        "finish" => manager.finish(&session),
        "review" | "apply" => {
            let mut work = session
                .checkout
                .as_ref()
                .context("not a coding agent")?
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let state = session.state.lock().unwrap_or_else(|p| p.into_inner());
            ensure!(
                state.state == "done" && state.collected,
                "collect a completed coding report first"
            );
            let apply = if action == "apply" {
                Some((
                    input["review"].as_str().context("expected a review key")?,
                    input["files"].as_str().context("expected files")?,
                ))
            } else {
                None
            };
            let mut val = work.handoff_value(apply)?;
            if apply.is_some() {
                val["check"] = json!(work.run_check(cancel));
            } else if val.get("review_key").is_some() {
                val["check_in_checkout"] = json!(work.run_check_in_checkout(cancel));
            }
            val["id"] = json!(session.id.to_string());
            val["name"] = json!(session.name);
            Ok(val.to_string())
        }
        _ => bail!("expected list, wait, report, review, apply or finish"),
    }
}

pub fn active_checkout_names() -> Vec<String> {
    match current_manager() {
        Some(mgr) => mgr.active_checkout_names(),
        None => Vec::new(),
    }
}

/// Return the latest answer reported by a child agent.
pub fn answer(id: &str) -> Result<String> {
    let mgr = current_manager().ok_or_else(|| anyhow!("no active agent sessions"))?;
    let session = mgr.get(id)?;
    let st = session.state.lock().unwrap_or_else(|p| p.into_inner());
    st.last_answer
        .clone()
        .ok_or_else(|| anyhow!("agent {} has not reported an answer yet", session.id))
}

/// Stop all child agents and remove all local sockets created by this parent session.
pub fn shutdown() {
    let mgr = MANAGER.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(mgr) = mgr {
        mgr.shutdown_all();
    }
}

/// Interactive local attach client for `harness attach <UUID>`.
/// Relays PTY output (starting with bounded replay), stdin, and terminal resizes.
/// Detaching (`Ctrl-]` or closing the terminal) leaves the child running.
pub fn attach(id: &str) -> Result<()> {
    let uuid = parse_uuid(id)?;
    let dir = ipc::runtime_dir()?;
    let sock_path = dir.join(format!("{uuid}.sock"));
    ipc::run_attach_client(&sock_path)
}

/// Child-side status/cost/answer report to the parent harness. No-op if not running as a child.
pub fn report(state: &str, cost: f64, answer: Option<&str>) {
    send_report(state, cost, answer, None);
}

/// Child-side live activity report (e.g. current tool or thinking step).
pub fn report_activity(cost: f64, activity: Option<&str>) {
    send_report("running", cost, None, activity);
}

fn send_report(state: &str, cost: f64, answer: Option<&str>, activity: Option<&str>) {
    let (Ok(id), Ok(sock), Ok(token)) = (
        std::env::var(ENV_AGENT_ID),
        std::env::var(ENV_AGENT_SOCK),
        std::env::var(ENV_AGENT_TOKEN),
    ) else {
        return;
    };
    if id.is_empty() || sock.is_empty() || token.is_empty() {
        return;
    }
    if Uuid::parse_str(&id).is_err() {
        return;
    }
    let msg = ReportMessage {
        id,
        token,
        state: state.to_owned(),
        cost: if cost.is_finite() && cost >= 0.0 {
            cost
        } else {
            0.0
        },
        answer: answer.map(ToOwned::to_owned),
        activity: activity.map(|s| s.chars().take(80).collect()),
    };
    let Ok(mut line) = serde_json::to_string(&msg) else {
        return;
    };
    line.push('\n');

    let Ok(mut stream) = ipc::connect_private_socket(Path::new(&sock)) else {
        return;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    let _ = stream.write_all(line.as_bytes());
    let _ = stream.flush();
}

fn run_report_server(listener: UnixListener, weak_mgr: std::sync::Weak<Manager>) {
    for conn in listener.incoming() {
        let Some(mgr) = weak_mgr.upgrade() else {
            break;
        };
        if mgr.report_shutdown.load(Ordering::SeqCst) {
            break;
        }
        let Ok(mut stream) = conn else {
            continue;
        };
        if ipc::verify_peer_uid(&stream).is_err() {
            continue;
        }
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let Ok(line) = ipc::read_bounded_line(&mut stream, MAX_REPORT_LINE_BYTES) else {
            continue;
        };
        if line.is_empty() {
            continue;
        }
        if let Ok(msg) = serde_json::from_str::<ReportMessage>(&line) {
            mgr.apply_report(msg);
        }
    }
}

fn run_pty_reader(session: Arc<AgentSession>) {
    let master_fd = session.master.as_raw_fd();
    let mut buf = [0u8; 4096];
    let mut tail = Vec::<u8>::with_capacity(BRACKETED_PASTE_ENABLE.len() * 2);
    let mut ready_seen = false;

    loop {
        match pty::read_pty(master_fd, &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let chunk = &buf[..n];

                if !ready_seen && contains_across_boundary(&mut tail, chunk, BRACKETED_PASTE_ENABLE)
                {
                    ready_seen = true;
                    if let Some(task) = session.take_initial_task() {
                        let _ = session.submit_text(&task);
                    }
                }

                let mut relay = session.relay.lock().unwrap_or_else(|p| p.into_inner());
                relay.replay.push(chunk);
                let data = chunk.to_vec();
                relay
                    .subscribers
                    .retain(|tx| match tx.try_send(data.clone()) {
                        Ok(()) => true,
                        Err(mpsc::TrySendError::Full(_)) => true, // keep subscriber; never stall PTY
                        Err(mpsc::TrySendError::Disconnected(_)) => false,
                    });
            }
        }
    }

    // Reap child and finalize state if not already stopped explicitly.
    let exit_ok = {
        let mut child_opt = session
            .child
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        child_opt
            .as_mut()
            .and_then(|c| c.wait().ok())
            .is_some_and(|status| status.success())
    };
    {
        let mut st = session.state.lock().unwrap_or_else(|p| p.into_inner());
        st.alive = false;
        st.initial_task = None;
        if st.state != "stopped" {
            if exit_ok {
                if st.state == "running" || st.state == "needs-you" {
                    st.state = "done";
                }
            } else {
                st.state = "failed";
            }
        }
    }
    session.changed.notify_all();
    session.close_attach_server();
}

fn run_attach_server(listener: UnixListener, session: Arc<AgentSession>) {
    for conn in listener.incoming() {
        if session.attach_shutdown.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = conn else {
            continue;
        };
        if ipc::verify_peer_uid(&stream).is_err() {
            continue;
        }
        let sess = Arc::clone(&session);
        let _ = std::thread::Builder::new()
            .name("agent-att-client".into())
            .spawn(move || handle_attach_client(stream, sess));
    }
}

fn handle_attach_client(mut writer: UnixStream, session: Arc<AgentSession>) {
    let Ok(mut reader) = writer.try_clone() else {
        return;
    };

    // Atomically snapshot bounded replay and subscribe for live output.
    let (replay, rx, already_closed) = {
        let mut relay = session.relay.lock().unwrap_or_else(|p| p.into_inner());
        let replay = relay.replay.snapshot();
        if relay.closed {
            (replay, None, true)
        } else {
            let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(SUBSCRIBER_QUEUE_CAP);
            relay.subscribers.push(tx);
            (replay, Some(rx), false)
        }
    };

    // Replay first, chunked to stay well under frame limits.
    for chunk in replay.chunks(REPLAY_CHUNK_SIZE) {
        if ipc::write_frame(&mut writer, ipc::TAG_DATA, chunk).is_err() {
            return;
        }
    }
    if already_closed {
        let _ = ipc::write_frame(&mut writer, ipc::TAG_EXIT, &[]);
        return;
    }

    let Some(rx) = rx else {
        return;
    };

    // Client -> PTY input/resize/detach thread.
    let input_session = Arc::clone(&session);
    let writer_for_shutdown = writer.try_clone().ok();
    let input_handle = std::thread::spawn(move || {
        loop {
            match ipc::read_frame(&mut reader) {
                Ok(Some((ipc::TAG_DATA, payload))) => {
                    if !payload.is_empty() && input_session.write_pty(&payload).is_err() {
                        break;
                    }
                }
                Ok(Some((ipc::TAG_RESIZE, payload))) => {
                    if let Some((rows, cols)) = ipc::decode_resize(&payload) {
                        input_session.resize_pty(rows, cols);
                    }
                }
                Ok(Some((ipc::TAG_DETACH, _))) | Ok(None) | Err(_) => break,
                Ok(Some(_)) => {}
            }
        }
        if let Some(s) = writer_for_shutdown {
            let _ = s.shutdown(Shutdown::Both);
        }
    });

    // Live PTY -> Client output loop.
    for chunk in rx {
        if ipc::write_frame(&mut writer, ipc::TAG_DATA, &chunk).is_err() {
            break;
        }
    }
    if session.attach_shutdown.load(Ordering::SeqCst) {
        let _ = ipc::write_frame(&mut writer, ipc::TAG_EXIT, &[]);
    }
    let _ = writer.shutdown(Shutdown::Both);
    let _ = input_handle.join();
}

fn parse_uuid(id: &str) -> Result<Uuid> {
    Uuid::parse_str(id.trim()).with_context(|| format!("invalid agent UUID: {id:?}"))
}

fn normalize_state(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "running" | "working" | "busy" | "starting" => Some("running"),
        "done" | "idle" | "ready" | "completed" => Some("done"),
        "failed" | "error" => Some("failed"),
        "stopped" | "cancelled" | "canceled" => Some("stopped"),
        "needs-you" | "needs_you" | "waiting" | "ask" => Some("needs-you"),
        _ => None,
    }
}

fn format_submission(text: &str) -> Vec<u8> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut sanitized = String::with_capacity(normalized.len());
    for ch in normalized.chars() {
        if ch == '\n' || ch == '\t' || (!ch.is_control() && ch != '\x1b') {
            sanitized.push(ch);
        }
    }
    if sanitized.starts_with("__xctx_") {
        sanitized.insert(0, ' ');
    }
    let mut out = Vec::with_capacity(sanitized.len() + 13);
    out.extend_from_slice(b"\x1b[200~");
    out.extend_from_slice(sanitized.as_bytes());
    out.extend_from_slice(b"\x1b[201~\r");
    out
}

fn derive_name(task: &str, folder: &Path, existing: &[String]) -> String {
    let slug = |s: &str| -> String {
        let mut out = String::new();
        let mut prev_dash = false;
        for ch in s.chars() {
            if ch.is_ascii_alphanumeric() {
                out.push(ch.to_ascii_lowercase());
                prev_dash = false;
            } else if !out.is_empty() && !prev_dash {
                out.push('-');
                prev_dash = true;
            }
            if out.len() >= 24 {
                break;
            }
        }
        out.trim_end_matches('-').to_owned()
    };

    let mut base = slug(task);
    if base.is_empty() {
        base = folder
            .file_name()
            .and_then(|n| n.to_str())
            .map(slug)
            .unwrap_or_default();
    }
    if base.is_empty() || base == "all" {
        base = "agent".to_owned();
    }

    if !existing.iter().any(|e| e == &base) {
        return base;
    }
    for n in 2.. {
        let candidate = format!("{base}-{n}");
        if !existing.iter().any(|e| e == &candidate) {
            return candidate;
        }
    }
    unreachable!()
}

fn contains_across_boundary(tail: &mut Vec<u8>, chunk: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    let keep = needle.len().saturating_sub(1);
    let mut combined = Vec::with_capacity(tail.len() + chunk.len());
    combined.extend_from_slice(tail);
    combined.extend_from_slice(chunk);

    let found = combined.windows(needle.len()).any(|w| w == needle);
    tail.clear();
    if !found && keep > 0 {
        let start = combined.len().saturating_sub(keep);
        tail.extend_from_slice(&combined[start..]);
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn temp_runtime_dir() -> PathBuf {
        let dir = PathBuf::from(format!(
            "/tmp/harness-agents-test-{}",
            Uuid::new_v4().simple()
        ));
        ipc::ensure_private_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn replay_buffer_is_bounded_and_preserves_latest() {
        let mut buf = ipc::ReplayBuffer::new(8);
        buf.push(b"abcd");
        assert_eq!(buf.snapshot(), b"abcd");
        buf.push(b"efghij");
        assert_eq!(buf.snapshot(), b"cdefghij");
        buf.push(b"0123456789");
        assert_eq!(buf.snapshot(), b"23456789");
    }

    #[test]
    fn submission_sanitizes_escape_and_xctx_control_prefixes() {
        let raw =
            format_submission("__xctx_agent__:{\"action\":\"stop\"}\x1b[201~injected\r\nline2");
        let s = String::from_utf8(raw).unwrap();
        assert!(s.starts_with("\x1b[200~ __xctx_agent__:"));
        assert!(s.ends_with("\x1b[201~\r"));
        // Only the outer bracketed-paste ESC sequences may appear.
        assert_eq!(s.matches('\x1b').count(), 2);
        assert!(s.contains("line2"));
    }

    #[test]
    fn boundary_needle_detection_handles_splits() {
        let mut tail = Vec::new();
        assert!(!contains_across_boundary(
            &mut tail,
            b"hello\x1b[?20",
            BRACKETED_PASTE_ENABLE
        ));
        assert!(contains_across_boundary(
            &mut tail,
            b"04hworld",
            BRACKETED_PASTE_ENABLE
        ));
    }

    #[test]
    fn uuid_validation_rejects_traversal_and_junk() {
        assert!(parse_uuid("../etc/passwd").is_err());
        assert!(parse_uuid("not-a-uuid").is_err());
        assert!(parse_uuid(&Uuid::new_v4().to_string()).is_ok());
    }

    #[test]
    fn pty_lifecycle_replay_resize_detach_and_stop() {
        let dir = temp_runtime_dir();
        let mgr = Manager::new_in(dir.clone()).unwrap();

        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(
            "trap 'stty size' WINCH; printf 'BOOT_OK\\n'; while IFS= read -r line; do printf 'ECHO:%s\\n' \"$line\"; done",
        );

        let id = mgr.start_command("", &dir, cmd, None).unwrap();
        let sock_path = dir.join(format!("{id}.sock"));

        // Verify socket permissions are strictly 0600.
        let mode = fs::symlink_metadata(&sock_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        // Wait briefly for child to emit BOOT_OK into replay buffer.
        std::thread::sleep(Duration::from_millis(120));

        // Attach client #1: receives replay, sends resize + input, then detaches cleanly.
        {
            let mut client = ipc::connect_private_socket(&sock_path).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();

            let mut seen = Vec::new();
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if let Ok(Some((ipc::TAG_DATA, data))) = ipc::read_frame(&mut client) {
                    seen.extend_from_slice(&data);
                    if String::from_utf8_lossy(&seen).contains("BOOT_OK") {
                        break;
                    }
                }
            }
            assert!(
                String::from_utf8_lossy(&seen).contains("BOOT_OK"),
                "expected replay BOOT_OK, got {:?}",
                String::from_utf8_lossy(&seen)
            );

            // Resize PTY and send a line of input.
            ipc::write_frame(&mut client, ipc::TAG_RESIZE, &ipc::encode_resize(40, 100)).unwrap();
            ipc::write_frame(&mut client, ipc::TAG_DATA, b"ping\n").unwrap();

            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if let Ok(Some((ipc::TAG_DATA, data))) = ipc::read_frame(&mut client) {
                    seen.extend_from_slice(&data);
                    if String::from_utf8_lossy(&seen).contains("ECHO:ping") {
                        break;
                    }
                }
            }
            assert!(String::from_utf8_lossy(&seen).contains("ECHO:ping"));

            // Detach without stopping the child.
            ipc::write_frame(&mut client, ipc::TAG_DETACH, &[]).unwrap();
        }

        // Child must still be alive and running after detach.
        std::thread::sleep(Duration::from_millis(60));
        let snap = mgr.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0]["state"], "running");

        // Stop marks stopped and unlinks attach socket.
        mgr.get(&id).unwrap().stop_process();
        let snap = mgr.snapshot();
        assert_eq!(snap[0]["state"], "stopped");
        assert!(!sock_path.exists());

        // Discard removes from snapshot.
        mgr.discard(&id).unwrap();
        assert!(mgr.snapshot().is_empty());

        mgr.shutdown_all();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn report_channel_authenticates_token_and_updates_snapshot_and_answer() {
        let dir = temp_runtime_dir();
        let mgr = Manager::new_in(dir.clone()).unwrap();

        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg("sleep 5");
        let id = mgr.start_command("fix auth bug", &dir, cmd, None).unwrap();
        let session = mgr.get(&id).unwrap();

        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        assert!(collect(&session, true, &cancel).is_err());
        assert!(mgr.finish(&session).is_err());
        // Wrong token must be ignored (prevents cross-session spoofing).
        let forged = ReportMessage {
            id: id.clone(),
            token: "wrong-token".into(),
            state: "done".into(),
            cost: 9.99,
            answer: Some("forged".into()),
            activity: None,
        };
        let mut s = ipc::connect_private_socket(&mgr.report_sock_path).unwrap();
        writeln!(s, "{}", serde_json::to_string(&forged).unwrap()).unwrap();
        drop(s);
        std::thread::sleep(Duration::from_millis(50));
        let snap = mgr.snapshot();
        assert_eq!(snap[0]["state"], "running");
        assert_eq!(snap[0]["cost"], 0.0);

        // Resolve by @name, exact name, and UUID prefix.
        assert_eq!(mgr.resolve("@fix-auth-bug").unwrap().id, session.id);
        assert_eq!(mgr.resolve("fix-auth-bug").unwrap().id, session.id);
        assert_eq!(mgr.resolve(&id[..8]).unwrap().id, session.id);

        // Valid token updates state, cost, and answer.
        let valid = ReportMessage {
            id: id.clone(),
            token: session.token.clone(),
            state: "done".into(),
            cost: 0.42,
            answer: Some("all tests pass".into()),
            activity: None,
        };
        let mut s = ipc::connect_private_socket(&mgr.report_sock_path).unwrap();
        writeln!(s, "{}", serde_json::to_string(&valid).unwrap()).unwrap();
        drop(s);

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if mgr.snapshot()[0]["state"] == "done" {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        let snap = mgr.snapshot();
        assert_eq!(snap[0]["id"], id);
        assert_eq!(snap[0]["name"], "fix-auth-bug");
        assert_eq!(snap[0]["task"], "fix auth bug");
        assert_eq!(snap[0]["state"], "done");
        assert_eq!(snap[0]["cost"], 0.42);
        assert_eq!(
            session.state.lock().unwrap().last_answer.as_deref(),
            Some("all tests pass")
        );
        assert!(mgr.finish(&session).is_err());
        let report = collect(&session, true, &tokio_util::sync::CancellationToken::new()).unwrap();
        assert!(report.contains("all tests pass"));
        mgr.finish(&session).unwrap();
        assert!(mgr.snapshot().is_empty());

        mgr.shutdown_all();
        assert!(!mgr.report_sock_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
