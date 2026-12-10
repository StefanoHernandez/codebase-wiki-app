---
type: AgentNote
title: Passaggio di consegne
description: Stato del lavoro e prossimo compito per l'agente che riprende l'app Codebase Wiki.
generated: { by: antigravity/unknown, at: 2026-12-10T10:10:00Z }
sources:
  - wiki/SCHEMA.md
  - wiki/log.md
  - wiki/project/work-tracker.md
  - crates/wiki-mcp/src/serve.rs
source_commit: 6c902d9
confidence: high
---

# Passaggio di consegne

## Stato del lavoro
<!-- wiki:state -->

- Tracker IDs: T1, T2, T3, T4, T5, T6
- Goal: branch `feat/rag2-symbol-drift` completato (hardening, RAG 2.0 ibrido, rilevamento symbol drift in Salute e MCP); restano le prove a mano e con modello ONNX reale (T1–T6) e l'eventuale merge/release su ok di Stefano
- Last completed step: implementati hardening (`Cargo.toml` bloccato, `malloc_trim(0)`, parità `coreRead`/`parser-validator-parity`), RAG 2.0 (`SCHEMA_VERSION = "4"` FTS5 4 colonne + AST + corsia live `live_text.rs`, `private_terms_e2e`, `scripts/eval-rag.mjs`) e `check_symbol_drift` (`crates/rag-core/src/symbol_drift.rs`, MCP `serve.rs`, vista `Salute.tsx`)
- Current branch: `feat/rag2-symbol-drift`
- Last commit: `feat(drift,ui): add tree-sitter symbol drift detection in Salute and MCP` (`6c902d9`, prima del sync wiki)
- Worktree: clean dopo il commit di sync wiki

## Baton per il prossimo agente
<!-- wiki:baton -->

| Order | Task | Start files | Done when | Verification command | Notes / blockers |
| --- | --- | --- | --- | --- | --- |
| 1 | T3 - adopt della copia della wiki di prova sul campo e prova delle azioni umane | `resources/validate-wiki.py`, `src/lib/md-edit.ts` | see T3 | `python3 resources/validate-wiki.py --json field-test/docs` | la copia sta nello scratchpad di una sessione: se non c'è più, rifarla dallo zip in `~/Downloads` senza toccare gli originali |
| 2 | T4 - osservare lo scarico dei modelli del server MCP | `crates/wiki-mcp/src/serve.rs` | see T4 | Monitoraggio Attività | serve un server avviato dall'eseguibile locale con modello ONNX |
| 3 | T5 - prova di un agente reale collegato via MCP e verifica live di `feat/rag2-symbol-drift` | `scripts/eval-rag.mjs`, `src/views/Salute.tsx` | see T5 (e ok di Stefano al merge su `main`) | `node scripts/eval-rag.mjs` (con binario e modello ONNX) | mai fare merge su `main` senza ok esplicito di Stefano |

## Blocchi
<!-- wiki:blockers -->

| Blocker | Type | Needed from | Current workaround |
| --- | --- | --- | --- |
| Nessuna macchina Windows | esterno | Stefano | T2 rimandato |

## Rischi noti
<!-- wiki:risks -->

| Risk | Impact | Mitigation | Evidence |
| --- | --- | --- | --- |
| R1 Windows mai provato | azioni o "Collega" rotti su Windows | T2 | [rischi](../project/risks.md) |
| R3 memoria del server MCP | Mac da 8 GB in swap | scarico dopo 5 minuti (T4) | [rischi](../project/risks.md) |

## Comandi già eseguiti
<!-- wiki:commands-run -->

| Command | Directory | Result | Evidence / notes |
| --- | --- | --- | --- |
| `cargo test --workspace --features wiki-mcp/embed` | repo | pass @6c902d9 | 163 pass (14 app + 84 rag-core + 58 wiki-core + 6 wiki-mcp unit + 1 `private_terms_e2e_blocks_indexed_dirty_paths_and_activity_logs`), 0 fail |
| `cargo clippy --workspace --all-targets --features wiki-mcp/embed -- -D warnings` | repo | pass @6c902d9 | 0 avvisi |
| `node --test tests/*.test.ts` | repo | pass @6c902d9 | 199 pass, 0 fail (include `parser-validator-parity.test.ts`, `no-italian.test.ts`) |
| `./node_modules/.bin/tsc --noEmit && ./node_modules/.bin/vite build` | repo | pass @6c902d9 | 0 errori TS, Vite ok |
| `python3 resources/validate-wiki.py --json wiki` | repo | pass @6c902d9+local | exit 0, `findings: []`, `upgrades: []`, `infos: []` |
| `npm run build:app` | repo | pass @224232f | `Codebase Wiki.app` 89 MB; `npx tauri build` senza override ora fallisce per la chiave di firma mancante |
| CI tag `v0.8.2` | GitHub Actions | pass @59ea984 | run 44572670263 → test e 3 build success, release con 14 asset e `latest.json` |

## Da non rifare
<!-- wiki:do-not-redo -->

- Valutazione del RAG su plugin e wiki di prova sul campo, e decisione di cercare solo nel codice: [0004](../project/decisions/0004-rag-solo-codice.md), [log](../log.md).
- Misura del reranker e di 4 modelli di embedding sul codice: [0005](../project/decisions/0005-reranker-facoltativo.md).
- Prove di ranking su 58 domande (identificatori spezzati, CodeRankEmbed scartati; test penalizzati e query in inglese tenuti): [log](../log.md).
- Pulizia dei branch vecchi e della cartella annidata `codebase-wiki-app/`: [log](../log.md).

## Traccia delle prove
<!-- wiki:evidence-trail -->

- `log`: [log.md](../log.md), voci fino al 2026-12-10 (archivio 0.3–0.6 in [log/releases-0.3-0.6.md](../log/releases-0.3-0.6.md))
- `tracker`: T1–T6 aperti; T7–T13 chiusi
- `decisions`: [0004](../project/decisions/0004-rag-solo-codice.md), [0005](../project/decisions/0005-reranker-facoltativo.md)
