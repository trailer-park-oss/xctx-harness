# xctx-harness

A small coding agent for your terminal. It reads and edits files, runs commands, and remembers what you worked on in earlier sessions.

Models and logins come from [pi-ai](https://github.com/yannelli/pi-rust), so any provider in its catalog works without new code here.

## Status

Early. The Anthropic path is tested against a mock server. The Cursor login starts correctly, but I haven't completed a browser login or run a live Cursor session yet.

## Build

```sh
cargo build --release -p harness
```

The binary is `target/release/harness`.

## Sign in

For Cursor:

```sh
harness login cursor
```

It prints a URL. Open it, approve the login, and the token is saved. Expired tokens refresh on their own.

For Anthropic, set an API key:

```sh
export ANTHROPIC_API_KEY=...
```

## Run

```sh
harness "explain what src/main.rs does"     # one-shot
harness                                     # interactive session
harness --model cursor/claude-sonnet-5 ...  # pick a model
```

`--model` takes `provider/id`, a plain id, or part of a name. The default is `anthropic/claude-sonnet-5-5`. You can also set `HARNESS_MODEL`.

The interactive prompt has line editing and persistent history (arrow keys, Ctrl-R). Commands: `/help`, `/clear` (forget the conversation), `/model`, `/exit`. Ctrl-D quits. Ctrl-C while the model is working stops that turn and drops it from the conversation; at the prompt it clears the line.

Piped input works as a one-shot prompt, alone or after a prompt argument:

```sh
git diff | harness "review this"
```

Without a terminal on stdin there is nobody to approve write, edit and bash calls, so pass `--yes` for those.

Exit codes: `0` success, `1` error, `130` interrupted. Colors are off when output is not a terminal or `NO_COLOR` is set.

`harness --version` prints the version. `harness completions zsh` (or `bash`, `fish`, ...) prints a completion script.

## Default behavior

The system prompt asks the model to make the smallest change that works: check first whether the code is needed, then reuse what exists, then the standard library, then a dependency you already have. It follows the rules from [ponytail](https://github.com/DietrichGebert/ponytail).

## Tools

The model can use:

- `read_file`, `write_file`, `edit_file` for files in the working directory
- `bash` for shell commands
- `memory_search` for past sessions

Writes, edits, and commands ask for confirmation first. Pass `--yes` to skip the prompts.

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

## Development

```sh
cargo test --workspace
```

The crates are:

- `crates/harness`: the agent, tools, and CLI
- `crates/hypo-core`: session parsing, the search index, and redaction
