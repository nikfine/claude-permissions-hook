#!/usr/bin/env node
//
// Stage 0: corpus of commands from Claude Code transcripts with the current guard's decision.
//
//   node tools/extract-corpus.mjs --guard FILE [--projects DIR] [--silent N] [--jobs N] [--since ISO --out FILE]
//
// --since (stage 6): only calls not earlier than this date (`2026-11-27` or full ISO), all unique ones go to --out
// (default corpus/since-<date>.jsonl); the corpus.jsonl sample and all.jsonl are not rewritten then.
//
// 1. Take Bash/PowerShell calls from all *.jsonl under --projects (including subagents).
// 2. Collapse duplicates by tool + command + cwd: the guard's decision depends on directory and tool.
// 3. Run each unique entry through the guard hook given by --guard (separate process, as in the hook).
//    Results are cached in corpus/.guard-cache.jsonl; the cache is tied to the guard file's hash.
// 4. corpus/corpus.jsonl gets all ask/deny/rewrite plus a deterministic per-project sample of silent ones;
//    corpus/all.jsonl gets all unique entries with a decision.
//
// corpus/ is in .gitignore: it holds private paths and command texts.

import { createHash } from 'node:crypto';
import { spawn } from 'node:child_process';
import { createReadStream, existsSync, mkdirSync, readdirSync, readFileSync, appendFileSync, writeFileSync } from 'node:fs';
import { createInterface } from 'node:readline';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const CONFIG_DIR = process.env.CLAUDE_CONFIG_DIR || path.join(os.homedir(), '.claude');

const args = parseArgs(process.argv.slice(2), {
    projects: path.join(CONFIG_DIR, 'projects'),
    guard: '',
    silent: '2000',
    jobs: String(Math.max(1, os.availableParallelism?.() ?? os.cpus().length)),
    since: '',
    out: '',
});
if (!args.guard) {
    console.error('--guard FILE is required');
    process.exit(1);
}
if (args.since && Number.isNaN(Date.parse(args.since))) {
    console.error(`--since: not a date: ${args.since}`);
    process.exit(1);
}
const SINCE = args.since ? new Date(args.since).toISOString() : '';
const SILENT_QUOTA = Number(args.silent);
const JOBS = Number(args.jobs);
const TIMEOUT_MS = 20_000;

const CORPUS_DIR = path.join(ROOT, 'corpus');
const CACHE_FILE = path.join(CORPUS_DIR, '.guard-cache.jsonl');
const CORPUS_FILE = path.join(CORPUS_DIR, 'corpus.jsonl');
const ALL_FILE = path.join(CORPUS_DIR, 'all.jsonl');

function parseArgs(argv, defaults) {
    const result = { ...defaults };
    for (let i = 0; i < argv.length; i += 1) {
        const m = /^--([\w-]+)(?:=(.*))?$/.exec(argv[i]);
        if (!m || !(m[1] in defaults)) {
            console.error(`unknown argument: ${argv[i]}`);
            process.exit(1);
        }
        result[m[1]] = m[2] ?? argv[++i];
    }
    return result;
}

const sha = (s) => createHash('sha256').update(s).digest('hex');
const log = (msg) => process.stderr.write(msg + '\n');

// --- 1. collect calls ------------------------------------------------------------------------

function* jsonlFiles(dir) {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
        const full = path.join(dir, entry.name);
        if (entry.isDirectory()) {
            yield* jsonlFiles(full);
        } else if (entry.name.endsWith('.jsonl')) {
            yield full;
        }
    }
}

