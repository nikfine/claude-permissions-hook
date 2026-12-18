# Initial decisions

Discussion of 27.11.2026. No code yet; next step: the plan.

## What we are building

A port of the old guard (a global PreToolUse hook on `Bash|PowerShell`, ~530 lines of regexes) to Rust
as a separate project — parsing the command with a real parser instead of searching the string.

## Why: the data

Summary over 66 transcripts (23–25.11.2026, 2525 Bash/PowerShell calls):

| Source of the prompt | Prompts | Compound |
|---|---|---|
| guard, old rule "any git write" (before 24.11 12:45) | 214 | 214 |
| guard after the rule was narrowed | 54 | 52 |
| rejected by the user without a hook decision (built-in checks / `ask` rules) | 9 | — |

- The user's `permissions.allow` has bare `Bash` and `PowerShell` — there are no allow-rule misses, the prompts come from the guard.
- The remaining guard prompts are of two kinds:
  1. **mixed chain**: a dangerous part (`git push`, `gh release edit`, `gh pr merge`, `gh workflow run`) glued to
     safe ones (`git log`, `gh run list`, `sleep`) — a prompt for the whole line;
  2. **regex false positives**: `tool worktree rm --help`, text inside a heredoc, `git config --global` in
     a script for a throwaway container, "deletion by a path with the `$LASTEXITCODE` variable".

## Decisions

- **Rust, a single binary**, Windows / Linux / macOS. The hook is called on every call, so cold start matters
  (currently the node guard: 260–750 ms per call).
- **For the author only for now**, not a public product.
- **Parsing with a parser** (tree-sitter: bash, PowerShell). Heredoc body, string literals, `--help` are data, not
  actions. Nested `bash -c "..."`, `powershell -Command "..."`, `wsl ... sh -c '...'` are parsed recursively.
- **Guard rules apply to parts**, not to the string. Behavior: parity with the old guard, except
  the false positives from the data above.
- **Mixed chain** (there is a part with a prompt and there are other parts) → denial with a message to the agent: "run `A; B`
  separately, `C` separately". A chain of one dangerous part → `ask`, as now.
- **The hook never answers `allow`.** Permission stays with the standard `permissions.allow`. Per the docs, the hook's `allow`
  would not override `deny`/`ask` rules anyway.
- **Unparsed** → `deny` with advice to the agent to split the command into simple parts. Not silence: the guard is a
  safety net, fail-closed.
- **Safeguards for denial:** a repeated "split"/"unparsed" denial in the same session for the same command → `ask`
  (against a loop); running a shell script file — the hook reads and parses the file (otherwise the denial is bypassed via a file);
  a command built on the fly (`eval`, `Invoke-Expression`, `& $var`) → `ask`, not a denial.
- **No skill for the agent needed**: the denial text teaches. We will revisit after shadow mode.
- **Test corpus from transcripts**: all commands on which the old guard asked or denied, plus a control
  sample of silently passed ones. The port is compared against the corpus: where the new decision differs from the old one — manual
  review.

## Revision 27.11.2026 (stage 3)

Details in [rules.md](rules.md). Changes the decisions above:

- **Not a port of the guard, but a check against Claude settings.** No git/gh/deletion rules or config of our own: each
  part is checked against `permissions` of the standard settings, plus a built-in "always forbidden" list (system destruction).
  We do not aim for parity with the old guard.
- **The hook answers `allow`** when all parts are in `allow`. Condition: no bare `Bash`/`PowerShell` in `allow`:
  Claude asks about an unknown simple command, "don't ask again" saves a simple command.
- **Compound with a non-allowed part** → `deny` "split", so that the prompt and the saved rule are for a simple
  command.
- **Operation isolation**: the danger and allowedness of each part — without regard to the others (`cd`, assigned
  variables are not taken into account).

## Revision 04.12.2026 (shadow mode results)

Details in [shadow-review.md](shadow-review.md). Changes the decisions above:

- **Own config** `config.toml` (`deny`/`ask`/`allow`) on top of Claude settings, and it wins over them; the built-in
  "always forbidden" list moves into its defaults. No file or a broken one — as if it did not exist.
- **`allow` only on what the model understood**: data — by a whitelist of nodes, an irreducible deletion path does not
  match `allow`.
- **`allow` from Claude settings — union of `Bash` and `PowerShell`**, like `deny`/`ask`.

## Rejected

- ~~Hook "all parts in allow → `allow`" (the first idea): the data has not a single prompt caused by an allow-rule miss.~~
  Brought back in the 27.11 revision: the argument relied on bare `Bash`/`PowerShell` in `allow`.
- Existing hooks ([liberzon/claude-hooks](https://github.com/liberzon/claude-hooks),
  [gwatts/claude-compound-bash](https://github.com/gwatts/claude-compound-bash),
  [broven/claude-permissions-plugin](https://github.com/broven/claude-permissions-plugin)): bash only, they solve
  the allow problem, not the guard one.

## Sources

- [Configure permissions](https://code.claude.com/docs/en/permissions) — order deny → ask → allow, the hook's `allow` does not
  override `deny`/`ask` rules.
- [Hooks reference](https://code.claude.com/docs/en/hooks) — PreToolUse input/output format.
- [tree-sitter-powershell](https://docs.rs/crate/tree-sitter-powershell/0.26.3/source/README.md).
