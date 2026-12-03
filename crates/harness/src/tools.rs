//! Tools the model can call. Each returns text; an `Err` is sent back to the
//! model as an error result so it can recover.

use anyhow::{Context, Result, bail, ensure};
use hypo_core::{
    redact::redact,
    search,
    store::{self, Connection},
};
use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const MAX_OUTPUT_BYTES: usize = 30_000;

pub fn definitions() -> Vec<Value> {
    let tool = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({
            "name": name,
            "description": description,
            "input_schema": { "type": "object", "properties": properties, "required": required },
        })
    };
    let string = json!({ "type": "string" });
    vec![
        tool(
            "read_file",
            "Read a text file.",
            json!({ "path": string }),
            &["path"],
        ),
        tool(
            "write_file",
            "Create or overwrite a file with the given content.",
            json!({ "path": string, "content": string }),
            &["path", "content"],
        ),
        tool(
            "edit_file",
            "Replace one exact, unique occurrence of `old` with `new` in a file.",
            json!({ "path": string, "old": string, "new": string }),
            &["path", "old", "new"],
        ),
        tool(
            "bash",
            "Run a shell command in the working directory.",
            json!({ "command": string }),
            &["command"],
        ),
        tool(
            "memory_search",
            "Search the user's past coding sessions (Cursor, Claude, Codex, Copilot, this harness). \
             An empty query lists the most recent sessions.",
            json!({ "query": string, "limit": { "type": "integer", "description": "default 5, max 20" } }),
            &[],
        ),
    ]
}

/// Every tool runs without asking. A cancelled `cancel` stops a running `bash` command.
pub fn run(
    conn: &Connection,
    name: &str,
    input: &Value,
    cancel: &CancellationToken,
) -> Result<String> {
    let arg = |key: &str| {
        input[key]
            .as_str()
            .with_context(|| format!("missing string argument `{key}`"))
    };
    match name {
        "read_file" => {
            let bytes = fs::read(arg("path")?)?;
            Ok(truncate(String::from_utf8_lossy(&bytes).into_owned()))
        }
        "write_file" => {
            let (path, content) = (arg("path")?, arg("content")?);
            if let Some(parent) = Path::new(path).parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, content)?;
            Ok(format!("wrote {path}"))
        }
        "edit_file" => {
            let (path, old, new) = (arg("path")?, arg("old")?, arg("new")?);
            ensure!(!old.is_empty(), "`old` must not be empty");
            let text = fs::read_to_string(path)?;
            match text.matches(old).count() {
                0 => bail!("`old` not found in {path}"),
                1 => {}
                n => bail!(
                    "`old` matches {n} times in {path}; include more context to make it unique"
                ),
            }
            fs::write(path, text.replacen(old, new, 1))?;
            Ok(format!("edited {path}"))
        }
        "bash" => {
            let command = arg("command")?;
            bash(command, cancel)
        }
        "memory_search" => {
            let query = input["query"].as_str().unwrap_or("");
            let limit = input["limit"].as_u64().unwrap_or(5).clamp(1, 20) as usize;
            let hits = search::search(&store::load_all(conn)?, query, limit);
            if hits.is_empty() {
                return Ok("no matching sessions".into());
            }
            // Past transcripts can contain secrets; scrub before they reach the model.
            let lines: Vec<String> = hits
                .iter()
                .map(|h| {
                    redact(&format!(
                        "{} [{}] {} session={} turns={}\n  title: {}\n  [{}] {}",
                        h.day,
                        h.source,
                        h.project,
                        h.session,
                        h.turns,
                        h.title,
                        h.matched,
                        h.snippet
                    ))
                    .0
                })
                .collect();
            Ok(lines.join("\n"))
        }
        _ => bail!("unknown tool `{name}`"),
    }
}

/// Runs `command` in its own process group, so cancelling kills everything it started.
/// Stdin is closed: the prompt owns the keyboard.
fn bash(command: &str, cancel: &CancellationToken) -> Result<String> {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let collect = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            bytes
        })
    };
    let stdout = collect(Box::new(child.stdout.take().expect("piped")));
    let stderr = collect(Box::new(child.stderr.take().expect("piped")));
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if cancel.is_cancelled() {
            // SAFETY: signals the process group created above; a stale id at worst fails.
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            let _ = child.wait();
            bail!("interrupted by user");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut text = String::from_utf8_lossy(&stdout.join().unwrap_or_default()).into_owned();
    text.push_str(&String::from_utf8_lossy(&stderr.join().unwrap_or_default()));
    text.push_str(&format!("\n[exit {}]", status.code().unwrap_or(-1)));
    Ok(truncate(text))
}

fn truncate(mut text: String) -> String {
    if text.len() > MAX_OUTPUT_BYTES {
        let mut end = MAX_OUTPUT_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let dropped = text.len() - end;
        text.truncate(end);
        text.push_str(&format!("\n…[truncated {dropped} bytes]"));
    }
    text
}
