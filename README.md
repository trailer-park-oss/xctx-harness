# xctx-harness

A small coding agent for your terminal. It reads and edits files, runs commands, and remembers what you worked on in earlier sessions.

Models and logins come from [pi-ai](https://github.com/yannelli/pi-rust), so any provider in its catalog works without new code here.

<p align="center">
  <img src="assets/harness-steer.svg" alt="The harness at work: a prompt, the model's reply, a steer message and a queued message above the status line, and the prompt pinned at the bottom" width="100%">
</p>

The prompt stays at the bottom while the agent works. Here a steer message (Enter) and a queued one (Tab) wait above the status line.

## Status

Early. The Anthropic path is tested against a mock server. Live sessions run through a Cursor login, including steering, queueing and interrupts.

## Build

```sh
cargo build --release -p harness
```

The binary is `target/release/harness`.

## Sign in

The harness starts without credentials; sign in from the chat. `/login`, `/key` and `/model` open a picker: ↑↓ to move, type to filter, Enter to choose, Esc to cancel.

<p align="center">
  <img src="assets/harness-login.svg" alt="The /login picker listing providers, with Cursor marked connected" width="49%">
  <img src="assets/harness-model.svg" alt="The /model picker listing the connected provider's models, with the current one selected" width="49%">
</p>

- `/login` picks a provider with an account login (Cursor, Anthropic, GitHub Copilot, ChatGPT, …). The browser opens on the sign-in page and the prompt shows `Waiting for … sign-in`; Esc cancels. `/login cursor` skips the picker, and `/login cur` opens it filtered.
- `/key` picks a provider that takes an API key, then asks for the key: it is masked as `••••••••` and never saved to the prompt history. `/key anthropic sk-…` does it in one line, with the key hidden in the echo.
- `/model` lists the whole catalog, connected providers first and marked `✓`, each with its context size and price in dollars per million input/output tokens. Type to filter. `/model <name>` switches directly; a model whose provider is not signed in still switches, and says so.
- `/status` shows the current model (context, input types, price) and what the session has used: model calls, tokens and cost. Outside a session, `harness status` shows the model a new session starts on (`harness status --model gpt-5` for another one).
- Connected providers are listed first and marked `✓ connected`. If the current model can't run after signing in, the harness switches to that provider's default model (for example `cursor/claude-opus-5`).

Credentials are saved in `auth.json` in the data directory. Expired Cursor tokens refresh on their own. Environment variables still work (`export ANTHROPIC_API_KEY=...`), and `harness login cursor` signs in without opening a session.

## Run

```sh
harness                                     # interactive session
harness "explain what src/main.rs does"     # one-shot
harness --model cursor/claude-sonnet-5 ...  # pick a model
```

`--model` takes `provider/id`, a plain id, or part of a name. Without it, the harness starts on the model you last switched to, or `anthropic/claude-sonnet-5-5` on first run. You can also set `HARNESS_MODEL`.

## The interactive session

<p align="center">
  <img src="assets/harness-session.svg" alt="A finished session: tool calls with an edit diff and passing tests, the steer message applied, then the queued prompt answered" width="100%">
</p>

Output scrolls above the prompt; the prompt stays at the bottom and keeps taking input while the agent works.

| While the agent works | |
| --- | --- |
| `Enter` | **Steer.** The message joins the current turn at its next step: after the running tool, or when the reply ends. |
| `Tab` | **Queue.** The message runs as a new prompt when the turn ends. Commands typed mid-turn are always queued. |
| `Esc` or `Ctrl-C` | **Interrupt.** Stops the model call or kills the running command (its whole process group). The turn is dropped from the conversation; your typed text stays. |

| At the prompt | |
| --- | --- |
| `↑` `↓` | History, kept between sessions |
| `Tab` | Complete a command |
| `Ctrl-J` | New line in the prompt |
| `Ctrl-A` / `Ctrl-E` | Start / end of line |
| `Ctrl-U` / `Ctrl-W` | Delete to start of line / previous word |
| `Ctrl-C` | Clear the line; twice on an empty line quits |
| `Ctrl-D` | Quit |

Commands: `/help`, `/login`, `/key`, `/model`, `/status`, `/clear` (forget the conversation), `/exit`. Typing `/` lists the commands that match.

After each turn a footer shows the time, tokens used and the cost (`─ 4.2s · 12.4k in · 340 out · $0.0123`). The cost is what the provider reports, or the catalog price times the tokens; models with no listed price explicitly show `cost unavailable`.

Markdown tables are sized to their contents, boxed, aligned and wrapped to the terminal width. In xctx, fenced `svg` and `mermaid` blocks render inline; other terminals receive the original code block. Mermaid is converted to SVG locally, without a browser or external service.

Each tool call is one line (`● Bash  cargo test`). Edits show the changed lines in red and green, commands show their exit code and last lines of output, and replies render headings, bold, code and bullets as they stream.

## One-shot and piped

Piped input works as a one-shot prompt, alone or after a prompt argument:

```sh
git diff | harness "review this"
```

In one-shot mode Ctrl-C stops the turn and exits with `130`.

Exit codes: `0` success, `1` error, `130` interrupted. Colors are off when output is not a terminal or `NO_COLOR` is set.

`harness --version` prints the version. `harness completions zsh` (or `bash`, `fish`, ...) prints a completion script.

## Default behavior

The system prompt asks the model to make the smallest change that works: check first whether the code is needed, then reuse what exists, then the standard library, then a dependency you already have. It follows the rules from [ponytail](https://github.com/DietrichGebert/ponytail).

## Agent terminals

Run `/spawn trace how a prompt reaches the model` in an interactive harness. Each agent has its own terminal and conversation. Open the Deck on the xctx tab or type `/agents` for names, states, cost and attach commands. Outside xctx, run `harness attach <id>` in another terminal. Ctrl-] detaches without stopping the agent.

The parent can wait for its agents, collect their reports and retire completed cards. Type `@` to pick an agent, then send a follow-up or answer a question. `@all` sends to every active agent. `/agents show <name>` prints the answer. `/agents stop <name>` ends the process. Closing the parent ends its children.

The Deck holds four agents. `/spawn` agents can inspect directories and read text under the chosen folder, or ask you a question. They cannot edit or run commands. The `spawn` tool accepts `task`, optional `folder`, and a positive `budget` in USD (default $1). The limit uses reported cost between calls, so the final call can overshoot and unpriced models may report zero. Each terminal also stops requesting work after 40 calls.

### Coding agents

You can also ask in plain language: “Start two coding agents. Have one update the parser and the other add fixtures. Leave both changes for review.” The interactive harness sees each agent's current state. Ask “Which agents are ready?” or “What does the parser agent need?” For one combined read-only answer, ask for parallel research instead.

From a Git project root with `ovnfs` on PATH, run `/code add input validation to the parser`. Each coding agent starts from a private checkout including your local edits. It can create and edit text files and run commands (tests, linters) with `bash`, sandboxed to its checkout (60 s by default, 120 s at most). The model can request the same mode with `spawn` and `coding: true`. When a coding agent finishes, the harness runs the project check (`--check`, `HARNESS_CHECK` or `.harness/check`) in its checkout and appends the result to its report; the same check runs in your tree after an apply.

Ask the parent to implement a change with coding agents and it can review their patches, apply selected files, run checks and close finished cards. Ask it to leave the changes for review if you want to decide yourself. Unapplied edits prevent automatic retirement.

For a large diff, `agents` action `critique` (opt-in, one extra model call) asks an independent reviewer that sees only the task text and the patch, not the coder's transcript, for a verdict and a short issue list.

For manual review, run `/agents diff <name>` and `/agents apply <name> <review-code> 1,3` with the code shown under the diff. Use `all` for every pending file. Changes stay unstaged. A changed patch needs fresh review. A conflict rejects the batch.

`/agents discard <name>` deletes the checkout including unapplied edits. Exiting the parent retains pending work; use `ovnfs ls` to find it. Run the project's checks after applying changes.

## Tools

The model can use:

- `bash` for shell commands, including reading and writing files
- `edit_file` for a unique in-place text replacement
- `memory_search` for past sessions
- `web_search` for current docs and the web
- `task` for up to four parallel, read-only investigations. Each task states the objective, scope paths, a "done when" and what is already known. Each agent gets a fresh conversation, can list directories and read files under the working directory, and returns a JSON report (`findings` with claim, path and confidence, plus `unverified`). A malformed report is requested once more, then returned as raw text. Each has a USD cap (`budget`, default $0.50), and runs on the model named by `HARNESS_CHEAP_MODEL` when that is set (it also runs `critique`). A child that repeats the same read three times is stopped. Interrupting the parent cancels the batch.

Tools never ask for approval: writes, edits and commands run immediately. Instead they are contained. On macOS, `bash` runs under `sandbox-exec` and `edit_file` is path-checked: writes are allowed only in the working directory, `/tmp`, the system temp folders and the harness data directory, and a write elsewhere fails with a clear error. Reads and network stay open, so the sandbox limits damage to your files, not data exfiltration, and tools that cache elsewhere (for example `~/.cargo` downloads) may fail. Isolated coding agents' `bash` is sandboxed to their checkout. Turn it off with `--sandbox off` or `HARNESS_SANDBOX=off`; off is the default where `sandbox-exec` is missing, with a startup notice. Still use a repository you can reset. `bash` runs with stdin closed, in its own process group, so an interrupt kills everything it started.

The parent gets up to 40 model calls per message. Each delegated investigation gets up to 8 additional calls (9 if its report needs one repair), billed to the session total. When one reply holds only `memory_search` and `web_search` calls, they run concurrently and their results come back in order; any reply with another tool runs serially.

Spawned research and coding agents stop when the same tool call (same name and input) repeats three times in a row, and are told to write their final report, with no more tools, once 80% of their budget is spent.

Command output over 28 KB keeps its first 20 KB and last 8 KB, where test failures usually are; the full output is saved to a temp file named in the marker. Before ending a turn in which it changed files and has run no command since, the agent is nudged once to run the tests or build and report the result. The system prompt also asks for this.

## Memory

At startup the harness indexes the last 7 days of sessions from Cursor, Claude, Codex, and Copilot, plus its own. It puts the latest sessions from the current folder into the prompt, and the model can search the rest with `memory_search`.

Skip the indexing with `--no-sync`.

### Long sessions

The harness clears old tool output first, then summarizes. Past 70% of the context window it replaces tool results older than the last 6 tool steps with a one-line placeholder, but only when that frees at least about 5k tokens (changing old messages breaks the provider's prompt cache); the original text is saved to `.harness/cache/<tool_use_id>.txt` and the placeholder names the file, so the model can read it again. Error results and `edit_file` results are kept. Near the end of the window the older turns are summarized in fixed sections (goal and constraints, decisions, files read and edited, commands and check state, open problems, next step). An earlier summary is carried forward whole, your own messages are kept verbatim, and `.harness/progress.md` (up to 8 KB) is put into the summary message when it exists. Up to 15 recently edited files and 15 recently read files (read files are guessed from `cat`, `head`, `tail` and `sed -n` commands) are named to the summarizer.

Every session is also logged as JSONL under `harness-sessions/` in the data directory.

## Where things live

The data directory is `~/.local/share/hypomnema`, or `$HYPOMNEMA_DATA_DIR` if set.

- `auth.json`: saved logins
- `last-model`: the model you last switched to
- `models.json`: optional, adds or overrides providers and models, using pi-ai's format
- `harness-sessions/`: session logs

## `hypo`: search and resume past sessions

The `hypo` binary in `crates/hypo-core` works on the same index the harness uses.

```sh
cargo build --release -p hypo-core   # binary: target/release/hypo

hypo sync               # index the last 30 days (--days N for more)
hypo                    # recent sessions in this folder, else everywhere
hypo search auth bug    # sessions matching the words, matches highlighted
hypo ls --here          # recent sessions in this folder only
hypo resume             # pick a recent session and continue it in its own tool
hypo resume redis       # pick among sessions matching "redis"
hypo resume 7f80dd81    # resume by id prefix
```

<p align="center">
  <img src="assets/hypo-search.svg" alt="hypo search listing matching sessions grouped by day, with the query highlighted" width="100%">
</p>

Results are grouped by day, with one color per source. `resume` starts `agent`, `claude`, `codex` or `copilot` in the session's folder. Short forms: `s`, `ls`, `r`, `-n` for the limit. `search` and `ls` take `--json`.

## Evals

`evals/` holds cheap tasks drawn from real failures: answering before tool results exist, over-editing, stray files, declaring done with failing tests, editing the wrong file, ignoring `AGENTS.md`, skipping the project check, and a failure that only shows at the end of long output. Each `evals/tasks/*.json` has a `prompt`, a `setup` shell snippet and a `check` command that exits 0 when the result is right. Grading looks at the output state, not the path.

```sh
evals/run.sh --validate          # offline: confirm each check fails before the agent acts
HARNESS_MODEL=anthropic/claude-sonnet-5-5 evals/run.sh [task ...]   # live, needs credentials
evals/run.sh --repeat 5 [task ...]   # or EVAL_REPEAT=5: run each task 5 times
```

The live run prints PASS or FAIL per run with the transcript path, the tool-call count (from the session log) and the cost (from the footer, when printed), then `3/5`-style pass counts per task and an overall summary. Models vary run to run, so compare pass counts over several repeats, not single runs. Read the transcripts of failures. Needs `jq`.

Compaction has an offline probe: `cargo test -p harness probe_fixed_facts` builds a long synthetic conversation, runs the deterministic pieces (masking, file header, transcript, rebuild, twice) and asserts that the user's constraint, the last edited file and the `.harness/progress.md` note survive. The model-written summary is stubbed there. For a live probe, run a long session with a stated rule, an edit and a progress note, run `/compact` twice, then ask the agent to repeat the rule, the last file it edited and the progress notes.

## Development

The screenshots in `assets/` are real sessions recorded in a pseudo-terminal and saved as SVG, with the home folder shown as `~`.


```sh
cargo test --workspace
cargo clippy --all-targets
```

The crates are:

- `crates/harness`: the agent and CLI
  - `agent.rs` the model/tool loop and steering, `tools.rs` the tool table (one entry per tool)
  - `repl.rs` the session loop and the slash-command table (help and completion come from it)
  - `term.rs` the pinned prompt, questions and pickers; `render.rs` streamed markdown
  - `connect.rs` `/login`, `/key`, `/model`; `providers.rs` and `llm.rs` wrap pi-ai
- `crates/hypo-core`: session parsing, the search index, redaction, the `hypo` CLI, and shared terminal styling (`ui.rs`)

## Testing it by hand

Build and work in a scratch folder, since tools run without asking:

```sh
cargo build -p harness -p hypo-core
mkdir -p /tmp/try && cd /tmp/try
~/path/to/xctx-harness/target/debug/harness
```

Then check each behavior:

1. **Sign in from the chat.** With no credentials the banner says `Not signed in`. Type `/login`, type `cur` to filter, press Enter, approve in the browser that opens, and the next prompt runs. Or type `/key`, pick a provider with the arrows, paste a key: it shows as `••••••••`. `/model` lists the models you can switch to. Esc cancels any of them.
2. **Prompt at the bottom.** Ask `run the bash command "sleep 8; echo first" then answer in one line`. While it works, type text: it stays in the prompt under the status line.
3. **Steer.** Type `also run echo steered` and press Enter. A `↳ steer` line appears, and after the first command finishes the agent runs the second one.
4. **Queue.** During a turn, type `then say bye` and press Tab. A `⇥ queued` line appears and runs as its own prompt after the turn.
5. **Interrupt.** Ask it to run `sleep 120`, then press Esc. You see `■ Interrupted`, and `pgrep -fl "sleep 120"` finds nothing.
6. **No approvals and diffs.** Ask it to change a word in a file with `edit_file`. It edits right away and shows `- old` / `+ new`.
7. **One-shot and pipes.** `echo "hello world" | harness --model cursor/ "count the words"` prints the answer and exits `0`. Ctrl-C during a one-shot exits `130`.
8. **History and keys.** Up arrow brings back earlier prompts, `/he` plus Tab completes `/help`, Ctrl-C twice on an empty line quits.
9. **hypo.** `hypo sync`, then `hypo`, `hypo search steered`, and `hypo resume` (pick a number, or `q` to cancel).

## Widgets

The agent can put small live elements on screen with the `ui` tool: a todo list, a note, a progress bar. Say "make a todo list for this" and it creates one and ticks items off as it works.

In xctx they are native cards pinned to the top right of the pane: click a checkbox to cycle an item (todo → doing → done), click a title to fold the card, ✕ to remove it, and the pop-out button to open the widgets in their own split. The terminal keeps its scrollback and text selection. In other terminals the widgets are drawn above the prompt; `/ui mouse on` makes them clickable there, at the cost of the wheel and selection.

Widgets are JSON files in `<data dir>/widgets/<folder>/`, shared by everything that shows or edits them. The agent sees what is on screen at every step, including edits you made, and sessions in the same folder share the same widgets.

- `/ui` lists them; `/ui hide`, `/ui show`, `/ui check <id> <n>`, `/ui rm <id>`, `/ui clear`, `/ui detach`, `/ui mouse on|off`.
- `harness ui watch` shows them in any other pane, with mouse and keys (↑↓ move, Space cycles an item, `c` folds, `x` removes, `q` quits). The agent still sees them.
- `harness ui list|create|set|add|rm` edits them from scripts or other agents.
- xctx protocol: the harness sends `OSC 7772 ; widgets <US> <base64 JSON {dir, widgets}>`; xctx answers clicks with the bracketed pastes `__xctx_widget__:cycle<US><id><US><n>` and `__xctx_widget__:remove<US><id>`.
