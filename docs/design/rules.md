# Checking parts against Claude settings (stages 3–4)

Discussion of 27.11.2026. Replaces the first version of this document (a port of the old guard's rules and an own
TOML config), which was dropped. Parts come from the model ([command-model.md](command-model.md)).

## Process

The hook keeps no rules of its own about git, gh, deletion, etc. It splits the command into parts and checks **each part** against
`permissions` from the standard Claude Code settings. The user fills the settings themselves via "don't ask again".

1. The command is safe or new — it is not in the settings. The hook stays silent (if it is simple), Claude asks itself.
2. The user picks "don't ask again" — a rule for a **simple** command lands in the settings: the hook does not let a compound
   one reach the prompt (see the table).
3. Next time the hook finds this simple command in `allow` — including inside a chain — and answers `allow`.

Condition: no bare `Bash` and `PowerShell` in `allow`, otherwise Claude never asks. They are removed at
switchover (stage 7); a draft allow list of frequent simple commands comes from the corpus (stage 5), for the
user to review.

## Decision per call

In order, the first match wins. The unit of splitting is the **segment** (between `;`, `&&`, `||`, newline): the agent cannot split a
wrapper (`sudo git push`), a pipeline or `bash -c "…"`. Segments without parts (assignment,
comment) do not count.

| Condition | Response |
|---|---|
| at least one part is in `deny` or in the built-in "always forbidden" list | `deny` with a reason |
| unparsed (`Unparsed`) | `deny`: split into simple commands |
| a part is built on the fly (`Dynamic`), the script file cannot be read (`ScriptUnreadable`) and no nested rule allows it, a docker flag is not in the table (`UnknownFlag`) | `ask` |
| no parts | silent |
| one segment, a part in it is in `ask` | `ask` |
| **all** parts are in `allow` | `allow` |
| one segment, a part in it is not in `allow` | silent — Claude decides |
| several segments, at least one not fully in `allow` | `deny`: "run `…` separately, `…` separately" |

- "Split" advice: consecutive allowed segments go in one call, each non-allowed one separately. A segment
  without parts goes together with the next one (an assignment usually precedes its use). The text is the original piece of the command
  with the original separators.
- Reason texts are in English.

- The hook's `allow` does not override `deny`/`ask` from the settings ([permissions](https://code.claude.com/docs/en/permissions)):
  Claude still checks its rules against the original string.
- Loop safeguard: a repeated "split"/"unparsed" denial in the same session for the same command (exact text)
  → `ask`. State: `<temp>/claude-permissions-hook/<session_id>`, command hashes one per line; files older than 7 days
  are deleted. If the file cannot be opened, the safeguard silently does not work (it is not a security check).
- Protocol: the response is `hookSpecificOutput` JSON (`permissionDecision`, `permissionDecisionReason`), "silent" is exit 0
  with no output. Panic, broken input, broken settings → `deny`.
