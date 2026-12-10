# Hardening, Plugin Alignment, RAG 2.0 & Symbol Drift — Implementation Plan

> **For agentic workers:** Execute task-by-task using Hydrogen subagents (`invoke_subagent`, `TypeName: "self"`, `Model: "flash_lite"`, escalating to `"flash"` only if needed after 2 failed attempts). Never run two write-capable subagents concurrently on the same repository.

**Goal:** Harden app and plugin privacy/memory/budget parity, upgrade code RAG to 4-column weighted FTS5 + AST symbol boost + live exact-text search with versioned evaluation, and add pure-Rust `tree-sitter` Symbol Drift detection in Salute and MCP.

**Spec:** `docs/superpowers/specs/2026-12-10-rag2-hardening-symbol-drift-design.md`

## Global Constraints
- **NEVER** run `git add -A` or `git add .` — stage every file explicitly by name.
- **NEVER** merge to `main`, create git tags, or push to remotes (`git push`) without Stefano's explicit ok.
- **NEVER** read/print/commit any term from `wiki/.private-terms`.
- **NEVER** touch real agent configs (`~/.claude*`, `~/.codex`, `~/.cursor`, `~/.gemini`) in tests or commands.
- **`codebase-wiki-app`**: all Rust crates pinned `=x.y.z` (rustc `1.90`); UI strings bilingual in `src/i18n/{it,en}/` (`tests/no-italian.test.ts`); `btn-human` only for human-authority actions; `resources/validate-wiki.py` never edited by hand; `@tauri-apps/*` imported only in `src/api.ts`.
- **`codebase-wiki-llm`**: edit only `canonical/` and `scripts/` (plus `README.md` / `wiki/`), then run `python3 scripts/generate-host-packages.py` and `bash scripts/run-tests.sh`.

## Tasks
- [x] Task 0: Branch `feat/rag2-symbol-drift` + spec & plan docs
- [ ] Task 1: Plugin `codebase-wiki-llm` improvements (`remind-wiki-sync.sh`, `check-private-terms.sh`, `/wiki-ingest`, `/wiki-lint`, tests, regenerate)
- [ ] Task 2: App hardening, hygiene, Linux RSS trim (T4), budget byte-parity & parser parity test
- [ ] Task 3: RAG 2.0 core — AST symbols, 4-column weighted FTS5 (Schema v4), `path_glob` pushdown & definition boost
- [ ] Task 4: Live exact-text lane (`live_text.rs`), E2E privacy test (T6), `Ricerca` UI & versioned RAG benchmark
- [ ] Task 5: Pure-Rust Symbol Drift engine (`symbol_drift.rs`), MCP tool & `Salute` view
- [ ] Task 6: End-to-end verification (T4, T6, RAG eval) & `/wiki-sync` on both repos
