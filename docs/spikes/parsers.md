# Parser spike (stage 1)

27.11.2026. Code: `src/bin/parse-spike.rs`, `src/bin/cold-start.rs`. Data: `corpus/all.jsonl`, all 14 758 unique
Bash/PowerShell calls from transcripts (outside git). The examples below are anonymized and reduced to a minimal form.

Grammars: `tree-sitter` 0.27.2, `tree-sitter-bash` 0.25.1, `tree-sitter-powershell` 0.26.6. Only the
top level is parsed: nested `sh -c "..."` and `powershell -Command` are not parsed, that is stage 2.

## Unparsed share

A failure is a tree containing an `ERROR` or `MISSING` node.

| Language | Commands | Failures | Share | Of them with a triggered old guard rule | Failures | Share |
|---|---|---|---|---|---|---|
| Bash | 10 207 | 16 | **0.16%** | 189 | 0 | 0% |
| PowerShell | 4 551 | 92 | **2.02%** | 160 | 4 | 2.5% |

Parsing is fast: on average 51 µs per Bash command and 90 µs per PowerShell command, at most 6.6 ms.

## PowerShell: why it does not parse

Almost all failures are legitimate PowerShell syntax the grammar does not know. There are almost no broken commands among them.

| Cause | Commands | Minimal example |
|---|---|---|
| Flag with a glued value (native argument) | 19 | `git log -S"текст" -- путь`, `git log -L16,16:file.js` |
| Numeric suffix `KB/MB/GB` | 18 | `$x.Length/1MB`, `Where-Object { $_.Length -lt 60MB }` |
| `\"` inside a string in an argument: in PowerShell this is not escaping but gluing of adjacent tokens | 10 | `mysql -e "SELECT \"x\""`, `gh api graphql -f query='...\"o\"...'` |
| `@name/...` in an argument | 10 | `pnpm --filter @scope/pkg build` |
| Calculated property `@{...}`, then the next argument after a comma | 5 | `Select-Object @{n='MB';e={...}}, Length` |
| `$var..x`, `$var\путь`, `$env:X\путь` in an argument | 4 | `git log $base..HEAD`, `Get-Content $w\file.toml` |
| Other | 26 | `foreach (...) {...}` at the start of the line, `stash@{0}`, `--format "{{.Names}}"`, `$(if(...){...})` inside an argument, `& $exe ...`, etc. |

The first six causes come down to one language rule: in command mode PowerShell glues adjacent tokens
(string, variable, bare word) into one argument, and the grammar does not support this everywhere. Plus a separate hole with
numeric suffixes.

## Bash: why it does not parse

16 commands, all minor:
- heredoc with a short delimiter (`<<'E'`) and a Python/Rust body — 4;
- `exec 3<>/dev/tcp/...` — 2;
- here-string `<<<` after `2>&1` — 2;
- an unpaired backtick inside `"..."`, on which bash itself would fail too — 3;
- other — 5.

## Cold start

The `cold-start` binary: reads hook JSON from stdin, parses the command with the tool's grammar and exits. Both grammars
are in the binary, size 2.5 MB. For each input, 50 runs from node after 3 warm-up runs. The numbers include the cost of
`spawn` on Windows (about 20 ms, see the minimum).

| | Median | p95 | Min |
|---|---|---|---|
| Rust, Bash | 34 ms | 52 ms | 20 ms |
| Rust, PowerShell | 35 ms | 110 ms | 20 ms |
| node guard, Bash | 99 ms | 145 ms | 62 ms |
| node guard, PowerShell | 93 ms | 147 ms | 66 ms |

The "tens of ms" target is met. The node guard is faster in this measurement than the 260–750 ms from `initial-decisions.md`: there
the time was measured through Claude Code, here it is a direct launch. The ratio is about 3×.

## Gate

- **Bash: passes** (0.16%).
- **PowerShell: borderline** (2.02% with a threshold of ~2%). Left as is, this means ~2% extra "split the
  command" denials on PowerShell. For comparison: on the same stream the old guard asked, denied or required a rewrite
  on 3.5% of PowerShell commands.

**Decision (27.11.2026): accept as is, move on to stage 2.** Extra denials are absorbed by the "repeated denial →
`ask`" safeguard and the agent rewriting the command. The grammar patch (token gluing in command mode, `KB/MB/GB` suffixes)
will be revisited after shadow mode: it will show how many "unparsed" denials there really are.
