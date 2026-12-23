//! The child edits a copy-on-write checkout. Only reviewed patch bytes reach the parent.
use anyhow::{Context, Result, bail, ensure};
use hypo_core::ui;
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    os::unix::process::CommandExt,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Most output read from a command; `tools::truncate` then keeps its head and tail for the model.
const BASH_MAX_BYTES: usize = 4_000_000;
const BASH_DEFAULT_TIMEOUT: u64 = 60;
const BASH_MAX_TIMEOUT: u64 = 120;

/// Run a shell command scoped to the coding agent's isolated checkout.
pub fn run_bash(root: &Path, input: &Value, cancel: &CancellationToken) -> Result<String> {
    let command = input["command"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("expected a non-empty command")?;
    let timeout_secs = input["timeout"]
        .as_u64()
        .unwrap_or(BASH_DEFAULT_TIMEOUT)
        .clamp(1, BASH_MAX_TIMEOUT);
    run_command(root, command, timeout_secs, cancel)
}

/// `command` under the sandbox with `root` as its working directory and only writable tree.
fn run_command(
    root: &Path,
    command: &str,
    timeout_secs: u64,
    cancel: &CancellationToken,
) -> Result<String> {
    ensure!(!cancel.is_cancelled(), "cancelled");

    let mut child = crate::policy::shell(command, root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .context("failed to spawn shell command")?;

    let pid = child.id() as libc::pid_t;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout
            .take((BASH_MAX_BYTES + 1) as u64)
            .read_to_end(&mut buf);
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr
            .take((BASH_MAX_BYTES + 1) as u64)
            .read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if cancel.is_cancelled() {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
            let _ = child.wait();
            bail!("cancelled");
        }
        if Instant::now() >= deadline {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
            let _ = child.wait();
            bail!("command timed out after {timeout_secs}s");
        }
        std::thread::sleep(Duration::from_millis(25));
    };

    let mut combined = out_handle.join().unwrap_or_default();
    let err_bytes = err_handle.join().unwrap_or_default();
    if !err_bytes.is_empty() {
        if !combined.is_empty() && !combined.ends_with(b"\n") {
            combined.push(b'\n');
        }
        combined.extend_from_slice(&err_bytes);
    }
    let mut text = crate::tools::truncate(String::from_utf8_lossy(&combined).into_owned());
    if !status.success() {
        let code = status
            .code()
            .map_or_else(|| "signal".to_owned(), |c| c.to_string());
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format!("[exit {code}]"));
    }
    Ok(text)
}

pub fn write(root: &Path, tool: &str, input: &Value) -> Result<String> {
    let relative = input["path"].as_str().context("expected a path")?;
    let mut path = root.to_owned();
    let create = tool == "create_file";
    let mut parts = Path::new(relative).components().peekable();
    while let Some(part) = parts.next() {
        if part == Component::CurDir {
            continue;
        }
        let Component::Normal(name) = part else {
            bail!("use a relative path inside the checkout")
        };
        ensure!(
            !name.eq_ignore_ascii_case(".git"),
            "cannot edit Git metadata"
        );
        path.push(name);
        if parts.peek().is_some() {
            if create && !path.try_exists()? {
                fs::create_dir(&path)?;
            }
            ensure!(
                fs::symlink_metadata(&path)?.is_dir(),
                "expected a directory, not a link"
            );
        }
    }
    if create {
        let text = input["text"].as_str().context("expected text")?;
        ensure!(!text.contains('\0'), "expected text");
        fs::File::create_new(&path)?.write_all(text.as_bytes())?;
        return Ok(format!("created {relative}"));
    }
    ensure!(
        fs::symlink_metadata(&path)?.is_file(),
        "expected a regular file"
    );
    ensure!(
        !input["new"].as_str().unwrap_or_default().contains('\0'),
        "expected text"
    );
    crate::tools::replace_unique(&path, input)
}

fn ovnfs(root: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("ovnfs")
        .current_dir(root)
        .args(args)
        .args(["--color", "never"])
        .output()
        .context("coding agents require ovnfs on PATH")?;
    ensure!(
        output.status.success(),
        "ovnfs {}: {}",
        args[0],
        String::from_utf8_lossy(&output.stderr).trim()
    );
    String::from_utf8(output.stdout).context("expected a UTF-8 checkout path or patch")
}

const NO_CHECK: &str = "no check configured (set HARNESS_CHECK or .harness/check)";

