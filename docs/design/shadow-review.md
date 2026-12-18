# Shadow mode results (stage 6)

Discussion of 04.12.2026. The week 27.11–04.12: 2199 calls in the log, 3812 in the
old guard's corpus. The comparison report is `corpus/week/` (in `.gitignore`). Changes the decisions of
[initial-decisions.md](initial-decisions.md) and [rules.md](rules.md) listed below.

## What the comparison found

- **Structural holes: `allow` on dangerous commands regardless of settings.**
  - heredoc: the tail of the line after `<<EOF` (`cat <<'EOF' && git push --force`, `cat <<'EOF' | sh`) is inside the
    heredoc node, the model treats it as data;
  - deletion after `cd`: the relative path is not normalized, but the raw text matches a relative pattern
    (`cd C:/ && rm -rf .claude/tmp/../../Windows` → `Bash(rm -rf .claude/tmp/*)`);
  - `find -exec … ;|+` and `find -delete` are not seen as a nested command and a deletion.
- **Holes from a broad allow list** in project settings (625 rules, junk from "don't ask again" on
  compound commands): `PowerShell(Remove-Item *)`, `Bash(gh api *)`, `sed *`, `python *`, `git restore *`, etc.
- **Writing `gh api` without `-X`** (`-f`/`-F`, `--input`, graphql `mutation`) is not caught by `ask gh api *-X *`.
- **PowerShell noise:** allow 2.6% (Bash 62.5%). Causes: pipeline cmdlets are not in `allow`; parts inside
  `sh -c` and git under PowerShell are checked against `PowerShell(...)`, while the rules exist only as `Bash(...)`.
- **Speed:** parsing p50 0.16 ms, the slow part is `pattern::matches` — full brute force per "part × rule" pair without
  preparation. With 625 rules silent p50 is 24 ms, without the project ones — 2.9 ms.
- "Live vs replay" is a `corpus-diff` bug: a `cwd` in a subdirectory is taken as the project directory.
- `secrets.rs` missed `$env:*_PASS=`.

## Decisions 04.12.2026

### Allow only on what is understood

The hook answers `allow` only on what the model parsed fully. What the model does not understand is not `allow`
(silent, `ask` or "unparsed").

- **Data — by a whitelist of nodes:** heredoc body, string literals, here-string. Everything else in the heredoc node
  (the tail of the line after `<<EOF`) is code. An unknown node that contains commands is `Unparsed`.
- **Deletion:** a path that cannot be made full (unknown directory after `cd`, variable, substitution)
  matches no `allow` pattern at all — not only "no patterns with paths". `deny`/`ask` — as before
  (a hole matches anything). A wildcard inside a full path stays allowed: it does not leave the directory.
- **`find`:** `-exec`/`-execdir`/`-ok`/`-okdir … ;|+` is a wrapper, the nested command is a separate part, `{}` is
  a hole; `-execdir`/`-okdir` run in an unknown directory. `-delete` is `rm -rf <root>` per search root.

Done 04.12 (`src/bash.rs`: heredoc tail and unknown nodes, `src/check.rs`: deletion, `src/analyze.rs`: `find`).
Week's corpus rerun: one call changed, `allow` → `split` (`Remove-Item "$d\$n.md"` with a variable path); the heredoc
tail and `find -exec`/`-delete` did not occur live.
- **PowerShell assignment to a property of a non-variable** (`(Get-Item f).LastWriteTime = …`, `$(…).X = …`,
  `[Type]::X = …`) changes a file or global state, and the model does not see that action → "unparsed". Assignment
  to a variable's object (`$o.Name = …`, `$a[0] = …`) stays as is; commands inside the target are parsed.
  Exception: `[Console]::OutputEncoding` / `InputEncoding` — a common harmless preamble (18 calls a week).
  Week's corpus: 2 calls `allow` → "unparsed", both `(Get-Item …).LastWriteTime = Get-Date`.
