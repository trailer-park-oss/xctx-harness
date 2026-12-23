# Work items

Rust workspace: `crates/hypo-core` (hypomnema port + `hypo` CLI) and `crates/harness` (coding harness).
Sizes: S < half a day, M ~1-2 days, L > 2 days. Priority: P0 safety/correctness, P1 usability, P2 capability.

## Done

- [x] Port of hypomnema core: parsers (Cursor, Claude, Claude UI, Codex, Copilot), SQLite store, session search, redaction, resume command. Verified record-id parity with Python on 14 days of real transcripts.
- [x] `hypo` CLI: `sync`, `search`, `recent`, `resume`.
- [x] Minimal harness: Anthropic client, agent loop, tools (`read_file`, `write_file`, `edit_file`, `bash`, `memory_search`), y/N approvals, session JSONL log indexed as the `Harness` source, recent-sessions context in the system prompt.

## P0: safety and correctness

### H-1 Bash timeout and Ctrl-C cancel (S-M)
Why: a hung command blocks the session; Ctrl-C kills the whole process.
Scope: `harness/src/tools.rs` (`bash`), `harness/src/agent.rs`, `harness/src/main.rs`.
- [ ] `bash` has a timeout (default 120 s, `--bash-timeout`), kills the whole process group, returns partial output plus `[timed out after Ns]`.
- [ ] Ctrl-C during a tool call or model call aborts the current turn and returns to the `>` prompt; a second Ctrl-C at the prompt exits.
- [ ] No orphaned child processes after a timeout or cancel (checked with a `sleep 300` child).

### H-2 Retries with backoff (S)
Why: any 429, 5xx, or network blip ends the turn today.
Scope: `harness/src/llm.rs`.
- [ ] Retry on network errors and statuses 408, 429, 500, 502, 503, 529: exponential backoff from 2 s, max 3 retries, honor `retry-after`.
- [ ] No retry on other 4xx (auth, bad request, retired model); the API message is shown as now.
- [ ] A notice on stderr per retry. Tested with the mock server returning 429 then 200.

### H-3 Permission modes and sandbox (M-L)
Why: `--yes` is all-or-nothing, and nothing limits what `bash` or file tools can touch.
Scope: `harness/src/tools.rs`, `harness/src/main.rs`, new `harness/src/policy.rs`.
- [ ] Replace `--yes` with modes: `ask` (default), `read-only`, `auto`.
- [ ] `edit_file` and `bash` writes limited to the working directory unless approved.
- [ ] Optional allow/deny rules for `bash` commands.
- [ ] Run `bash` in a sandbox (macOS `sandbox-exec`, or a container) with write access limited to the working directory; documented limits.
- [ ] Denied actions return a clear error to the model.

## P1: usability

### H-4 Streaming (M)
Depends on: H-1 (cancel).
Scope: `harness/src/llm.rs`, `harness/src/agent.rs`.
- [ ] Request `stream: true`, parse SSE events, print text deltas as they arrive.
- [ ] Assemble `tool_use` blocks from `input_json_delta` events; handle `stop_reason`.
- [ ] Ctrl-C aborts the stream cleanly.

### H-5 Context compaction (M-L)
Depends on: H-6 (stable message format).
Scope: new `harness/src/compaction.rs`, `harness/src/agent.rs`.
- [x] Estimate token usage from the API response `usage` field.
- [x] When near the model limit, summarize older messages with the model and keep the most recent messages verbatim. Now in two stages: past 70% of the window old tool output is replaced by placeholders (spilled to `.harness/cache/`, only when it frees about 5k tokens); the hard threshold summarizes in fixed sections, carries an earlier summary forward whole and injects `.harness/progress.md`.
- [x] Never split a `tool_use` from its `tool_result`.
- [ ] Persist the compaction in the session log. (The compacted conversation is saved for `--resume`; the JSONL log is not rewritten. Not verified further.)
- [x] Offline probe test for the deterministic parts (`probe_fixed_facts_survive_two_compactions`). A live probe against a real model is described in the README and has not been run.