pub struct Checkout {
    pub path: PathBuf,
    root: PathBuf,
    name: String,
    review: Option<(String, String)>,
    applied: Vec<String>,
    /// (patch, output) of the last check run in the checkout.
    checked: Option<(String, String)>,
}

impl Checkout {
    pub fn new(root: &Path) -> Result<Self> {
        let prefix = Command::new("git")
            .current_dir(root)
            .args(["rev-parse", "--show-prefix"])
            .output()?;
        ensure!(
            prefix.status.success() && prefix.stdout == b"\n",
            "start /code at the Git project root"
        );
        let name = format!("deck-{}", Uuid::new_v4().simple());
        let path = PathBuf::from(ovnfs(root, &["new", "--name", &name])?.trim_end());
        ensure!(
            path.is_absolute() && path.is_dir() && path.canonicalize()? != root,
            "invalid ovnfs checkout"
        );
        Ok(Self {
            path,
            root: root.to_owned(),
            name,
            review: None,
            applied: Vec::new(),
            checked: None,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn discard(&mut self) -> Result<()> {
        ovnfs(&self.root, &["rm", &self.name])?;
        self.name.clear();
        Ok(())
    }

    pub fn pending(&self) -> Result<String> {
        let patch = ovnfs(&self.root, &["diff", &self.name, "-p"])?;
        let mut pending = String::new();
        for file in files(&patch)? {
            if !self.applied.iter().any(|old| old == file) {
                pending.push_str(file);
            }
        }
        Ok(pending)
    }

    pub fn has_pending(&self) -> Result<bool> {
        Ok(!self.pending()?.is_empty())
    }

    /// Compact summary of pending changes, e.g. `"+12 -3 · 2 files"`.
    pub fn diff_stat(&self) -> Option<String> {
        if self.name.is_empty() {
            return None;
        }
        let patch = self.pending().ok()?;
        format_patch_stat(&patch)
    }

    /// The configured project check: `HARNESS_CHECK`, else the first line of `.harness/check`.
    fn check_command(&self) -> Option<String> {
        std::env::var("HARNESS_CHECK")
            .ok()
            .or_else(|| fs::read_to_string(self.root.join(".harness/check")).ok())
            .and_then(|s| {
                s.lines()
                    .find(|l| !l.trim().is_empty())
                    .map(|l| l.trim().to_owned())
            })
    }

    /// The project check run inside this agent's checkout (sandboxed to it), so the report the
    /// parent reads says whether the child's own changes pass. Output keeps its head and tail.
    /// Repeated calls for the same patch reuse the first result.
    pub fn run_check_in_checkout(&mut self, cancel: &CancellationToken) -> String {
        let Some(cmd) = self.check_command() else {
            return NO_CHECK.into();
        };
        let patch = self.pending().unwrap_or_default();
        if let Some((seen, result)) = &self.checked
            && *seen == patch
        {
            return result.clone();
        }
        match run_command(&self.path, &cmd, 300, cancel) {
            Ok(result) => {
                self.checked = Some((patch, result.clone()));
                result
            }
            Err(e) => format!("check could not complete: {e}"),
        }
    }

    /// The project check run in the project root, after a patch was applied.
    pub fn run_check(&self, cancel: &CancellationToken) -> String {
        let Some(cmd) = self.check_command() else {
            return NO_CHECK.into();
        };
        let quoted = format!("'{}'", self.root.to_string_lossy().replace('\'', "'\\''"));
        crate::tools::bash(
            &format!("cd {quoted} && {cmd}"),
            cancel,
            Duration::from_secs(300),
        )
        .unwrap_or_else(|e| format!("check could not complete: {e}"))
    }

    pub fn handoff_value(&mut self, apply: Option<(&str, &str)>) -> Result<Value> {
        if let Some((token, selection)) = apply {
            let count = self.apply(token, selection)?;
            let remaining = self
                .pending()
                .ok()
                .and_then(|p| files(&p).ok().map(|f| f.len()))
                .unwrap_or(0);
            return Ok(json!({
                "applied": count,
                "remaining_files": remaining,
                "message": format!("Applied {count} file(s) unstaged. Verify in the parent before finishing."),
            }));
        }
        let patch = self.pending()?;
        if patch.is_empty() {
            return Ok(json!({
                "files": [],
                "message": "No pending changes",
            }));
        }
        ensure!(
            patch.len() <= 100_000,
            "patch too large for one model review; use /agents diff for manual review"
        );
        let file_list = patch_file_names(&patch);
        let diff_stat = format_patch_stat(&patch);
        let mut numbered = String::new();
        for (index, file) in files(&patch)?.into_iter().enumerate() {
            numbered.push_str(&format!("[{}] ", index + 1));
            numbered.push_str(file);
        }
        let key = self.record(patch);
        Ok(json!({
            "review_key": key,
            "files": file_list,
            "diff_stat": diff_stat,
            "patch": numbered,
        }))
    }

    fn record(&mut self, patch: String) -> String {
        let key = Uuid::new_v4().simple().to_string()[..8].to_owned();
        self.review = Some((key.clone(), patch));
        key
    }

    fn apply(&mut self, token: &str, selection: &str) -> Result<usize> {
        let patch = self.pending()?;
        self.apply_reviewed(&patch, token, selection)
    }

    fn apply_reviewed(&mut self, patch: &str, token: &str, selection: &str) -> Result<usize> {
        ensure!(
            self.review
                .as_ref()
                .is_some_and(|(key, reviewed)| key == token && reviewed == patch),
            "missing or stale review; review the current diff first"
        );
        let files = files(patch)?;
        let mut selected = vec![selection == "all"; files.len()];
        if selection != "all" {
            for n in selection.split(',') {
                let i = n
                    .parse::<usize>()
                    .context("expected comma-separated file numbers")?;
                ensure!((1..=files.len()).contains(&i), "invalid file number {i}");
                selected[i - 1] = true;
            }
        }
        let chosen: Vec<_> = files
            .into_iter()
            .zip(selected)
            .filter_map(|(file, take)| take.then_some(file))
            .collect();
        apply_files(&self.root, &chosen)?;
        self.applied.extend(chosen.iter().map(|s| s.to_string()));
        self.review = None;
        Ok(chosen.len())
    }

    pub fn review(&mut self, agent: &str, apply: Option<(&str, &str)>) -> Result<String> {
        if let Some((token, selection)) = apply {
            let count = self.apply(token, selection)?;
            return Ok(format!(
                "Applied {count} file(s) to the working tree · /agents diff {agent} to review remaining edits"
            ));
        }
        let patch = self.pending()?;
        if patch.is_empty() {
            self.review = None;
            return Ok(format!("No pending changes · {}", self.path.display()));
        }
        let mut display = String::new();
        for (i, file) in files(&patch)?.into_iter().enumerate() {
            for line in file.lines() {
                let line: String = line
                    .chars()
                    .map(|c| {
                        if c.is_control() && c != '\t' {
                            '�'
                        } else {
                            c
                        }
                    })
                    .collect();
                let styled = match line.as_bytes().first() {
                    Some(b'+') => ui::green(&line),
                    Some(b'-') => ui::red(&line),
                    Some(b'@') => ui::accent(&line),
                    _ if line.starts_with("diff --git ") => {
                        ui::bold(&format!("\n  [{}] {line}", i + 1))
                    }
                    _ => line,
                };
                display.push_str(&styled);
                display.push('\n');
            }
        }
        crate::term::note(&display);
        let key = self.record(patch);
        let hint = format!(
            "Apply: /agents apply {agent} {key} all  ·  replace all with file numbers, e.g. 1,3"
        );
        Ok(hint)
    }
}

impl Drop for Checkout {
    fn drop(&mut self) {
        if self.name.is_empty() {
            return;
        }
        if self.pending().is_ok_and(|p| p.is_empty()) && self.discard().is_ok() {
            return;
        }
        eprintln!(
            "Retained coding checkout {} at {}",
            self.name,
            self.path.display()
        );
    }
}

fn patch_file_names(patch: &str) -> Vec<String> {
    let Ok(chunks) = files(patch) else {
        return Vec::new();
    };
    chunks
        .into_iter()
        .enumerate()
        .map(|(i, chunk)| {
            let path = chunk
                .lines()
                .next()
                .and_then(|line| line.strip_prefix("diff --git "))
                .and_then(|rest| rest.split_once(" b/").map(|(_, b)| b))
                .unwrap_or("unknown");
            format!("{}: {path}", i + 1)
        })
        .collect()
}

fn format_patch_stat(patch: &str) -> Option<String> {
    let chunks = files(patch).ok()?;
    if chunks.is_empty() {
        return None;
    }
    let mut added = 0usize;
    let mut removed = 0usize;
    for chunk in &chunks {
        for line in chunk.lines() {
            if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff --git ")
            {
                continue;
            }
            if line.starts_with('+') {
                added += 1;
            } else if line.starts_with('-') {
                removed += 1;
            }
        }
    }
    let count = chunks.len();
    let noun = if count == 1 { "file" } else { "files" };
    Some(format!("+{added} -{removed} · {count} {noun}"))
}

/// Inspect or remove orphaned `deck-*` ovnfs checkouts for `root` that are not in `active_names`.
pub fn clean_orphaned(root: &Path, active_names: &[String], prune: bool) -> Result<String> {
    let raw = ovnfs(root, &["ls", "--json"])?;
    let parsed: Value = serde_json::from_str(&raw).context("unexpected ovnfs ls --json output")?;
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_owned());
    let mut orphaned: Vec<(String, String)> = Vec::new();
    collect_orphaned(&parsed, &canonical_root, active_names, &mut orphaned);
    orphaned.sort_by(|a, b| a.0.cmp(&b.0));
    orphaned.dedup_by(|a, b| a.0 == b.0);
    if orphaned.is_empty() {
        return Ok("No orphaned deck-* checkouts for this repository.".into());
    }
    if !prune {
        let mut out = format!(
            "Found {} orphaned checkout(s) · run `/agents clean prune` to remove:\n",
            orphaned.len()
        );
        for (name, path) in &orphaned {
            out.push_str(&format!("  {name}  {path}\n"));
        }
        return Ok(out.trim_end().to_owned());
    }
    let mut removed = Vec::new();
    let mut failed = Vec::new();
    for (name, _) in &orphaned {
        match ovnfs(root, &["rm", name]) {
            Ok(_) => removed.push(name.as_str()),
            Err(err) => failed.push(format!("{name}: {err:#}")),
        }
    }
    let mut summary = format!("Removed {} orphaned checkout(s).", removed.len());
    if !failed.is_empty() {
        summary.push_str(&format!("\nFailed: {}", failed.join("; ")));
    }
    Ok(summary)
}

fn collect_orphaned(
    value: &Value,
    root: &Path,
    active_names: &[String],
    out: &mut Vec<(String, String)>,
) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_orphaned(item, root, active_names, out);
            }
        }
        Value::Object(map) => {
            if let Some(name) = map.get("name").and_then(Value::as_str)
                && name.starts_with("deck-")
                && !active_names.iter().any(|a| a == name)
            {
                let source_matches = map
                    .get("source")
                    .and_then(Value::as_str)
                    .map(|s| {
                        Path::new(s)
                            .canonicalize()
                            .unwrap_or_else(|_| PathBuf::from(s))
                            == root
                    })
                    .unwrap_or(true);
                if source_matches {
                    let path = map
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    out.push((name.to_owned(), path));
                }
            }
            for v in map.values() {
                if v.is_array() || v.is_object() {
                    collect_orphaned(v, root, active_names, out);
                }
            }
        }
        _ => {}
    }
}

