# Checklist

Plan: [plan.md](plan.md).

- [x] 0. Corpus: `tools/extract-corpus.mjs`, old guard run, `corpus/` in `.gitignore`
- [x] 1. Parser spike: unparsed share for bash/PowerShell, cold start — gate
  ([results](spikes/parsers.md): bash 0.16%, PowerShell 2.02% — accepted as is, grammar patch — after shadow mode)
- [x] 2. Command model + unit tests ([decisions](design/command-model.md), `tests/model.rs`, `model-dump`)
- [x] 3. Checking parts against Claude settings ([decisions](design/rules.md), `src/check.rs`, `tests/check.rs`)
- [x] 4. Combined decision, loop safeguard, hook protocol (`src/decide.rs`, `src/loopguard.rs`, `src/hook.rs`,
  `tests/decide.rs`)
- [x] 5. `corpus-diff`, draft allow list ([results](design/rules.md#corpus-run-stage-5),
  `src/bin/corpus-diff.rs`; git global flags; multi-segment scripts — after shadow mode)
- [ ] 6. Shadow mode, a week, comparison (`--shadow`, `src/shadow.rs`; hooked up 27.11.2026 in
  `.claude/settings.local.json`; comparison — with `--since 2026-11-27`, [commands](plan.md#stage-6-shadow-mode))
  — the week's comparison was done on 04.12 ([results](design/shadow-review.md)); still to check live: "don't ask again",
  redirections with the hook's `allow`
- [x] 6a. Follow-ups from shadow mode ([plan](plan.md#stage-6a-follow-ups-from-shadow-mode))
  - [x] 1. `allow` holes: heredoc, deletion after `cd`, `find` (+ `tests/cases/bypass.toml`)
  - [x] 2. Own config `config.toml` (`deny`/`ask`/`allow`, ours wins)
  - [x] 3. Claude `allow` — union of shells
  - [x] 4. Speed of `pattern.rs` (no caches; corpus 152 s → 2.3 s, decisions identical)
  - [x] 5. Minor items: `sh -n`, `Start-Process`, `| sh`, `| iex`, `corpus-diff`, `secrets.rs`
  - [x] 6. Rerun and comparison ([results](design/shadow-review.md#rerun-after-6a-04122026))
- [x] 7. Replace the old guard (04.12.2026, [notes](plan.md#stage-7-replacement); CI on three OSes — once on GitHub)
- [ ] 8. A week of live mode (from 04.12.2026), then a review of the log (`"mode": "live"` lines in `shadow.jsonl`;
  `corpus-diff --shadow`). Collect the problems first, no fixes on single cases. Candidates already seen:
  - one segment with several parts, some not in `allow` (a long pipeline): silent, the user gets the whole command
    and "don't ask again" would save it as one rule; maybe the "rewrite or run it separately" advice there too
    (changes rules.md);
  - `ForEach-Object { $_.Line }`: allow when the block is fully parsed and has no method calls.
  - ~~`bash .claude/tmp/…/x.sh`, `docker exec … sh -c '…'`: the launcher itself was not in `allow`~~ — done 04.12:
    `sh *`, `bash *`, `powershell *`, `pwsh *` in `config.toml` (the inner code is checked anyway); also `docker *`.
  - ~~`docker run --volumes-from X img bash /opt/test.sh` asked: wrong border, unreadable script~~ — done 17.12:
    flag table `src/wrappers.toml`, nested rules `docker * (…)` ([rules.md](design/rules.md#wrappers-and-nested-rules)).
  - ~~`bash < x.sh`: a script from an input redirection was not read and not asked about~~ — done 17.12.
  - `ssh`, `sudo` and other wrappers: move to `wrappers.toml` so that nested rules work for them.
  - `docker exec … sh -c "… ./lint …"`: one segment, one unallowed part inside — the same class as the
    long pipeline.
  - The user's answers are logged since 04.12 13:07 UTC: the same binary on `PermissionRequest`/`PostToolUse`/
    `PostToolUseFailure` writes event lines (`asked`, `ran`, `failed`, `interrupted`; no `decision` field, so
    `corpus-diff` skips them). Decision line → event by `tool_use_id`; `asked` has no id — by session, command, time.
    `silent` + `asked` + `ran` = approved; `asked` without `ran` = rejected (or interrupted before the start);
    `silent` without `asked` = Claude allowed by its own rules. "Don't ask again": diff `settings.local.json` with
    `*.bak-2026-12-04`.
