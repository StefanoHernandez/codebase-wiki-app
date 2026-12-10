# Design: Hardening, Plugin Alignment, RAG 2.0 & Symbol Drift

## 1. Intento e perché
Portare l'ecosistema **Codebase Wiki** (app desktop + plugin `codebase-wiki-llm`) a uno stato di solidità verificata end-to-end e fare un salto netto di precisione nella ricerca sul codice (`hit@1` su simboli, definizioni, sottocartelle e file appena modificati) e nel rilevamento automatico dell'invecchiamento della wiki (*symbol drift*), senza aggiungere infrastruttura esterna né appesantire il binario UI.

## 2. Obiettivi, Non-obiettivi e Anti-obiettivi
- **Obiettivi:**
  1. Chiudere i gap di igiene, memoria e sicurezza tra app e plugin (pin crate, `malloc_trim` Linux, budget `Core read` identico al byte, hook Antigravity, `check-private-terms.sh` fail-closed, test E2E T4/T6 e parità parser TS ↔ validatore).
  2. Alzare `hit@1` e `MRR` del RAG combinando pesatura multi-colonna su SQLite FTS5, simboli AST, filtro `path_glob` pre-ranking e corsia testuale esatta live sui file modificati/query letterali, misurando tutto con un benchmark versionato nel repo.
  3. Rilevare i simboli di codice citati nella wiki che non esistono più nei sorgenti (`Symbol Drift`), sia nella vista **Salute** dell'app sia come tool MCP per `/wiki-lint`.
- **Non-obiettivi:**
  - Indicizzare le pagine Markdown della wiki nel RAG (resta valida la decisione `0004-rag-solo-codice.md`).
  - Analisi semantica dei tipi stile LSP/compilatore.
  - Cambiare `FORMAT_VERSION` della wiki (resta `0.12.0`).
- **Anti-obiettivi:**
  - Falsi positivi rumorosi nel Symbol Drift (es. scambiare flag CLI, percorsi file o chiavi YAML per simboli scomparsi).
  - Peggiorare i match esatti `snake_case`/`camelCase` o la velocità di indicizzazione.
  - Toccare `main`, tag o release senza ok esplicito di Stefano.

## 3. Vincoli non negoziabili
- **Entrambi i repo**: mai `git add -A`/`.`, nessun push/merge su `main`/tag senza ok esplicito, mai esporre termini di `.private-terms`.
- **App**: crate Rust fissate `=x.y.z` (rustc `1.90`), nessun `cargo update` globale, UI bilingue IT/EN (`src/i18n/`), codice/commit/MCP in inglese, `btn-human` solo per autorità umana, `resources/validate-wiki.py` mai modificato a mano, nessun accesso alle vere config `~/.claude*`, `~/.codex`, `~/.cursor` nei test.
- **Plugin**: modificare solo `canonical/` e `scripts/`, poi rigenerare i pacchetti host con `python3 scripts/generate-host-packages.py` e verificare con `bash scripts/run-tests.sh`.

## 4. Approcci valutati per RAG 2.0 + Symbol Drift
1. **Approccio A (Scelto) — SQLite unificato v4 + FTS5 multi-colonna pesato + tabella `symbols` AST + corsia testuale live**: zero nuove crate, rebuild automatico trasparente dell'indice, un solo parsing `tree-sitter` alimenta sia il ranking RAG sia il Symbol Drift.
2. **Approccio B (Scartato) — Motore esterno (`tantivy` o `ripgrep`)**: gonfia dipendenze/tempi di build o introduce un binario esterno non garantito su Windows/macOS.
3. **Approccio C (Scartato) — Solo post-reranking in memoria sui top-50**: non risolve il taglio di `path_glob` né pesa definizioni e percorsi dentro BM25.

## 5. Architettura dei 4 blocchi

### Blocco 1 — Plugin `codebase-wiki-llm` (`canonical/codebase/`)
1. `scripts/remind-wiki-sync.sh` (Antigravity turn 1): al primo turno (`first=yes`, `host=antigravity`) invoca `resolve-wiki-root.sh` in modalità default (senza `grep`), così Antigravity riceve `Codebase Wiki LLM: wiki_root: <wiki>`, eventuali errori `.wikidir` e avviso handoff.
2. `scripts/check-private-terms.sh`: fail-closed su `.private-terms` symlink o illeggibile (`exit 2`), `git -c core.quotePath=false ls-files`, e `--all` che copre anche file untracked non ignorati (`--untracked`).
3. Workflow `/wiki-ingest` e `/wiki-lint`: hint per usare `search_code` e `check_symbol_drift` quando il server MCP `codebase-wiki` è connesso.

### Blocco 2 — Hardening, igiene e verifiche App (`codebase-wiki-app`)
1. Pin esatti in `src-tauri/Cargo.toml` allineati a `Cargo.lock`.
2. `drop_idle_models` + `libc::malloc_trim(0)` su Linux gnu in `crates/wiki-mcp/src/serve.rs` (T4 / R3).
3. Parità al byte del budget `Core read`: `agent_entry_files` in `WikiSnapshot` (`wiki_fs.rs`), sommato in `src/lib/budgets.ts` e mostrato in `Salute.tsx`.
4. Test di guardia: `tests/parser-validator-parity.test.ts`.

### Blocco 3 — RAG 2.0 (`crates/rag-core`, `crates/wiki-mcp`, `Ricerca.tsx`)
1. Schema SQLite `SCHEMA_VERSION = "4"` con `chunks_fts(path, symbols, subwords, body, source UNINDEXED)` ordinato con `bm25(chunks_fts, 10.0, 8.0, 2.0, 1.0)` e tabella `symbols`.
2. `fts_query` conserva identificatori `>= 2` caratteri, affianca clausola stretta `AND` a `OR`, pre-filtra `path_glob` prima del taglio `POOL`, e applica definition boost deterministico (`1.35×` / `1.20×`).
3. Corsia testuale esatta live (`live_text.rs`) su file `stale`/unindexed e match letterali, esposta come `exactRank` in `Ricerca.tsx`.
4. Test E2E `.private-terms` (T6) e suite di valutazione versionata (`tests/fixtures/rag-eval-queries.json` + `scripts/eval-rag.mjs`).

### Blocco 4 — Symbol Drift (`crates/rag-core/src/symbol_drift.rs`, `Salute.tsx`, MCP)
1. Estrazione simboli AST `tree-sitter` + confronto con riferimenti inline backtick nelle pagine wiki attive (esclusi log/tracker/decisioni/handoff/troubleshooting/glossary e dipendenze/globali noti), segnalando `"spostato in path:line"` se il simbolo esiste altrove nel repo.
2. Tool MCP `check_symbol_drift` in `serve.rs` e comando IPC `check_symbol_drift` in `Salute.tsx`.