### H-6 Full transcript logging and resume (M)
Scope: `harness/src/session.rs`, `harness/src/main.rs`, `hypo-core/src/parse.rs`.
- [ ] Log every message block including tool calls and results, with a schema version.
- [ ] Keep `role` and `text` lines for user/assistant text so the `Harness` parser and the Python version still work.
- [ ] `harness --resume <session-id-prefix>` restores `messages`.
- [ ] Tool output in the log is redacted.

### H-7 Project instruction files (S)
Scope: `harness/src/main.rs` (`system_prompt`).
- [x] Read `AGENTS.md` / `CLAUDE.md` from the working directory up to the git root.
- [x] Size cap, and a startup line listing which files were loaded.

### H-8 Memory search at scale (M)
Why: `search` loads every row on each query.
Scope: `hypo-core/src/store.rs`, `hypo-core/src/search.rs`.
- [ ] SQLite FTS5 index kept in sync with `activity`.
- [ ] Query filtered in SQL first, ranked in Rust.
- [ ] Typo-tolerant tier (parity with Python `search_memories`).
- [ ] Benchmarked on the real database before and after.

## Agent quality (evals, completion, output)

- [x] `evals/run.sh --repeat K`, per-task pass counts, tool-call and cost columns; 19 tasks, all validated offline (check fails before the agent acts). Live pass rates have not been measured.
- [x] Completion gate: system prompt line plus one nudge per turn when files were edited and no command ran since (unit-tested decision function).
- [x] Long command output keeps a 20 KB head and 8 KB tail, with the full text in a temp file.
- [x] Coding agents run commands in their sandboxed checkout; the project check runs in the checkout and is appended to their report; opt-in independent `critique` of a patch.
- [x] One-shot prompt omits browser and widget guidance (non-interactive prompt 3,776 to 3,036 bytes including the additions above).

## P2: capability

### H-9 Subagents, parallel read-only tools (L)
- [x] Run independent read-only calls (`memory_search`, `web_search`) from one model reply in parallel; results keep input order. `bash` is deliberately excluded and stays serial. Unit-tested with fake jobs; not exercised against a live model.
- [x] `task` tool that runs a subagent with its own context and returns a summary (now structured JSON findings, a USD cap, optional cheaper model via `HARNESS_CHEAP_MODEL`, repeat and budget stops).
Superseded for the UI by S-1…S-9 below; parallel read-only tools stay here.

### H-10 MCP client (L)
- [ ] Start MCP servers from config, expose their tools to the model, route calls and approvals through the H-3 policy.

### H-11 More providers (M)
- [ ] `Provider` trait in `llm.rs`; OpenAI-compatible implementation (also covers local servers).

## Planned: surfaces and subagents

Design: [`docs/design/surfaces-and-swarms.excalidraw`](docs/design/surfaces-and-swarms.excalidraw) (open it in excalidraw.com with ⌘O; frame F is the read-me). The script that draws it is next to it (`surfaces-and-swarms.gen.py`). Some items need xctx changes as well (marked xctx).

Idea: one component, a Surface, that can be a widget, an agent (harness) or a browser, at four sizes (chip, card, pane, window). Subagents are terminal sessions shown as a deck of cards on their task's tab in the top bar: stacked spines show state, hover fans them, click peeks a live terminal, drag pins a split, needs-you pops out, finished agents go to a done pile.

Open decisions (frame F): peek size (sheet vs popover), deck scope (per tab vs also global), default budget and what happens at the limit, write scope of folder agents, merge semantics, persistence across restarts.

### S-1 Surface store (M)
- [ ] Widgets become Surfaces `{id, kind, size, owner, folder, status, body, links, budget}`; keep the per-folder JSON files and read old widget files.
- [ ] `ui` tool gains `morph` (kind and size); OSC 7772 `surface` and `__xctx_surface__:` replace the widget-only messages.
Verify: existing widgets still work; a widget turns into a harness pane and back with its id kept.