- Parts with `help = true` (`--help`, `-?`, `/?`) count as allowed: the arguments are data.
- A wrapper is a part too: `sudo git pull` needs `allow` for both `sudo git pull` and `git pull`.
- `remote = true` is checked like a local command; nested rules can allow more inside a wrapper
  ([below](#wrappers-and-nested-rules)).

## Settings

- The same files Claude reads: user `$CLAUDE_CONFIG_DIR/settings.json` (otherwise
  `~/.claude/settings.json`), project `$CLAUDE_PROJECT_DIR/.claude/settings.json` and `settings.local.json`,
  managed, if present. Rules are merged.
- Read **on every call**, no cache: a new line from "don't ask again" works from the next call.
- File exists but the JSON is broken → `deny` on any call (fail-closed).
- Only `Bash(...)`, `PowerShell(...)` and bare `Bash`/`PowerShell` rules are taken. A bare rule in `allow`
  allows all parts of its shell, as in Claude.

## Matching a part against a pattern

- Part text: the command's base name (without path and `.exe`/`.cmd`/`.bat`/`.com`) and the arguments with quotes removed,
  space-separated. Non-literal pieces are as in the source (`$x`, `$(...)`).
- Pattern syntax is Claude's: `Bash(git pull)` — exact; `Bash(git pull *)` — by words; `Bash(git pull*)` —
  by prefix; `:*` at the end — same as ` *`; `*` in the middle — any sequence.
- **Whose rules.** `deny` and `ask` — the union of `Bash(...)` and `PowerShell(...)`: a command's danger does not depend on the
  shell, and `bash -c` occurs inside PowerShell and vice versa. `allow` — since 04.12 also the union of both shells'
  patterns ([shadow-review.md](shadow-review.md#allow-from-claude-settings-union-of-shells)); a bare `Bash` /
  `PowerShell` allows only its own tool. (Before: the rules of the invoked tool only.)
- **Built-in "always forbidden" list** — with the same patterns: system destruction (`format`, `diskpart`,
  `bcdedit`, `mkfs`, `reg delete`, `vssadmin delete`, `cipher /w`, `shutdown`, `Stop-Computer`,
  `Restart-Computer`, `Format-Volume`, `Clear-Disk`, `Initialize-Disk`, `Remove-Partition`, `wsl --unregister`,
  `docker system prune`, `docker volume rm|prune`). This is knowledge about tools, not about the environment; it complements
  `deny` from the settings but does not replace it. Since 04.12 it is the default `deny` of the hook's own config
  ([shadow-review.md](shadow-review.md#own-config-on-top-of-claude-settings)), not code.

## Deletion: normalization before matching

A pattern compares text, not a path: `Bash(rm -rf C:/p/*)` would let through
`rm -rf C:/p/../Windows` and `rm -rf C:/p/x C:/Windows`, and would needlessly prompt on `rm -rf build`,
`rm -fr …`, `C:\p\…`, `/c/p/…`. So a deletion command is expanded before
matching:

- **one part per target**: `rm -rf a b` is checked as `rm -rf a` and `rm -rf b`, both must pass;
- **the path is full**: from the original `cwd`, `/` separators, `..` and `.` resolved, MSYS `/c/x` → `C:/x`, drive letter
  uppercase, no trailing `/`;
- **flags in one form**: for `rm`, short and long ones (`-r`, `-R`, `--recursive`, `-f`, `--force`) are reduced
  to `-rf` / `-r` / `-f`; for `Remove-Item` (and the aliases `ri`, `rm`, `del`, `rd`, `erase` in PowerShell) —
  `Remove-Item -Recurse -Force <path>`, `-Path`/`-LiteralPath` are dropped;
- a path that cannot be made full (variable, substitution, relative with an unknown directory, `~`, `C:x`)
  matches no `allow` pattern at all, including `rm -rf .claude/tmp/*` and `rm -rf C:/x/*`: the raw text
  `.claude/tmp/../../x` or `C:/x/$D` could mean anything. `deny`/`ask` still see it as written (a hole matches
  anything). Revised 04.12, [shadow-review.md](shadow-review.md#allow-only-on-what-is-understood);
- a wildcard inside a full path is fine (`rm -rf C:/x/*`): it does not leave the directory, `..` is resolved
  before matching.
- `find -delete` is checked as `rm -rf <root>` for each search root (no root — `.`).

Commands: `rm`, `rmdir`, `Remove-Item` and aliases, `rd`, `del`, `erase`. Subcommands of other tools
(`git rm`, `docker rm`) are not deletion by path; they are checked as ordinary parts.

## Wrappers and nested rules

Decision of 17.12.2026. A wrapper runs another command: `[docker run --rm img] (bash /opt/test.sh)`. `docker *`
allows the wrapper only, the command inside is a part of its own and needs its own permission.

**Where the border is.** Nothing in the command line shows it, it depends on the program's flags. For docker and
compose the flags are in a table, [src/wrappers.toml](../../src/wrappers.toml) (code: `src/wrappers.rs`): flags
without a value, flags with a value, how many words (image, container) stand before the inner command. Flags before
the subcommand count too (`docker compose -f a.yml exec box …`). Other wrappers are still in `analyze::unwrap`.

- A flag that is not in the table → `ask` "unknown flag": no guessing. Before, an unlisted flag counted as one without
  a value; `--volumes-from X` moved the border, and the image name was checked as the command.

**Nested rules** in the hook's `config.toml` (our own syntax, not Claude's; in Claude settings it does not work):

| Pattern | Matches |
|---|---|
| `docker * (bash /opt/*)` | `bash /opt/…` inside docker |
| `docker exec * (rm -rf /tmp/*)` | deletion under `/tmp` inside `docker exec` |
| `docker * (*)` | anything inside docker |
| `docker exec * (docker run * (ls *))` | `ls` inside `docker run` inside `docker exec` |

- The part before the brackets is compared with the wrapper's text up to the border, the part inside with the inner
  command. A plain `docker run * bash /opt/*` would also match `docker run img rm -rf /srv bash /opt/x`.
- "Inside" is at any depth: `docker exec box sh -c 'rm -rf /tmp/x'` matches the second pattern (`sh -c` needs its own
  `sh *`). Only wrappers from the table count as "outside": for `ssh * (…)`, `bash * (…)` the pattern never matches.
- In `allow`, the pattern also allows the wrapper itself when it runs a command.
- In `allow`, the pattern also allows a script the hook cannot read (`bash /opt/test.sh` in a container), which
  a plain `bash *` does not. What the script does stays unknown: it can change mounted host folders. A path with `..`
  is not covered, except by `(*)`.
- `deny`/`ask` still win. `sh -c "$X"` inside (built on the fly) stays `ask` even with `(*)`.

Prior art: [runok](https://runok.fohte.net/rule-evaluation/wrapper-recursion/) (border by a `<cmd>` placeholder in
config), [safe-chains](https://docs.rs/crate/safe-chains/latest/source/commands/SAMPLE.toml) (a flag table, unknown
flags are rejected).

## Allow everything, ask on the listed

Decision of 17.12.2026, in the user's `config.toml` (not in the built-in default): `allow = ["*"]`. An unknown command
runs without a prompt; what must ask is listed in `ask` (ours and Claude's).

- A bare `*` does not cover deletion (`rm`, `Remove-Item`, `del`, `find -delete`…): that needs a rule with a path,
  otherwise the prompt stays. Without this exception an `ask` on `rm *` would be needed, and it would beat
  `allow` for the scratch folder. A nested `docker * (*)` does cover deletion.
- Commands built on the fly and unreadable scripts still ask.
- The price: a dangerous command nobody listed runs silently.
- A script from an input redirection (`bash < x.sh`) is read like `bash x.sh`.

## Operation isolation

The danger and allowedness of each operation are judged in isolation from the chain, with no exceptions.

- **Directory.** An operation sees only the original `cwd` from the hook input. If the directory was set by another operation (`cd`,
  `Set-Location`, `pushd`), it is unknown: a relative deletion path after `cd` is not normalized.
- **Variables.** `D=/tmp/x; rm -rf $D` — the value is set by another operation; for matching, `$D` is a variable.
  Revises the stage 2 decision ([command-model.md](command-model.md#variables)): assigned values are not
  substituted into words for matching, they are tracked only to find a script file (`S=x.sh; bash $S`).

## Implementation (stage 3)

- `src/settings.rs` — rule parsing and the file list; `src/pattern.rs` — matching; `src/check.rs` — the verdict for a
  part: `Deny(reason) | Ask(rule) | Allow | Unknown`. The combined decision by the table above is stage 4.
- Non-literal pieces of a word (variable, substitution, `*`/`?` wildcard) are "holes". For `deny`/`ask` a hole can be
  anything: `X=push; git $X` matches `Bash(git push*)`. For `allow` a hole is covered only by a pattern's `*`.
- Canonical deletion forms — write `allow` patterns in this form:
  - Bash: `rm -rf C:/x/y`, `rm -r …`, `rm -f …` (short flags merged: `r`, `f`, then the rest alphabetically;
    `-R`/`--recursive` → `r`, `--force` → `f`);
  - PowerShell: `Remove-Item -Recurse -Force C:/x/y` (flags in this order, `-Path`, `-ErrorAction`, `-WhatIf` and
    the rest dropped);
  - cmd: `rd /q /s C:/x/y` (flags alphabetically).
- **Exception to isolation: the command name.** `$O = "...\tool.cmd"; & $O ...`: the base name (`tool`) is taken from the
  assigned value, otherwise such commands would become `Dynamic` → `ask` (5% of the PowerShell corpus, stage 2). Arguments
  and path are still variables. Awaiting confirmation.
- Variable isolation raised `Dynamic` on the corpus: PowerShell 21 → 33, Bash 13 → 14 (`eval "$cmd"`,
  `& $x` with an assigned string).

## Implementation (stage 4)

- `src/decide.rs` — the decision table; `src/loopguard.rs` — the safeguard; `src/hook.rs` + `src/main.rs` — the protocol,
  a panic is caught by `catch_unwind` → `deny`, a BOM at the start of stdin is stripped.
- A non-literal command name (`& $exe`) is matched only by its base name: a hole in name position matched
  any `deny`, including `format *:*`.
- Open: a multi-line agent script (assignments, `foreach`, calls) — many segments, the "split" advice
  is pointless, after a repeat — `ask` without "don't ask again". We look at the share on the corpus (stage 5).

## Corpus run (stage 5)

`cargo run --release --bin corpus-diff`. Real settings: user, project by the record's `cwd`, and
managed, without bare `Bash`/`PowerShell` in `allow`. Loop safeguard off. Output goes to `corpus/`:
`corpus-diff.jsonl`, `diff-review.jsonl`, `allow-draft.md`/`.json`. A run of 14 758 commands takes ~6 min.

Results of 27.11.2026 after git normalization and settings cleanup, in calls:

| | Bash | Bash with draft | PowerShell | PowerShell with draft |
|---|---:|---:|---:|---:|
| allow | 4705 | 8070 | 100 | 2354 |
| silent | 1090 | 190 | 1581 | 360 |
| "split" | 4356 | 1891 | 2695 | 1662 |
| unparsed | 19 | 19 | 97 | 97 |
| ask (rule / on the fly / script) | 17 / 14 / 73 | = | 39 / 32 / 163 | = |
| deny | 6 | 6 | 7 | 7 |

- Of the calls with "split", 2748 of 7051 have 5 or more segments. These are multi-line agent scripts (the open
  question of stage 4). Decision of 27.11: keep "split", after a repeat — `ask`, and revisit after shadow
  mode. With the draft, "split" remains for ~24% of calls.
- `ask-script`: the script file is already gone (temporary `*.ps1`, `.claude/tmp/*.sh`). In live work the file will
  be in place.
- Draft: name + subcommand for known tools (`git`, `gh`, `docker`, `cargo`…), for the rest — just the
  name; from 20 calls, no more than 60 lines. Anything overlapping with `ask`/`deny` and deletion does not go into the draft.

The first run found 7 commands where the old guard asked, denied or rewrote, and the new one answered `allow`. After
the fixes below there are 0.

- **`git -C $w push`** (3). `ask PowerShell(git push*)` did not match because of `-C`. Decision of 27.11 — **git global
  flags**: before matching, `git` is also checked without the flags before the subcommand (`-C`, `-c`, `--git-dir`,
  `--work-tree`, `--namespace`, `--config-env`, `--no-pager`, `-p`/`-P`, `--bare`, `--*-pathspecs`, etc.;
  an unknown flag stops parsing). `deny`/`ask` — by both forms. `allow` — by the form without flags, except
  `-c`, `--config-env`, `--exec-path=`: they set executable commands (`core.fsmonitor`, `core.pager`). Code:
  `check::git_globals`.
- **`gh api -X POST/PATCH`** (2). `ask gh api *-X *` was not in the user settings. Moved there for both shells,
  plus `*--method=*`.
- **`rm $D/...`** (2) — via a broad project rule `allow Bash(rm:*)`. Broad rules (`Bash(rm:*)`, `Bash(git:*)`,
  `PowerShell(git *)`, `Bash|PowerShell(* .claude/tmp/*)`) were removed from project settings.
- Relative deletion patterns (`Bash(rm -f .claude/tmp/*)`) never match after path normalization: the path
  is matched in full. This is expected.
- `gh api -f/-F` without `-X` also does a POST and is not caught by the rule. A question for shadow mode.

## Tests

- `tests/rules.rs` — pattern matching, deletion normalization, the decision table; settings come from a JSON string.
- `tests/cases/*.toml` — a case has a `settings` field (or a shared fixture rule set), `expect` —
  `deny | ask | allow | silent | split`. The `false-positives.toml` cases are rewritten for the new process.
