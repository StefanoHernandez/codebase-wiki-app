#!/usr/bin/env node
import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { join, resolve } from 'node:path';

const REPO_ROOT = resolve(import.meta.dirname, '..');
const FIXTURE_PATH = join(REPO_ROOT, 'tests', 'fixtures', 'rag-eval-queries.json');

function binName() {
  return process.platform === 'win32' ? 'codebase-wiki-mcp.exe' : 'codebase-wiki-mcp';
}

function defaultDataDir() {
  if (process.env.CODEBASE_WIKI_DATA_DIR) {
    return process.env.CODEBASE_WIKI_DATA_DIR;
  }
  const home = homedir();
  if (process.platform === 'darwin') {
    return join(home, 'Library', 'Application Support', 'com.codebasewiki.app', 'rag');
  }
  if (process.platform === 'win32') {
    const local = process.env.LOCALAPPDATA || join(home, 'AppData', 'Local');
    return join(local, 'com.codebasewiki.app', 'rag');
  }
  const xdg = process.env.XDG_DATA_HOME || join(home, '.local', 'share');
  return join(xdg, 'com.codebasewiki.app', 'rag');
}

function findBinary() {
  const name = binName();
  const candidates = [
    join(REPO_ROOT, 'target', 'release', name),
    join(REPO_ROOT, 'target', 'debug', name),
    join(defaultDataDir(), 'bin', name),
  ];
  return candidates.find((p) => existsSync(p)) ?? null;
}

function runMcp(bin, args) {
  try {
    const stdout = execFileSync(bin, args, {
      cwd: REPO_ROOT,
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    return { ok: true, stdout };
  } catch (err) {
    const stdout = err?.stdout ? String(err.stdout) : '';
    const stderr = err?.stderr ? String(err.stderr) : '';
    return { ok: false, stdout, stderr, message: err?.message ?? String(err) };
  }
}

function parseJsonLines(text) {
  const rows = [];
  for (const line of text.split(/\r?\n/)) {
    const trimmed = line.trim();
    if (!trimmed) continue;
    try {
      rows.push(JSON.parse(trimmed));
    } catch {
      // Ignore non-JSON lines.
    }
  }
  return rows;
}

function main() {
  const bin = findBinary();
  if (!bin) {
    console.log(
      'eval-rag: codebase-wiki-mcp binary not found (checked target/release, target/debug, and <data_dir>/bin); skipping.',
    );
    process.exit(0);
  }

  const statusRes = runMcp(bin, ['status', '--repo', '.', '--json']);
  if (statusRes.ok) {
    const [status] = parseJsonLines(statusRes.stdout);
    if (status && status.indexed === false) {
      console.log(`eval-rag: repository is not indexed (${status.error ?? 'no index'}); skipping.`);
      process.exit(0);
    }
  }

  const queries = JSON.parse(readFileSync(FIXTURE_PATH, 'utf8'));
  let hitAt1 = 0;
  let hitAt5 = 0;
  let mrrSum = 0;
  const misses = [];

  for (const item of queries) {
    const args = ['search', '--repo', '.', '-k', '5'];
    if (item.glob) {
      args.push('--glob', item.glob);
    }
    args.push('--json', '--', item.query);

    const res = runMcp(bin, args);
    const rows = parseJsonLines(res.stdout);
    const errRow = rows.find((r) => r.event === 'error');
    if (!res.ok || errRow) {
      const msg = errRow?.message ?? res.stderr?.trim() ?? res.message;
      if (/No model installed|No index for this repo/i.test(msg)) {
        console.log(`eval-rag: ${msg}; skipping.`);
        process.exit(0);
      }
      misses.push({ query: item.query, glob: item.glob, expectPath: item.expectPath, got: [], error: msg });
      continue;
    }

    const rankIdx = rows.findIndex((hit) =>
      item.expectPath.some((exp) => hit.path === exp || hit.path.includes(exp)),
    );
    if (rankIdx !== -1) {
      const rank = rankIdx + 1;
      if (rank === 1) hitAt1 += 1;
      if (rank <= 5) hitAt5 += 1;
      mrrSum += 1 / rank;
    } else {
      misses.push({
        query: item.query,
        glob: item.glob,
        expectPath: item.expectPath,
        got: rows.slice(0, 3).map((r) => r.path),
      });
    }
  }

  const total = queries.length;
  const pct = (n) => ((n / total) * 100).toFixed(1);
  console.log(`RAG evaluation (${total} queries, bin: ${bin})`);
  console.log(`  hit@1: ${hitAt1}/${total} (${pct(hitAt1)}%)`);
  console.log(`  hit@5: ${hitAt5}/${total} (${pct(hitAt5)}%)`);
  console.log(`  MRR:   ${(mrrSum / total).toFixed(4)}`);

  if (misses.length > 0) {
    console.log(`\nMisses (${misses.length}):`);
    for (const m of misses) {
      const g = m.glob ? ` [glob: ${m.glob}]` : '';
      const detail = m.error ? `error: ${m.error}` : `got: ${m.got.join(', ') || '(none)'}`;
      console.log(`  - "${m.query}"${g} -> expected ${m.expectPath.join(' | ')}; ${detail}`);
    }
  }
}

main();
