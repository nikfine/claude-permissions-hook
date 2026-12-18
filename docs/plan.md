# Plan: hook that checks command parts against Claude settings

Decisions are in [initial-decisions.md](design/initial-decisions.md). Checklist: [todo.md](todo.md).

## Stage 0. Corpus

Without a corpus there is nothing to check "parity with the old guard" against.

- `tools/extract-corpus.mjs` pulls from the transcripts of all projects (`$CLAUDE_CONFIG_DIR/projects/**/*.jsonl`, `~/.claude` by default) every
  Bash/PowerShell call: `tool_name`, `command`, `cwd`, project, time.
- The old guard's decision is taken **not from the transcript** (the guard changed; git was narrowed on 24.11) but by running the current
  old guard on each record. So the baseline is the current behavior.
- Corpus: all records with an `ask`/`deny`/rewrite decision plus a control sample of silent ones (per project, up to ~2000).
  Duplicates by command text are collapsed.
- The corpus lives in `corpus/`, **in `.gitignore`**: it holds your paths, names, commit texts. Only synthetic
  test cases go into git.

## Stage 1. Parser check (gate)

- Spike on `tree-sitter-bash` and `tree-sitter-powershell`: parse every corpus command, share of `ERROR`/`MISSING` nodes
  separately for bash and PowerShell, examples of failures.
- **Gate:** unparsed share per language. If it is above ~2% on legitimate commands, we decide together before stage 2:
  patch the grammar, another parser, or the "repeated denial → `ask`" safeguard becomes mandatory from day one.
- Measure cold start of the binary with both grammars (target: tens of ms; the node guard is currently 260–750 ms).

## Stage 2. Command model

From the parse tree, a flat list of simple commands that rules apply to:

- simple command: name, arguments (with quotes resolved), redirections, working directory at this position
  (accounting for `cd`/`Set-Location`/`git -C`), link to neighbors (`&&`, `;`, `|`);
- data, not actions: heredoc body, string literals, PowerShell here-strings, arguments after `--help`;
- recursion: `bash -c`, `sh -c`, `powershell -Command`, `pwsh -c`, `wsl ... -- sh -c`, `cmd /c` — the nested
  string is parsed by the same parser;
- running a script file (`bash x.sh`, `powershell -File x.ps1`, `./x.sh`; `node`/`python` — no, shells only) —
  read the file and parse it; no file — `deny` with advice;
- dynamics: `eval`, `Invoke-Expression`, `& $var`, `$(...)` in command name position — marked "built on the fly";
- substitution of variables assigned a literal value exactly once (like `substitute` in the old guard).

Unit tests for the model: quotes, heredoc, nested `-c`, `cd` before a command, PowerShell 5.1 syntax.
Synthetic cases of the old guard's false positives are in `tests/cases/false-positives.toml`.
Model decisions are in [command-model.md](design/command-model.md).

## Stage 3. Checking parts against Claude settings

Decisions are in [rules.md](design/rules.md). No rules or config of our own: the hook checks each part against
`permissions` of the standard settings. (Revised 04.12: own config on top, see stage 6a.)

- Reading settings: user, project, `.local`, managed; on every call; broken JSON → `deny`.
- Matching a part against `Bash(...)`/`PowerShell(...)` patterns using Claude's syntax; `deny`/`ask` — union of
  both shells, `allow` — rules of the invoked tool.
- Built-in "always forbidden" list (system destruction) — with the same patterns.
- Deletion normalization: one part per target, full path, flags in one form.
- Isolation: the directory after `cd` is unknown, assigned variables are not substituted.

## Stage 4. Decision per call