### S-2 Spawn and headless sessions (L, harness + xctx)
- [ ] `spawn` tool: task, folder, budget; the child runs `harness --parent <id> --folder <dir>`.
- [ ] xctx starts the child as a terminal session that is not in the layout; children report status like the parent does.
Verify: a parent spawns two children, both run, `/agents` lists both with state and cost.

### S-3 The Deck (L, xctx)
- [ ] Spines on the tab, fan on hover, peek sheet, pin by drag (split, tab, window), drag up to re-stack, needs-you pop, done pile with merge/discard.
- [ ] Keyboard: hold ⌃ and tap ` to cycle, release to peek, ↓ pin, ⌫ stop, ⌥1…⌥9.
Verify: every state in frame E is reachable by mouse and keyboard; GPUI tests plus rig screenshots.

### S-4 Talking to agents (M)
- [ ] Live agents block in the parent transcript (redraws in place; works in plain terminals).
- [ ] `@name` / `@all` routing in the composer with a mention list; needs-you answerable from the child or the parent.
Verify: a destructive-step question in a child is answered from the parent.

### S-5 Mission control (M, xctx)
- [ ] ⌘⇧A grid of live agent terminals: type to filter, ⏎ jump, ⌫ stop.

### S-6 Fork in place (M)
- [ ] Right-click a message or tool row → Fork; the fork runs on a copy of the context and its answer merges back as one message.

### S-7 Fan-out (M)
- [ ] Select widget rows, files or transcript lines → template → a child per item → one merged checklist; concurrency limit and shared budget.

### S-8 Relay (M)
- [ ] Named roles (planner, coder, tester, reviewer) with file artifacts between stages and a review gate back to the coder.

### S-9 Watchers (M, xctx)
- [ ] A browser or terminal Surface plus a rule xctx checks without the model; the model wakes only when the rule trips, with the evidence attached.

## Planned: graph-based session

Why: the model wrote an answer in the same message as its search calls, before any result existed. A flat `messages` list can't record what the model had seen.
- [ ] Strip preamble text: drop the text of an assistant message that also has tool calls from the history sent back to the model. Test: a mock turn with text plus `tool_use` must not reappear in the next request.
- [ ] Node graph core: new `graph.rs` with nodes (`user`, `steer`, `assistant`, `tool_call`, `tool_result`, `interrupt`, `summary`) and edges (`follows`, `called_by`, `answers`, `saw`). Build `messages` by walking the active path instead of `messages.push`.
- [ ] Node log beside the session lines; the `Harness` parser in `hypo-core` keeps reading the old `role`/`text` lines.
- [ ] Interrupted turns become marked branches, not truncations.
- [ ] hypomnema indexes tool calls and results, not only chat text.
- [ ] Later: branching from any node; compaction of a subtree into a `summary` node.
Open: node log format (new file or extra line kinds); whether indexing covers search hits and file reads.
Verify: unit tests for path flattening and preamble stripping; one live run of the Zerodha question; `hypo search` on a session written by the new code.

## Quality and port parity

### Q-1 Parity check in the repo (S)
- [ ] Turn the ad-hoc Python vs Rust comparison into a script (record ids plus session ids over N days).
- [ ] Parser fixtures per source (Cursor, Claude, Codex, Copilot, Harness) as unit tests.

### Q-2 Agent loop integration test (S)
- [ ] In-repo mock Anthropic server; test the loop end to end: tool call, denied approval, tool error, retry (after H-2).

### Q-3 Not yet ported from `hypomnema.py` (L, split as needed)
- [ ] Vector search (Ollama embeddings), reports (standup, summary, blockers), Jira source, interactive picker TUI, handoff editing, fresh-session launch.
- [ ] Decide per feature whether it lives in `hypo-core`, the `hypo` CLI, or the harness.
