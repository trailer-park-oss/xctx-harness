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

/// What a tool needs besides its arguments.
pub struct Ctx<'a> {
    pub conn: &'a Connection,
    /// Cancelled when the user interrupts; long-running tools stop early.
    pub cancel: &'a CancellationToken,
}

/// A tool the model can call. Adding one is a `TOOLS` entry plus its `run` function.
pub struct Tool {
    pub name: &'static str,
    /// Short name on the call line, `● Bash  cargo test`.
    pub label: &'static str,
    description: &'static str,
    /// `(name, JSON type)`. `string` arguments are required; `string?` and others are optional.
    args: &'static [(&'static str, &'static str)],
    /// The argument shown after the label.
    pub shown: &'static str,
    run: fn(&Ctx, &Value) -> Result<String>,
}

pub const TOOLS: &[Tool] = &[
    Tool {
        name: "read_file",
        label: "Read",
        description: "Read a text file.",
        args: &[("path", "string")],
        shown: "path",
        run: read_file,
    },
    Tool {
        name: "write_file",
        label: "Write",
        description: "Create or overwrite a file with the given content.",
        args: &[("path", "string"), ("content", "string")],
        shown: "path",
        run: write_file,
    },
    Tool {
        name: "edit_file",
        label: "Edit",
        description: "Replace one exact, unique occurrence of `old` with `new` in a file.",
        args: &[("path", "string"), ("old", "string"), ("new", "string")],
        shown: "path",
        run: edit_file,
    },
    Tool {
        name: "bash",
        label: "Bash",
        description: "Run a shell command in the working directory.",
        args: &[("command", "string")],
        shown: "command",
        run: |ctx, input| bash(arg(input, "command")?, ctx.cancel),
    },
    Tool {
        name: "memory_search",
        label: "Memory",
        description: "Search the user's past coding sessions (Cursor, Claude, Codex, Copilot, this \
                      harness). An empty query lists the most recent sessions. `limit` defaults \
                      to 5, max 20.",
        args: &[("query", "string?"), ("limit", "integer")],
        shown: "query",
        run: memory_search,
    },
];

pub fn find(name: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|tool| tool.name == name)
}

/// JSON schemas for the model.
pub fn definitions() -> Vec<Value> {
    TOOLS
        .iter()
        .map(|tool| {
            let mut properties = serde_json::Map::new();
            let mut required = Vec::new();
            for &(name, kind) in tool.args {
                properties.insert(name.into(), json!({ "type": kind.trim_end_matches('?') }));
                if kind == "string" {
                    required.push(name);
                }
            }
            json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": { "type": "object", "properties": properties, "required": required },
            })
        })
        .collect()
}

/// Every tool runs without asking.
pub fn run(ctx: &Ctx, name: &str, input: &Value) -> Result<String> {
    let tool = find(name).with_context(|| format!("unknown tool `{name}`"))?;
    (tool.run)(ctx, input)
}

fn arg<'a>(input: &'a Value, key: &str) -> Result<&'a str> {
    input[key]
        .as_str()
        .with_context(|| format!("missing string argument `{key}`"))
}

fn read_file(_: &Ctx, input: &Value) -> Result<String> {
    let bytes = fs::read(arg(input, "path")?)?;
    Ok(truncate(String::from_utf8_lossy(&bytes).into_owned()))
}

fn write_file(_: &Ctx, input: &Value) -> Result<String> {
    let (path, content) = (arg(input, "path")?, arg(input, "content")?);
    if let Some(parent) = Path::new(path).parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content)?;
    Ok(format!("wrote {path}"))
}

fn edit_file(_: &Ctx, input: &Value) -> Result<String> {
    let (path, old, new) = (arg(input, "path")?, arg(input, "old")?, arg(input, "new")?);
    ensure!(!old.is_empty(), "`old` must not be empty");
    let text = fs::read_to_string(path)?;
    match text.matches(old).count() {
        0 => bail!("`old` not found in {path}"),
        1 => {}
        n => bail!("`old` matches {n} times in {path}; include more context to make it unique"),
    }
    fs::write(path, text.replacen(old, new, 1))?;
    Ok(format!("edited {path}"))
}

fn memory_search(ctx: &Ctx, input: &Value) -> Result<String> {
    let query = input["query"].as_str().unwrap_or("");
    let limit = input["limit"].as_u64().unwrap_or(5).clamp(1, 20) as usize;
    let hits = search::search(&store::load_all(ctx.conn)?, query, limit);
    if hits.is_empty() {
        return Ok("no matching sessions".into());
    }
    // Past transcripts can contain secrets; scrub before they reach the model.
    let lines: Vec<String> = hits
        .iter()
        .map(|h| {
            redact(&format!(
                "{} [{}] {} session={} turns={}\n  title: {}\n  [{}] {}",
                h.day, h.source, h.project, h.session, h.turns, h.title, h.matched, h.snippet
            ))
            .0
        })
        .collect();
    Ok(lines.join("\n"))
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

#[cfg(test)]
mod tests {
    use super::definitions;

    #[test]
    fn schemas_require_the_string_arguments() {
        let defs = definitions();
        let required = |name: &str| {
            let def = defs
                .iter()
                .find(|d| d["name"] == name)
                .expect("tool exists");
            def["input_schema"]["required"].clone()
        };
        assert_eq!(
            required("edit_file"),
            serde_json::json!(["path", "old", "new"])
        );
        assert_eq!(required("memory_search"), serde_json::json!([]));
        let memory = defs.iter().find(|d| d["name"] == "memory_search").unwrap();
        assert_eq!(
            memory["input_schema"]["properties"]["query"]["type"],
            "string"
        );
        assert_eq!(
            memory["input_schema"]["properties"]["limit"]["type"],
            "integer"
        );
    }
}