Table in [rules.md](design/rules.md#decision-per-call): `deny` → unparsed → on the fly → single `ask` →
all in `allow` → `allow` → single unknown — silent → otherwise "split".

Loop safeguard: a repeated "split"/"unparsed" denial in the same session (`session_id`) for the same command →
`ask`. State is a small per-session file in temp.

Protocol: PreToolUse JSON on stdin, response is `hookSpecificOutput` JSON with `permissionDecision` and a reason. An error in the
hook itself (panic, broken input) → `deny`.

## Stage 5. Corpus run

- `cargo run --bin corpus-diff`: run the corpus through the hook with settings that have no bare `Bash`/`PowerShell` in `allow`.
  Numbers: how many `allow`, silent (Claude asks), "split", `ask`, `deny`.
- Draft allow list: frequent simple corpus commands as `Bash(...)`/`PowerShell(...)` patterns — for the
  user to review; the hook itself writes them nowhere.
- Comparison with the old guard in one direction only: where the old one denied or asked and the new one answered `allow` —
  manual review.

## Stage 6. Shadow mode

- `--shadow` flag: the hook decides nothing, it logs the decision it would have made (`src/shadow.rs`). Bare
  `Bash`/`PowerShell` are dropped from `allow`, the loop safeguard is off. Hooked up next to the old guard.
- Log: `$CLAUDE_PERMISSIONS_HOOK_HOME` or the platform's local data directory, on Windows
  `%LOCALAPPDATA%\claude-permissions-hook\data\shadow.jsonl`. One line per call: time, session, tool, `cwd`,
  command text, decision category, reason, hook time in ms (excluding process start). Secrets in the command and reason are
  masked (`src/secrets.rs`: `mysql -p…`, `--password=…`, `*_TOKEN=…`, `Authorization:`, password and `?token=` in
  URLs, token formats, PEM), field `masked`; `corpus-diff --shadow` masks the corpus the same way for comparison.
- A week of normal work, then the comparison:
  `node tools/extract-corpus.mjs --since <hook-up date>` → `corpus/since-<date>.jsonl` (old guard's decision),
  `cargo run --release --bin corpus-diff -- corpus/since-<date>.jsonl --out corpus/week --shadow` — the same tables
  plus live decisions, hook time and live/replay mismatches.
- Check live: whether the dialog has "don't ask again" and which rule it saves. Test project
  in a temp directory, `claude --setting-sources project,local`, hook with `--no-bare-allow` (otherwise the hook sees the bare rules
  of the user settings, but Claude does not).
- From the log — the share of "unparsed" denials on PowerShell: decide whether a grammar patch is needed
  ([spike](spikes/parsers.md): 2.02%, accepted as is).

## Stage 6a. Follow-ups from shadow mode

Decisions are in [shadow-review.md](design/shadow-review.md). Order:

1. **`allow` holes.** Whitelist of data nodes (the tail after `<<EOF` is code), an irreducible deletion path does not
   match `allow`, `find -exec`/`-delete`. First the bypass cases `tests/cases/bypass.toml` (red), then
   model and matching fixes.
2. **Own config.** `config.toml` in the data directory: `deny`/`ask`/`allow`, order "ours → Claude" for each
   kind; defaults in the binary (the built-in "always forbidden" list moves there); no file or
   broken — defaults. Tests for precedence and for a broken file.
3. **Claude `allow` — union of shells.** Change `check.rs`, tests; corpus run — how many PowerShell calls
   move from silent/split to `allow`.
4. **Speed** of `pattern.rs`: prepare rules once per call, cut off by prefix, match without full
   brute force, no caches. Measure on the log before/after.
5. **Minor items** from shadow-review.md: `sh -n`, `Start-Process -FilePath $var`, `Get-Content f | sh`, `| iex`,
   `corpus-diff` and the project directory, `secrets.rs` (`*_PASS`).
6. Rerun the corpus and compare with the week's log; bypasses from the report — not a single `allow`.

Live (stage 6 test project): does the hook's `allow` lift Claude's check of redirection targets.

## Stage 7. Replacement

- On your command: in `settings.json` the new hook replaces the old guard, bare `Bash`/`PowerShell` are removed from `allow`,
  the approved allow list is added. The old file goes to an archive, not deleted right away.
- Clean up broad project allow lists (backup; shared safe ones — into `allow` of our config; broad ones and junk — out).
- Release binary build for Windows; Linux/macOS — `cargo test` in GitHub Actions CI on three OSes (once the repository
  is on GitHub).

Done 04.12.2026 (backups `*.bak-2026-12-04` next to each changed file):
- User `settings.json`: the old guard's entry runs `claude-permissions-hook.exe` (live mode, same
  `timeout`/`onFailure: block`); bare `Bash`/`PowerShell` removed from `allow`. The old guard and its backup are archived
  (`extract-corpus.mjs --guard` takes it from there).
- Shared allow list: `config.toml` in the data directory — the default plus read-only commands (`cd`, `ls`, `cat`,
  `grep`, `rg`, `head`/`tail`, `wc`, `jq`, `find`, `timeout`, `mkdir`, `git status|diff|log|show|grep|rev-parse|ls-files|merge-base`,
  `docker ps`, `Get-ChildItem`, `Get-Content`, …). Not in it: `mysql`, `sed`, `cp`, `curl`, `Invoke-WebRequest`,
  `New-Object`, test runners — they write or run code; projects allow them themselves.
- Project allow lists cleaned up as described above: compound and one-off rules, whole tools that
  run unparsed code or write/destroy, and loopholes (`awk ' *`, `python -c ' *`) removed; shared ones moved to
  `config.toml`; narrow ones stay. The shadow hook entry is removed.

## Out of scope

- Other hooks of the user — stay as they are.
- Parsing python/node code inside a command — like the old guard, we do not parse it.
- A skill for the agent — not needed, the denial text teaches; we will revisit after shadow mode.