fn files(patch: &str) -> Result<Vec<&str>> {
    let mut files = Vec::new();
    let mut rest = patch;
    while !rest.is_empty() {
        ensure!(rest.starts_with("diff --git "), "unsupported patch format");
        let end = rest.find("\ndiff --git ").map_or(rest.len(), |i| i + 1);
        let file = &rest[..end];
        ensure!(
            !file.contains("\nBinary files ") && !file.contains("\nGIT binary patch"),
            "binary changes require manual review"
        );
        files.push(file);
        rest = &rest[end..];
    }
    Ok(files)
}

fn apply_files(root: &Path, files: &[&str]) -> Result<()> {
    // One git apply checks every hunk before writing. Never use --reject or touch the index.
    ensure!(!files.is_empty(), "no files selected");
    let mut child = Command::new("git")
        .current_dir(root)
        .args(["apply", "--whitespace=nowarn", "-"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    let sent = files
        .iter()
        .try_for_each(|file| input.write_all(file.as_bytes()));
    drop(input);
    let output = child.wait_with_output()?;
    ensure!(
        output.status.success(),
        "cannot apply reviewed changes: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(sent?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn writes_reject_links_traversal_and_overwrites() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&root).unwrap();
        std::os::unix::fs::symlink(&root, root.join("link")).unwrap();
        let create = |path: &str| write(&root, "create_file", &json!({"path":path,"text":"first"}));
        create("src/a").unwrap();
        for path in ["../escape", "link/a", ".git/config", "src/a"] {
            assert!(create(path).is_err());
        }
        assert_eq!(fs::read_to_string(root.join("src/a")).unwrap(), "first");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn agent_cannot_apply_stale_or_unselected_changes() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&root).unwrap();
        let mut work = Checkout {
            path: root.clone(),
            root: root.clone(),
            name: String::new(),
            review: None,
            applied: Vec::new(),
            checked: None,
        };
        let patch = "diff --git a/a b/a\nnew file mode 100644\n--- /dev/null\n+++ b/a\n@@ -0,0 +1 @@\n+first\ndiff --git a/b b/b\nnew file mode 100644\n--- /dev/null\n+++ b/b\n@@ -0,0 +1 @@\n+second\n";
        let key = work.record(patch.to_owned());
        assert!(
            work.apply_reviewed(&patch.replace("first", "later"), &key, "all")
                .is_err()
        );
        assert!(work.apply_reviewed(patch, &key, "2,3").is_err());
        assert!(!root.join("b").exists());
        assert_eq!(work.apply_reviewed(patch, &key, "2").unwrap(), 1);
        assert_eq!(fs::read_to_string(root.join("b")).unwrap(), "second\n");
        assert!(work.apply_reviewed(patch, &key, "1").is_err());
        assert!(!root.join("a").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn conflicts_leave_other_files_and_dirty_parent_intact() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a"), "original\n").unwrap();
        fs::write(root.join("b"), "mine\n").unwrap();
        let patch = "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-original\n+changed\ndiff --git a/b b/b\n--- a/b\n+++ b/b\n@@ -1 +1 @@\n-original\n+other\n";
        let changes = files(patch).unwrap();
        assert!(apply_files(&root, &changes).is_err());
        assert_eq!(fs::read_to_string(root.join("a")).unwrap(), "original\n");
        apply_files(&root, &changes[..1]).unwrap();
        assert_eq!(fs::read_to_string(root.join("a")).unwrap(), "changed\n");
        assert_eq!(fs::read_to_string(root.join("b")).unwrap(), "mine\n");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn project_check_reports_pass_fail_and_missing() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir_all(root.join(".harness")).unwrap();
        let work = Checkout {
            path: root.clone(),
            root: root.clone(),
            name: String::new(),
            review: None,
            applied: Vec::new(),
            checked: None,
        };
        let cancel = CancellationToken::new();
        assert!(work.run_check(&cancel).contains("no check configured"));
        fs::write(root.join(".harness/check"), "echo fine\n").unwrap();
        let pass = work.run_check(&cancel);
        assert!(pass.contains("fine") && pass.contains("[exit 0]"));
        fs::write(root.join(".harness/check"), "echo broken; exit 3\n").unwrap();
        let fail = work.run_check(&cancel);
        assert!(fail.contains("broken") && fail.contains("[exit 3]"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn check_in_checkout_runs_there_and_reuses_the_result_for_the_same_patch() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let path = root.join("checkout");
        fs::create_dir_all(root.join(".harness")).unwrap();
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("marker"), "in-the-checkout").unwrap();
        fs::write(root.join(".harness/check"), "cat marker; exit 2\n").unwrap();
        let mut work = Checkout {
            path: path.clone(),
            root: root.clone(),
            name: String::new(),
            review: None,
            applied: Vec::new(),
            checked: None,
        };
        let cancel = CancellationToken::new();
        let first = work.run_check_in_checkout(&cancel);
        assert!(
            first.contains("in-the-checkout") && first.contains("[exit 2]"),
            "{first}"
        );
        // No ovnfs here, so the patch is always empty: the second call is served from the cache.
        fs::write(root.join(".harness/check"), "echo changed\n").unwrap();
        assert_eq!(work.run_check_in_checkout(&cancel), first);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn patch_stat_and_file_names_parse_unified_diffs() {
        let patch = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1,2 @@\n-old\n+new1\n+new2\ndiff --git a/b.txt b/b.txt\nnew file mode 100644\n--- /dev/null\n+++ b/b.txt\n@@ -0,0 +1 @@\n+hello\n";
        assert_eq!(format_patch_stat(patch).as_deref(), Some("+3 -1 · 2 files"));
        assert_eq!(patch_file_names(patch), vec!["1: src/a.rs", "2: b.txt"]);
    }

    #[test]
    fn run_bash_executes_in_checkout_and_respects_cancel() {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&root).unwrap();
        let cancel = CancellationToken::new();
        let out = run_bash(&root, &json!({"command": "pwd && echo ok"}), &cancel).unwrap();
        assert!(out.contains("ok"));
        let non_zero = run_bash(&root, &json!({"command": "exit 7"}), &cancel).unwrap();
        assert!(non_zero.contains("[exit 7]"));
        cancel.cancel();
        assert!(run_bash(&root, &json!({"command": "echo hi"}), &cancel).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