async function collect() {
    const entries = new Map(); // key -> corpus entry
    const seenToolUse = new Set();
    let files = 0;
    let calls = 0;
    for (const file of jsonlFiles(args.projects)) {
        files += 1;
        const project = path.relative(args.projects, file).split(path.sep)[0];
        const lines = createInterface({ input: createReadStream(file, 'utf8'), crlfDelay: Infinity });
        for await (const line of lines) {
            // Cheap filter before JSON.parse: the files are large.
            if (!line.includes('"tool_use"') || !(line.includes('"Bash"') || line.includes('"PowerShell"'))) {
                continue;
            }
            let record;
            try {
                record = JSON.parse(line);
            } catch {
                continue;
            }
            if (record.type !== 'assistant' || !Array.isArray(record.message?.content)) {
                continue;
            }
            for (const block of record.message.content) {
                if (block?.type !== 'tool_use' || (block.name !== 'Bash' && block.name !== 'PowerShell')) {
                    continue;
                }
                if (SINCE && !(record.timestamp >= SINCE)) {
                    continue;
                }
                const command = block.input?.command;
                if (typeof command !== 'string' || !command || seenToolUse.has(block.id)) {
                    continue;
                }
                seenToolUse.add(block.id);
                calls += 1;
                const cwd = String(record.cwd ?? '');
                const key = sha(JSON.stringify([block.name, command, cwd]));
                const existing = entries.get(key);
                if (existing) {
                    existing.count += 1;
                    if (record.timestamp && record.timestamp < existing.first_seen) {
                        Object.assign(existing, { first_seen: record.timestamp, project, session_id: record.sessionId ?? '' });
                    }
                } else {
                    entries.set(key, {
                        id: key.slice(0, 12),
                        key,
                        tool: block.name,
                        command,
                        cwd,
                        project,
                        session_id: record.sessionId ?? '',
                        first_seen: record.timestamp ?? '',
                        count: 1,
                    });
                }
            }
        }
        if (files % 100 === 0) {
            log(`  files ${files}, calls ${calls}, unique ${entries.size}`);
        }
    }
    log(`collected: files ${files}, calls ${calls}, unique ${entries.size}`);
    return [...entries.values()];
}

// --- 2. run the guard ------------------------------------------------------------------------

function classify(code, stdout, stderr) {
    if (code === 0 && !stdout.trim()) {
        return { decision: 'silent' };
    }
    if (code === 0) {
        try {
            const out = JSON.parse(stdout).hookSpecificOutput;
            return {
                decision: out.permissionDecision,
                reason: String(out.permissionDecisionReason ?? ''),
            };
        } catch {
            return { decision: 'error', reason: `unrecognized stdout: ${stdout.slice(0, 200)}` };
        }
    }
    if (code === 2) {
        return { decision: 'deny', reason: stderr.trim().split('\n')[0] };
    }
    return { decision: 'error', reason: `exit ${code}: ${(stderr || stdout).slice(0, 200)}` };
}

function runGuard(entry) {
    const input = JSON.stringify({
        session_id: entry.session_id,
        transcript_path: '',
        cwd: entry.cwd,
        hook_event_name: 'PreToolUse',
        tool_name: entry.tool,
        tool_input: { command: entry.command },
    });
    return new Promise((resolve) => {
        const child = spawn(process.execPath, [args.guard], { stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true });
        let stdout = '';
        let stderr = '';
        const timer = setTimeout(() => child.kill(), TIMEOUT_MS);
        child.stdout.setEncoding('utf8').on('data', (d) => (stdout += d));
        child.stderr.setEncoding('utf8').on('data', (d) => (stderr += d));
        child.on('error', (e) => {
            clearTimeout(timer);
            resolve({ decision: 'error', reason: e.message });
        });
        child.on('close', (code) => {
            clearTimeout(timer);
            resolve(code === null ? { decision: 'error', reason: 'timeout' } : classify(code, stdout, stderr));
        });
        child.stdin.on('error', () => {}); // the guard may exit before reading all of stdin
        child.stdin.end(input);
    });
}

function loadCache(guardHash) {
    const cache = new Map();
    if (!existsSync(CACHE_FILE)) {
        return cache;
    }
    for (const line of readFileSync(CACHE_FILE, 'utf8').split('\n')) {
        if (!line) {
            continue;
        }
        try {
            const { guard, key, verdict } = JSON.parse(line);
            if (guard === guardHash) {
                cache.set(key, verdict);
            }
        } catch {
            // broken line after an interrupted run
        }
    }
    return cache;
}

