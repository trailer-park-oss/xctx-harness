//! Commands shared by the composer, native Deck and model.
use crate::{
    agents,
    llm::{self, Llm},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

pub const GUIDANCE: &str = "\nAgent Deck (interactive session):
When the user requests a background agent or delegated edits, call `spawn` once per independent assignment. \
Give each a self-contained objective, scope paths, 'done when' and what is already known, plus constraints. Keep write scopes disjoint. \
Research is read-only (optional folder). For coding set coding=true, omit folder and start at a Git root with ovnfs on PATH. \
A coding agent edits text and runs focused tests/linters via bash in a private checkout, and never edits the parent directly; its report ends with the project check run in that checkout. \
Optional model and thinking (off|minimal|low|medium|high|xhigh|max) override defaults per agent. \
Four cards maximum, $1 default reported-cost budget each, checked between calls; unpriced calls may report zero. \
Do not silently switch to direct edits on failure. A returned ID means started, not finished. \
Manage your own handoffs. Call spawn directly once per assignment, batching independent calls in one reply. \
Set background=true only for launch-only requests. Otherwise the harness collects structured JSON (id, name, state, report, review_key, files, patch). \
Never respawn running work. Use `agents` (accepts id, prefix, or @name) with action=wait if still running, or report for uncollected completed work. \
For needs-you, relay the question and suggest @name <reply>. Never treat a question or timeout as a final report. \
Synthesize research directly. For requested implementation, inspect the returned patch (agents action=review if missing), \
and action=apply with id, the returned review_key in review, and files=all or a comma-separated selection. For a diff over about 100 lines, optionally call agents action=critique with the id first: an independent reviewer that sees only the task and the patch returns a verdict and issues. Verify changes in the parent. After apply the harness runs the project check and returns it as `check`; \
treat a failing check as unfinished work, fix it, and never finish or retire an agent whose changes fail it. \
Only apply in-scope requested edits. For review-only, status, or user-managed work, leave the card and files alone. \
If stale, review again; on conflicts leave pending edits intact. Use action=finish on your own collected agents after integration and verification \
to release their slots. Never delete unapplied edits. Do not run slash commands in bash.\n";

pub fn check_budget(limit: f64) -> Result<()> {
    ensure!(
        limit.is_finite() && limit > 0.,
        "budget must be positive USD"
    );
    Ok(())
}

fn normalize_task(task: &str) -> String {
    task.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

/// Parse `/spawn` or `/code` arguments, extracting optional leading `--model`/`-m` and `--think`/`-t`.
pub fn parse_spawn_args(raw: &str, coding: bool) -> Result<Value> {
    let mut rest = raw.trim();
    let mut model: Option<String> = None;
    let mut thinking: Option<String> = None;
    loop {
        if let Some(after) = rest
            .strip_prefix("--model ")
            .or_else(|| rest.strip_prefix("-m "))
        {
            let after = after.trim_start();
            let (val, tail) = after.split_once(char::is_whitespace).unwrap_or((after, ""));
            ensure!(!val.is_empty(), "expected a model after --model");
            model = Some(val.to_owned());
            rest = tail.trim_start();
        } else if let Some(after) = rest
            .strip_prefix("--think ")
            .or_else(|| rest.strip_prefix("--thinking "))
            .or_else(|| rest.strip_prefix("-t "))
        {
            let after = after.trim_start();
            let (val, tail) = after.split_once(char::is_whitespace).unwrap_or((after, ""));
            ensure!(!val.is_empty(), "expected a thinking level after --think");
            thinking = Some(val.to_owned());
            rest = tail.trim_start();
        } else {
            break;
        }
    }
    let mut obj = serde_json::json!({ "task": rest, "coding": coding });
    if let Some(m) = model {
        obj["model"] = serde_json::json!(m);
    }
    if let Some(t) = thinking {
        obj["thinking"] = serde_json::json!(t);
    }
    Ok(obj)
}

pub fn spawn(input: &Value, parent: &str, llm: &Llm) -> Result<String> {
    let task = input["task"].as_str().context("expected a task")?.trim();
    ensure!(
        !task.is_empty() && !task.starts_with('/'),
        "provide a task, not a command"
    );
    let budget = input
        .get("budget")
        .map_or(Ok(1.), |v| v.as_f64().context("expected a USD budget"))?;
    check_budget(budget)?;
    let root = std::env::current_dir()?.canonicalize()?;
    let path = input
        .get("folder")
        .map_or(Ok("."), |v| v.as_str().context("expected folder"))?;
    let folder = root.join(path).canonicalize()?;
    ensure!(
        folder.is_dir() && folder.starts_with(root),
        "expected a folder under the working directory"
    );
    let existing = agents::snapshot();
    let needle = normalize_task(task);
    if let Some(dup) = existing.iter().find(|r| {
        matches!(field(r, "state"), "running" | "needs-you")
            && normalize_task(field(r, "task")) == needle
    }) {
        bail!(
            "agent @{} ({}) is already running that task; use agents action=wait with id {}",
            field(dup, "name"),
            field(dup, "id"),
            field(dup, "id")
        );
    }
    ensure!(
        existing.len() < 4,
        "Deck full; discard a finished agent first"
    );
    let coding = input.get("coding").map_or(Ok(false), |v| {
        v.as_bool().context("expected coding boolean")
    })?;
    ensure!(
        !coding || folder == std::env::current_dir()?,
        "coding agents require the project root"
    );
    let model = input
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| llm.name());
    let thinking = match input
        .get("thinking")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(level) => {
            ensure!(
                matches!(
                    level,
                    "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
                ),
                "invalid thinking level `{level}`; expected off|minimal|low|medium|high|xhigh|max"
            );
            level
        }
        None => llm::thinking_name(llm.thinking()),
    };
    agents::start(task, &folder, budget, parent, &model, thinking, coding)
}