- **Redirections** are not checked by the hook: Claude checks `>`/`>>`/`tee` targets itself against `Edit` rules and
  protected paths ([permissions](https://code.claude.com/docs/en/permissions#redirections)). Whether the hook's `allow` lifts
  this check is not documented; check live (stage 6).
- Bypass cases are in `tests/cases/bypass.toml`, expectation: not `allow`.

### Own config on top of Claude settings

Revises "no rules or config of our own" (27.11). The principle of checking parts stays; what
was planned to live in code moves into the config.

- **File:** `config.toml` in the hook's data directory, next to the shadow log (`$CLAUDE_PERMISSIONS_HOOK_HOME`,
  otherwise on Windows `%LOCALAPPDATA%\claude-permissions-hook\data`). Global only. Read on every call.
- **Sections:** `deny`, `ask`, `allow` — patterns in Claude syntax not tied to a shell (they apply to both Bash and
  PowerShell).
- **Our config wins over Claude settings.** Order for a part: our `deny` → Claude `deny` → our `ask` →
  Claude `ask` → our `allow` → Claude `allow`.
  - our `deny`/`ask` with Claude's `allow` → `deny`/`ask`;
  - our `allow` wins only over "no rule". The hook cannot override `deny`/`ask` from Claude settings — Claude
    applies them itself ([permissions](https://code.claude.com/docs/en/permissions)).
- **No file or a broken one — as if it did not exist:** the defaults built into the binary apply.
  (Unlike broken Claude settings → `deny`: our config is an addition, Claude settings are checked in any
  case.) Broken: invalid TOML or an unknown key.
- **A valid file replaces the defaults entirely** (no merging): what is in the file is the whole config. Start from a
  copy: `claude-permissions-hook --print-default-config`.
- **Defaults:** [src/default-config.toml](../../src/default-config.toml). `deny` — the former built-in "always
  forbidden" list; `ask` — `git push*`, destructive local git (`reset --hard`, `clean`, `checkout --`, `restore`,
  `stash drop|clear`, `branch -D`, `worktree remove`), `gh api` writes (`-X`, `--method`, `-f`/`-F`, `--field`,
  `--raw-field`, `--input`, `graphql *mutation*`), `gh workflow run`, `gh release create|edit|delete|upload`,
  `gh pr merge|close`, `gh repo delete`, `docker compose rm`; `allow` — read-only pipeline cmdlets (`Select-Object`,
  `Select-String`, `Where-Object`, `Sort-Object`, `Measure-Object`, `Out-String`, `Format-Table`, `Format-List`,
  `ConvertFrom-Json`, `ConvertTo-Json`, `Get-Date`, `Start-Sleep`, `Test-Path`). Not `ForEach-Object`: `% Delete`
  calls a method on every object.
- Reason text for a match: `<pattern> (hook config)`.
- GraphQL reads (04.12.2026, live mode): `gh api graphql -f query='query { … }'` is recognized in code
  (`check.rs`, `gh_graphql_read`) and checked without its fields, so the `-f`/`-F` `ask` does not fire. Only when every
  field is literal, the `query` field starts with `query` or `{` and has no `mutation`/`subscription`, and there is no
  `-F x=@file`, `--input`, `-X`/`--method`. This resolves the "read-only `query` with `-f`" extra question accepted above.
- Week's corpus rerun with the defaults: 58 calls `silent`/`split` → `allow` (PowerShell pipelines), 3 → `ask`
  (`gh api … -f/-F`; one of them is a read-only GraphQL `query`, `-f` cannot tell it from a write — kept: a rare extra
  question is cheaper than a missed write).

### Allow from Claude settings: union of shells

Revises "`allow` — rules of the invoked tool" (rules.md). `allow` from the settings is the union of
`Bash(...)` and `PowerShell(...)`, like `deny`/`ask`: `git diff`, `grep`, `php` mean the same in any shell, and
parts inside `sh -c` from PowerShell and git under PowerShell should not require separate `PowerShell(...)` rules.
A bare `Bash`/`PowerShell` still allows only its own tool. Deletion keeps a canonical form per shell (`rm -rf …` vs
`Remove-Item -Recurse -Force …`), so a Bash `rm` pattern never allows `Remove-Item`. Other PowerShell aliases are
checked by the name as written (aliases are not expanded): `Bash(cat *)` also allows PowerShell `cat` (`Get-Content`),
`Bash(ls *)` — `ls` (`Get-ChildItem`), `Bash(curl *)` — `curl` in Windows PowerShell 5.1 (`Invoke-WebRequest`). Same
meaning, accepted.

Done 04.12 (`src/check.rs`). Week's corpus, PowerShell replay: `allow` 1.9% → 22.2% (174 calls
`silent`/`split` → `allow`, together with the default config's cmdlets); Bash unchanged.

### Speed: no caches

No caches between calls (settings and config are read on every call). Within a call: rules are parsed
once (lowercase, characters, ` *`/`:*`), cut off by the literal prefix up to the first `*`, matching
without full brute force.

Done 04.12 (`src/pattern.rs`: `Pattern`, `Text`; `src/check.rs`: patterns prepared in `Checker::new`/`with_config`).
After the prefix check: greedy matching back to the last `*`; the full table is only for a text with holes under
`deny`/`ask` (`Holes::Any`). Rules are scanned linearly in their order (the first match gives the reason), no index.
The old matcher stays in the tests as the reference (800k random cases). Week's corpus (3761 entries,
settings with 625 rules): `corpus-diff` 430 s → 4.6 s, analysis and decision 152 s → 2.3 s
(~0.6 ms per call, including script reads); decisions and the draft are byte-identical.

### Broad project allow lists

Cleaned up at replacement (stage 7): backup; shared safe ones — into `allow` of our config; narrow simple ones — stay;
broad ones and one-off junk — deleted. This is exactly what the hook fixes: the agent splits the command into simple ones, and
"don't ask again" saves a simple rule.

## Minor items

- `bash`/`sh -n` (syntax check) is not running a script.
- `Start-Process -FilePath $var` — name from the literal value, as with `& $var`; `Get-Content f | sh` — read
  and parse the file; `… | iex` — `Dynamic`.
- `corpus-diff --shadow`: the project directory is not `cwd`, but the nearest one upward with `.claude/` (or `project_dir` in
  the log line).
- `secrets.rs`: names `*_PASS`, `$env:…PASS`; a mask that does not break PowerShell syntax.
- Open: `kill -0` under the user's `ask Bash(kill *)` — a user rule, the hook does not touch it.

Done 04.12:
- `sh -n` / `-o noexec` (not with `-i`): nothing nested is parsed (`src/analyze.rs`, `nested_shell`).
- `Start-Process`: `-FilePath` and `-ArgumentList` with variables assigned in the chain are split as a command line;
  the pieces stay variables for matching, as with `& $exe` (week: 2 calls were `ask-dynamic`).
- Pipe from a file: the stage before `|` is one command that only outputs one file (`cat f`; `Get-Content`/`gc`/`cat`/
  `type` with `-Raw`, `-Encoding`, `-Path`/`-LiteralPath`) — the shell or `iex` after it gets that file as its script,
  read from that stage's directory; otherwise as before (`Dynamic`). `Stdin::Pipe(Option<Piped>)`, `piped_file`.
- `iex` / `Invoke-Expression` without arguments reading the pipeline: `Dynamic` (before: no part, a hole under
  `allow iex *`; case in `bypass.toml`).
- `corpus-diff`: project directory — the nearest upward from `cwd` with `.claude/`, not the home directory.
- `secrets.rs`: names `PASS`, `*_PASS`; the mask keeps quotes, an unquoted assigned value becomes `'***'`. Log
  lines masked the old way do not match the corpus in `corpus-diff --shadow` ("not in corpus").

## Rerun after 6a (04.12.2026)

Corpus `since-2026-11-27` refreshed (4141 entries, all projects), `corpus-diff --shadow` with the 6a hook; report
`corpus/week-6a6/`.

- Replay: Bash `allow` 1075 calls, `silent` 547, `split` 1045; PowerShell `allow` 264, `silent` 684, `split` 496
  (live log: PowerShell `allow` 3%).
- Live `allow` → replay not `allow`: 9 calls, all expected:
  - 2 × `gh api graphql -f …` → `ask` (default config; one is a read-only `query`, accepted);
  - `cd … && rm -rf .claude/tmp/xl38` → `split`: the path is full now, a relative pattern does not match it;
  - PowerShell `Remove-Item` with a variable path → `split`;
  - 5 calls with `cwd` outside the project (a temp directory, the memory directory): the replay does not know the live
    project directory. Since 04.12 the log line has `project_dir` (`CLAUDE_PROJECT_DIR`), and `corpus-diff` replays
    with it; older lines don't have it.
- The bypasses from the week's report: none is `allow`.
- Old guard ask/deny → new `allow`: 1, an old guard false positive (`echo "del in PR: $f"` taken for a deletion).

## Out of scope

- Writing to `.claude/tmp` via Write/Edit (a Claude protected path, allow rules do not lift it). A possible
  way is the hook's `allow` on `Write|Edit` or moving such files out of `.claude`; not taken.