async function judge(entries) {
    const guardHash = sha(readFileSync(args.guard)).slice(0, 16);
    const cache = loadCache(guardHash);
    const todo = entries.filter((e) => !cache.has(e.key));
    log(`guard ${guardHash}: cached ${entries.length - todo.length}, to run ${todo.length} (${JOBS} in parallel)`);
    let next = 0;
    let done = 0;
    const started = Date.now();
    const worker = async () => {
        while (next < todo.length) {
            const entry = todo[next++];
            const verdict = await runGuard(entry);
            cache.set(entry.key, verdict);
            appendFileSync(CACHE_FILE, JSON.stringify({ guard: guardHash, key: entry.key, verdict }) + '\n');
            done += 1;
            if (done % 500 === 0) {
                const rate = done / ((Date.now() - started) / 1000);
                log(`  ${done}/${todo.length}, ~${Math.round((todo.length - done) / rate)} s left`);
            }
        }
    };
    await Promise.all(Array.from({ length: JOBS }, worker));
    for (const entry of entries) {
        Object.assign(entry, cache.get(entry.key));
    }
}

// --- 3. select and write ---------------------------------------------------------------------

function select(entries) {
    const loud = entries.filter((e) => e.decision !== 'silent');
    const silent = entries.filter((e) => e.decision === 'silent');
    const byProject = Map.groupBy(silent, (e) => e.project);
    const picked = [];
    for (const [, group] of byProject) {
        const quota = Math.min(group.length, Math.max(1, Math.round((SILENT_QUOTA * group.length) / silent.length)));
        // Ordering by key hash: a deterministic "random" sample.
        picked.push(...group.sort((a, b) => a.key.localeCompare(b.key)).slice(0, quota));
    }
    return [...loud, ...picked];
}

function summary(entries, corpus) {
    const count = (list, field) => {
        const result = {};
        for (const e of list) {
            result[e[field]] = (result[e[field]] ?? 0) + 1;
        }
        return result;
    };
    log('\nall unique, by decision:');
    console.table(count(entries, 'decision'));
    const byTool = {};
    for (const e of entries) {
        byTool[e.tool] ??= {};
        byTool[e.tool][e.decision] = (byTool[e.tool][e.decision] ?? 0) + 1;
    }
    log('by tool:');
    console.table(byTool);
    log(`corpus: ${corpus.length} entries, by decision:`);
    console.table(count(corpus, 'decision'));
    const errors = entries.filter((e) => e.decision === 'error');
    if (errors.length) {
        log(`run errors: ${errors.length}, e.g.: ${errors[0].reason}`);
    }
}

const ORDER = { deny: 0, rewrite: 1, ask: 2, error: 3, silent: 4 };

async function main() {
    if (!existsSync(args.guard)) {
        log(`guard not found: ${args.guard}`);
        process.exit(1);
    }
    mkdirSync(CORPUS_DIR, { recursive: true });
    const entries = await collect();
    await judge(entries);
    const corpus = select(entries).sort(
        (a, b) => (ORDER[a.decision] ?? 9) - (ORDER[b.decision] ?? 9) || a.first_seen.localeCompare(b.first_seen),
    );
    const fields = ['id', 'tool', 'command', 'cwd', 'project', 'session_id', 'first_seen', 'count', 'decision', 'reason', 'hint'];
    const write = (file, list) =>
        writeFileSync(
            file,
            list.map((e) => JSON.stringify(Object.fromEntries(fields.filter((f) => e[f] !== undefined).map((f) => [f, e[f]])))).join('\n') + '\n',
        );
    const sorted = entries.sort((a, b) => a.first_seen.localeCompare(b.first_seen));
    if (SINCE) {
        const out = path.resolve(args.out || path.join(CORPUS_DIR, `since-${args.since.slice(0, 10)}.jsonl`));
        write(out, sorted);
        summary(entries, corpus);
        log(`\nwritten: ${path.relative(ROOT, out)}`);
        return;
    }
    write(CORPUS_FILE, corpus);
    // The whole stream of unique commands: for measurements where the corpus sample is skewed (parser failure rate).
    write(ALL_FILE, sorted);
    summary(entries, corpus);
    log(`\nwritten:${path.relative(ROOT, CORPUS_FILE)}, ${path.relative(ROOT, ALL_FILE)}`);
}

await main();