fn field<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap_or_default()
}

pub fn summary(row: &Value) -> String {
    let name = field(row, "name");
    let state = field(row, "state");
    let cost = row["cost"].as_f64().unwrap_or_default();
    let task = field(row, "task");
    format!("@{name}  {state}  ${cost:.4}  {task}")
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

fn resolve<'a>(rows: &'a [Value], target: &str) -> Result<&'a str> {
    let target = target.trim_start_matches('@');
    ensure!(!target.is_empty(), "expected an agent name or id");
    let mut matches = rows
        .iter()
        .filter(|r| field(r, "name") == target || field(r, "id").starts_with(target));
    let row = matches.next().context("no matching agent; see /agents")?;
    ensure!(matches.next().is_none(), "ambiguous agent id");
    Ok(field(row, "id"))
}

pub fn command(args: &str) -> Result<String> {
    let rows = agents::snapshot();
    if args.is_empty() {
        if rows.is_empty() {
            return Ok("No agents · /spawn <task>".into());
        }
        return Ok(rows
            .iter()
            .map(|r| format!("{}  ·  harness attach {}", summary(r), field(r, "id")))
            .collect::<Vec<_>>()
            .join("\n"));
    }
    if args == "clean" || args.starts_with("clean ") {
        let rest = args.strip_prefix("clean").unwrap_or("").trim();
        let prune = match rest {
            "" => false,
            "prune" | "--prune" => true,
            _ => bail!("expected `/agents clean` or `/agents clean prune`"),
        };
        let root = std::env::current_dir()?.canonicalize()?;
        let active = agents::active_checkout_names();
        return crate::coding::clean_orphaned(&root, &active, prune);
    }
    let (action, target) = args
        .split_once(' ')
        .context("/agents stop|merge|discard|show|diff|clean <name>")?;
    let mut fields = target.split_whitespace();
    let id = resolve(&rows, fields.next().unwrap_or_default())?;
    if action == "apply" {
        let token = fields
            .next()
            .context("review the changes first with /agents diff <name>")?;
        let selection = fields
            .next()
            .context("select file numbers like 1,3 or all")?;
        ensure!(
            fields.next().is_none(),
            "expected one comma-separated selection"
        );
        return agents::review(id, Some((token, selection)))?.context("not a coding agent");
    }
    ensure!(fields.next().is_none(), "expected one agent name");
    if matches!(action, "merge" | "diff") {
        if let Some(message) = agents::review(id, None)? {
            return Ok(message);
        }
        ensure!(action != "diff", "not a coding agent");
    }
    match action {
        "stop" => agents::stop(id)?,
        "discard" => agents::discard(id)?,
        "show" => return agents::answer(id),
        "merge" => {
            let answer = agents::answer(id)?;
            crate::term::insert_report(id, &answer);
            return Ok("Report added to your draft · review and send".into());
        }
        _ => bail!("expected stop, discard, show or merge"),
    }
    Ok(format!("{action} · {target}"))
}

pub fn route(line: &str) -> Result<String> {
    let (name, text) = line
        .split_once(char::is_whitespace)
        .context("expected @name <message>")?;
    let text = text.trim();
    ensure!(
        !text.is_empty()
            && !text.starts_with('/')
            && !text
                .chars()
                .any(|c| c.is_control() && c != '\n' && c != '\t'),
        "send a message, not a command"
    );
    let rows = agents::snapshot();
    if name == "@all" {
        let mut sent = 0;
        for row in &rows {
            if !matches!(field(row, "state"), "failed" | "stopped") {
                agents::send(field(row, "id"), text)?;
                sent += 1;
            }
        }
        ensure!(sent > 0, "no active agents");
    } else {
        agents::send(resolve(&rows, name)?, text)?;
    }
    Ok(format!("Sent to {name}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ambiguous_prefix_never_routes_to_the_first_child() {
        let rows = [
            json!({"name":"mint","id":"abc"}),
            json!({"name":"sky","id":"abd"}),
        ];
        assert!(resolve(&rows, "ab").is_err());
        assert_eq!(resolve(&rows, "@sky").unwrap(), "abd");
        assert!(resolve(&rows, "@").is_err());
    }
    #[test]
    fn invalid_budgets_do_not_start_children() {
        for limit in [0., -1., f64::NAN, f64::INFINITY] {
            assert!(check_budget(limit).is_err());
        }
    }
}
