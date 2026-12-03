# xctx-harness

A small coding agent for your terminal. It reads and edits files, runs commands, and remembers what you worked on in earlier sessions.

Models and logins come from [pi-ai](https://github.com/yannelli/pi-rust), so any provider in its catalog works without new code here.

## Status

Early. The Anthropic path is tested against a mock server. Live sessions run through a Cursor login, including steering, queueing and interrupts.

## Build

```sh
cargo build --release -p harness
```

The binary is `target/release/harness`.

## Sign in

The harness starts without credentials; sign in from the chat. `/login`, `/key` and `/model` open a picker: ↑↓ to move, type to filter, Enter to choose, Esc to cancel.

```text
❯ /login
  ? Sign in with  1/11
  ❯ cursor              Cursor (subscription) · ✓ connected
    anthropic           Anthropic (Claude Pro/Max)
    github-copilot      GitHub Copilot
    …
```

- `/login` picks a provider with an account login (Cursor, Anthropic, GitHub Copilot, ChatGPT, …). The browser opens on the sign-in page and the prompt shows `Waiting for … sign-in`; Esc cancels. `/login cursor` skips the picker, and `/login cur` opens it filtered.
- `/key` picks a provider that takes an API key, then asks for the key: it is masked as `••••••••` and never saved to the prompt history. `/key anthropic sk-…` does it in one line, with the key hidden in the echo.
- `/model` picks from the models of every connected provider, starting at the current one. `/model <name>` switches directly.
- Connected providers are listed first and marked `✓ connected`. If the current model can't run after signing in, the harness switches to that provider's default model (for example `cursor/claude-opus-5`).

Credentials are saved in `auth.json` in the data directory. Expired Cursor tokens refresh on their own. Environment variables still work (`export ANTHROPIC_API_KEY=...`), and `harness login cursor` signs in without opening a session.

## Run

```sh
harness                                     # interactive session
harness "explain what src/main.rs does"     # one-shot
harness --model cursor/claude-sonnet-5 ...  # pick a model
```

`--model` takes `provider/id`, a plain id, or part of a name. The default is `anthropic/claude-sonnet-5-5`. You can also set `HARNESS_MODEL`.

## The interactive session

```text
  ◆ harness  cursor/ · ~/code/app · session c820e386
  12 new records indexed · /help for commands and keys

❯ run the tests and fix what fails

  I'll run the test suite first.

  ● Bash   cargo test
    ⎿ exit 101 · 34 lines
      test result: FAILED. 8 passed; 1 failed

  ↳ also update the changelog  steer
  ⠼ Running bash… 12s · esc to interrupt
─────────────────────────────────────────────────────────
❯ |
  ⏎ steer this turn · tab queue for after · esc interrupt
```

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

Commands: `/help`, `/login`, `/key`, `/model`, `/clear` (forget the conversation), `/exit`.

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

## Tools

The model can use:

- `read_file`, `write_file`, `edit_file` for files in the working directory
- `bash` for shell commands
- `memory_search` for past sessions

Tools never ask for approval: writes, edits and commands run immediately in the working directory. Use it in a repository you can reset. `bash` runs with stdin closed, in its own process group, so an interrupt kills everything it started.

One message can trigger at most 40 model calls. That keeps a runaway loop from running forever.

## Memory

At startup the harness indexes the last 7 days of sessions from Cursor, Claude, Codex, and Copilot, plus its own. It puts the latest sessions from the current folder into the prompt, and the model can search the rest with `memory_search`.

Skip the indexing with `--no-sync`.

Every session is also logged as JSONL under `harness-sessions/` in the data directory.

## Where things live

The data directory is `~/.local/share/hypomnema`, or `$HYPOMNEMA_DATA_DIR` if set.

- `auth.json`: saved logins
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

Results are grouped by day, with one color per source. `resume` starts `agent`, `claude`, `codex` or `copilot` in the session's folder. Short forms: `s`, `ls`, `r`, `-n` for the limit. `search` and `ls` take `--json`.

## Development

```sh
cargo test --workspace
cargo clippy --all-targets
```

The crates are:

- `crates/harness`: the agent, tools, and CLI (`term.rs` is the pinned prompt, `render.rs` the markdown styling)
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
