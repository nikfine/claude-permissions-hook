# claude-permissions-hook

A [PreToolUse hook](https://code.claude.com/docs/en/hooks) for Claude Code on `Bash|PowerShell`. It parses the
command with a real parser (tree-sitter for bash and PowerShell), splits it into simple commands, and checks **each
part** against the `permissions.allow/deny/ask` rules from your normal Claude Code settings.

## Why

Claude Code matches a permission rule against the whole command string. Agents write compound commands
(`git log && git push`, `cd x; rm -rf build | tee log`), so:

- one dangerous part glued to safe ones turns the whole line into a prompt;
- "don't ask again" on a compound command saves a one-off rule nobody will ever match again;
- a broad rule like `Bash(git *)` silently lets through whatever follows it in the chain.

The hook makes rules work per simple command, so the allow list stays short and meaningful.

## How it decides

For a call, the first matching row wins. A **segment** is a top-level command between `;`, `&&`, `||` or a newline;
a pipeline, a wrapper (`sudo …`) or `bash -c "…"` is one segment with several parts.

| Condition | Response |
|---|---|
| a part matches `deny` | `deny` with the reason |
| the command could not be parsed | `deny`: split it into simple commands |
| a part is built at runtime (`eval "$x"`, `& $cmd`), a script file cannot be read, an unknown docker flag | `ask` |
| one segment, a part matches `ask` | `ask` |
| **every** part matches `allow` | `allow` |
| one segment, a part is not allowed | no answer — Claude asks as usual |
| several segments, some not allowed | `deny`: "run `…` separately, `…` separately" |

So the agent splits compound commands, Claude asks about a **simple** command, and "don't ask again" saves a simple
rule that the hook will then find inside any chain. A repeated "split" denial of the same command in the same session
becomes `ask`, so the agent cannot get stuck in a loop. A failure of the hook itself (panic, broken input, broken
settings JSON) is `deny`.

What the parser understands:

- heredoc bodies, string literals and arguments after `--help` are data, not commands;
- nested code is parsed recursively: `bash -c`, `sh -c`, `powershell -Command`, `cmd /c`, `eval` with a literal,
  `find -exec`, `xargs`, `sudo`, `env`, `timeout`, `Start-Process`, `docker exec/run`, `docker compose exec/run`,
  `kubectl exec`, `ssh`;
- script files (`bash x.sh`, `./x.sh`, `source x.sh`, `powershell -File x.ps1`, `bash < x.sh`, `cat x.sh | sh`) are read
  and parsed;
- the working directory is tracked through `cd`, `Set-Location`, `pushd` and `git -C`;
- deletion is normalized before matching: one part per target, a full path (`..` resolved, `/c/x` → `C:/x`), flags
  in one form. `Bash(rm -rf C:/p/tmp/*)` allows `rm -fr C:\p\tmp\x`, but not `rm -rf C:/p/tmp/../../Windows`. A path
  that cannot be resolved (a variable, a substitution, a relative path after `cd`) never matches `allow`.

Rules from `Bash(...)` and `PowerShell(...)` apply to both shells: `git diff` means the same in either, and agents
run `bash -c` from PowerShell and vice versa. A bare `Bash` or `PowerShell` in `allow` allows only its own tool.

## Install

Requires Rust (edition 2024).

```sh
cargo build --release
```

Copy `target/release/claude-permissions-hook` (`.exe` on Windows) somewhere stable and add it to your user
`settings.json`:

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Bash|PowerShell",
        "hooks": [{ "type": "command", "command": "/path/to/claude-permissions-hook" }]
      }
    ]
  }
}
```

Then remove bare `Bash` and `PowerShell` from `permissions.allow`. With them Claude never asks, and the hook has
nothing to work with.

Optionally, register the same binary on `PermissionRequest`, `PostToolUse` and `PostToolUseFailure`. On these events
it only appends a line to the log (`asked`, `ran`, `failed`, `interrupted`), so you can see later what you approved.

### Flags

| Flag | Meaning |
|---|---|
| (none) | live mode |
| `--shadow` | decide nothing, only log the decision the hook would have made; implies `--no-bare-allow` |
| `--no-bare-allow` | ignore bare `Bash`/`PowerShell` in `allow` |
| `--print-default-config` | print the built-in `config.toml` and exit |

Shadow mode is a safe way to try the hook next to your current setup: run it for a while, then read the log.

## Config

Besides Claude's settings (user, project, `settings.local.json`, managed — read on every call), the hook has its own
`config.toml` in its data directory:

- `$CLAUDE_PERMISSIONS_HOOK_HOME`, otherwise
- Windows: `%LOCALAPPDATA%\claude-permissions-hook\data`;
- Linux: `~/.local/share/claude-permissions-hook`;
- macOS: `~/Library/Application Support/claude-permissions-hook`.

It has `deny`, `ask` and `allow` lists of patterns in Claude's syntax without the tool name; they apply to both
shells. Order for a part: hook `deny` → Claude `deny` → hook `ask` → Claude `ask` → hook `allow` → Claude `allow`.
The hook's `allow` cannot override Claude's `deny`/`ask`: Claude applies those itself.

No file, or a broken one, means the built-in default ([src/default-config.toml](src/default-config.toml)):

- `deny`: system destruction (`format`, `diskpart`, `mkfs`, `dd of=/dev/…`, `shutdown`, `Format-Volume`,
  `docker system prune`, `docker volume rm`, …);
- `ask`: `git push`, destructive local git (`reset --hard`, `clean`, `restore`, `branch -D`, …), `gh api` writes,
  `gh workflow run`, `gh release …`, `gh pr merge|close`, `gh repo delete`;
- `allow`: read-only PowerShell pipeline cmdlets (`Select-Object`, `Where-Object`, `ConvertTo-Json`, …).

A valid file replaces the default entirely. Start from a copy:

```sh
claude-permissions-hook --print-default-config > config.toml
```

### Nested rules

For wrappers the hook has its own syntax (it does not work in Claude's settings): the part before the brackets
matches the wrapper, the part inside matches the command it runs.

| Pattern | Matches |
|---|---|
| `docker * (bash /opt/*)` | `bash /opt/…` inside docker |
| `docker exec * (rm -rf /tmp/*)` | deletion under `/tmp` inside `docker exec` |
| `docker * (*)` | anything inside docker |

A plain `docker *` allows only docker itself; the command inside is checked as a separate part. The docker and compose
flag table is in [src/wrappers.toml](src/wrappers.toml); a flag missing from it is `ask`, not a guess.

### Allow everything, ask on the listed

`allow = ["*"]` in `config.toml` turns the hook into a deny/ask list: unknown commands run without a prompt. A bare
`*` does not cover deletion (it needs a rule with a path), commands built at runtime or unreadable scripts. The price:
a dangerous command nobody listed runs silently.

## Log

Every decision is appended to `shadow.jsonl` in the data directory: time, session, tool, `cwd`, command, decision,
reason, hook time. Secrets in commands (`-p…`, `--password=…`, `*_TOKEN=…`, `Authorization:` headers, URL
credentials, known token formats, PEM keys) are masked, but the log is still private.

## Limitations

- The hook only sees `Bash` and `PowerShell` tool calls. Output redirections (`>`, `tee`) are left to Claude's own
  checks.
- Code inside `python -c`, `node -e` and the like is not parsed.
- The PowerShell grammar fails on about 2% of real commands (glued tokens like `-S"text"`, `1MB` suffixes); those get
  "split into simple commands".
- Tested mostly on Windows (Git Bash and Windows PowerShell 5.1).

## Development

```sh
cargo test
```

- `tests/cases/*.toml` — end-to-end cases: bypass attempts and false positives of regex-based guards.
- `src/bin/` — tools for a corpus of real commands from your transcripts (`tools/extract-corpus.mjs` builds it into
  `corpus/`, which is git-ignored): `corpus-diff` replays it through the hook and drafts an allow list,
  `model-dump` and `ast` show how a command is parsed.
- Design notes are in [docs/](docs/): [initial decisions](docs/design/initial-decisions.md),
  [command model](docs/design/command-model.md), [rules](docs/design/rules.md),
  [shadow mode review](docs/design/shadow-review.md).

## License

[MIT](LICENSE)
