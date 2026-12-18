# Command model (stage 2)

Discussion of 27.11.2026. The model turns the parse tree into a flat list of parts. Rules (stage 3) work on
parts, the combined decision (stage 4) on parts and segments. The model itself decides nothing: it only describes what
will run.

## Parts

- `Command` — a simple command: name, arguments (words), prefix environment variables, redirections, the directory where it
  will run, flags `help` (has `--help`, `-?`, `/?`), `remote` (runs in a container or on another machine) and
  `stdin_args` (arguments come from stdin, as with `xargs`).
- `Dynamic` — the command is built on the fly: `eval`/`Invoke-Expression` with a non-literal argument, `& $var`,
  `$(...)` in name position, `-EncodedCommand`, a script from a pipeline (`curl ... | bash`).
- `Unparsed` — an `ERROR`/`MISSING` node or nesting deeper than 8. Everything parsed outside the error also goes into the
  list: a `deny` for system destruction wins over the "split" advice.
- `ScriptUnreadable` — running a script file that cannot be read: no file, unknown directory, larger than 1 MB.

A word is a list of pieces: literal, variable, substitution (`$(...)`, PowerShell expression). Rules need to know
which part of a path is literal and which is not.

**Segment** — a top-level command: parts separated by `;`, newline, `&&`, `||`. A pipeline is one
segment. Parts from nested strings and scripts belong to the segment of the outer command. Stage 4 needs segments for
the advice "run `A; B` separately, `C` separately".

## What executes and what is data

- Executed: commands in `$(...)`, `<(...)`, backticks, `$( )` inside PowerShell strings, `{ ... }` blocks
  in arguments (`ForEach-Object { ... }`), function bodies, `if` branches, loops.
- Data: heredoc body, here-string, string literals, arguments after `--help`. Exception: a heredoc or
  here-string fed to the shell itself (`bash <<'EOF'`): the body is parsed as a script.
- PowerShell assignment to a property of something that is not a variable (`(Get-Item f).X = …`, `[Type]::X = …`)
  is an action the model does not see → "unparsed" (except `[Console]::OutputEncoding`/`InputEncoding`).
- Data is a whitelist (04.12). tree-sitter-bash puts the rest of the line after `<<EOF` (`&& …`, `|| …`, `| …`)
  inside the `heredoc_redirect` node: that is code and is parsed after the command. Any other node in it, or an
  unknown node that contains commands, is "unparsed".

## Recursion and wrappers

- A nested string is parsed by the same parser: `bash`/`sh`/`zsh`/`dash`/`ksh -c`, `powershell`/`pwsh -Command`
  (and the positional argument of `powershell.exe`), `eval` and `Invoke-Expression` with a literal, `cmd /c` (its own minimal
  parser: `&&`, `&`, `||`, `|`, quotes, `^`, `if`/`for`).
- Wrappers are stripped, the inner command is a separate part (the wrapper itself also stays a part): `sudo`, `doas`,
  `env`, `nohup`, `time`, `timeout`, `nice`, `ionice`, `exec`, `command`, `builtin`, `xargs`,
  `Start-Process` with literal `-FilePath`/`-ArgumentList`, `wsl [-- | -e]`, `find -exec`/`-execdir`/`-ok`/`-okdir`
  (`{}` is a hole).
- `docker`/`podman exec`, `docker run`, `docker compose exec`, `kubectl exec`, `ssh` — the inner command with
  `remote = true`. Rules apply to it as to a local one. For docker the border comes from `src/wrappers.toml`, and the
  command remembers its wrappers for nested rules ([rules.md](rules.md#wrappers-and-nested-rules)).
- Script file: `bash x.sh`, `./x.sh`, `x.sh`, `source x.sh`, `. x.sh`, `powershell -File x.ps1`, `.\x.ps1`,
  `& .\x.ps1`. Read relative to the directory where the command will run, and parsed. `source`/`.` and PowerShell dot-source
  share state with the caller. A PowerShell script changes the caller's directory (location is shared per runspace).
- Nesting depth — no more than 8.

## Working directory

A set of candidates, not a single value: each command yields a state "if successful" and "if unsuccessful".

- `cd x && b` — `b` in `x`; `cd x || exit; b` — `b` in `x`.
- `cd x; b` — `b` in `x` **or** in the old directory (the old guard assumed `cd` succeeded). With `set -e`,
  `$ErrorActionPreference = 'Stop'` or `-ErrorAction Stop` on `cd` — only `x`.
- `( ... )`, `$(...)`, script `bash x.sh` — the caller's directory does not change.
- `cd $var`, `cd -`, `popd`, `Pop-Location`, `cd ~` without a known home directory — unknown.
- More than 8 candidates — unknown. `git -C` is not the model, but a helper of the git rules (stage 3).

## Variables

> **Revised at stage 3** ([rules.md](rules.md#operation-isolation)): values assigned by other operations of the chain
> are not substituted into words for rules — only for finding a script file. Below is how values are tracked.

State flows the same way as the directory: a variable is substituted if at this point it has one literal value
on all paths. Assignment in a branch, in a loop, via `read`/`for`/`unset`/`Set-Variable` — the value is unknown.
Names assigned in function bodies are never substituted (the call can be anywhere). A relative path
is substituted too, unlike in the old guard.

Environment variables (`$HOME`, `$env:TEMP`, `~`) stay variables — the rules decide.

A value is stored as pieces, not only as a literal: `S="$HOME/x"; rm $S/y` yields the word `$HOME` + `/x/y`, not
`$S/y`.

## Decisions from the corpus run

- **Command name from the literal tail.** `$O = "$env:LOCALAPPDATA\...\tool.cmd"; & $O ...` — the directory is unknown,
  but the name is known: `tool`. If after the last path separator the name has only a literal, the command is an ordinary part
  with that base name, not `Dynamic`. Without this, "built on the fly" applied to 5% of PowerShell commands (230 of 4551).
- **Environment variables — only for finding a script file.** `powershell -File "$env:USERPROFILE\x.ps1"`: the hook
  runs in the same environment as the shell, so the script path is expanded with the process environment values. Environment values are not
  substituted into words for rules.
- **Script in a container** (`docker exec box sh /tmp/x.sh`): `ScriptUnreadable` with `remote = true`: `ask`, unless a nested
  rule allows it ([rules.md](rules.md#wrappers-and-nested-rules)).
- **State is cheap to copy.** The variable table is shared, copy on write only: otherwise a 34 KB script
  took 270 ms to parse (the parser itself — 10 ms).

## Corpus run

`cargo run --release --bin model-dump`, 14 758 commands, 27.11.2026: no panics, 3.4 s for the whole corpus, at most
23 ms per command (running a 34 KB script).

| | Commands | Dynamic | ScriptUnreadable | Unparsed |
|---|---|---|---|---|
| Bash | 10 207 | 13 | 72 | 21 |
| PowerShell | 4 551 | 21 | 156 | 97 |

ScriptUnreadable — almost all are files deleted after the transcripts were written (worktree, scratchpad), and scripts inside
containers. On live commands the file is usually in place.
