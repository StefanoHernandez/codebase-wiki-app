---
type: Engineering
title: Test
description: Suite di test, fixture e valutazione della ricerca.
generated: { by: antigravity/unknown, at: 2026-12-10T10:10:00Z }
sources:
  - package.json
  - tests/helpers/fixture.ts
  - tests/fixture-validator.test.ts
  - tests/parser-validator-parity.test.ts
  - tests/fixtures/rag-eval-queries.json
  - scripts/eval-rag.mjs
  - crates/rag-core/src/chunk.rs
  - crates/wiki-mcp/tests/private_terms_e2e.rs
  - .github/workflows/build.yml
source_commit: 6c902d9
confidence: high
---

# Test

## Suite

| Suite | Comando | Ultimo risultato |
| --- | --- | --- |
| Frontend (node:test) | `npm test` (`node --test tests/*.test.ts`) | 199 pass, 2026-12-10 @6c902d9 |
| Rust | `cargo test --workspace --features wiki-mcp/embed` | 163 pass (14 app + 84 rag-core + 58 wiki-core + 6 wiki-mcp unit + 1 `private_terms_e2e_blocks_indexed_dirty_paths_and_activity_logs`), 2026-12-10 @6c902d9 |
| Clippy Rust | `cargo clippy --workspace --all-targets --features wiki-mcp/embed -- -D warnings` | 0 avvisi, 2026-12-10 @6c902d9 |
| Tipi e bundle | `./node_modules/.bin/tsc --noEmit && ./node_modules/.bin/vite build` | ok (0 errori TS, Vite ok), 2026-12-10 @6c902d9 |

La CI ([operations](operations.md)) lancia tipi, `npm test` e i test Rust prima delle build.

## Fixture
`tests/helpers/fixture.ts` crea repo git temporanei (`makeTempRepo`) e lancia il validatore
vero (`runValidator`); `tests/fixtures/wiki-v2` è una wiki di esempio. `tests/parser-validator-parity.test.ts` verifica la parità fra parser TS (`parseSchemaMarkdown`, `parseFrontmatter`, `parseTrackerMarkdown`, `parseHandoffMarkdown`, `parseRiskRegister`, `listDecisions`, `coreRead`) e validatore Python sia sulla fixture sia sulla wiki del repo. I test Rust usano `tempfile` e non toccano mai le config reali degli agenti; `crates/wiki-mcp/tests/private_terms_e2e.rs` (`private_terms_e2e_blocks_indexed_dirty_paths_and_activity_logs`) verifica end-to-end il blocco di `.private-terms` su indice, file modificati non indicizzati, percorsi e log di attività.

## Valutazione della ricerca
Il 2026-11-11 la ricerca è stata misurata con domande dalla risposta nota (file atteso come
regex) e uno script che calcola hit@1, hit@5 e MRR lanciando `codebase-wiki-mcp search --json`.
Dal 2026-12-10 il benchmark è versionato nel repo: `scripts/eval-rag.mjs` legge 36 query da
`tests/fixtures/rag-eval-queries.json` (incluse query con `--glob`) e calcola hit@1, hit@5 e MRR
su `codebase-wiki-mcp search --repo . --json` (saltando in modo pulito se binario, indice o modello mancano).
Risultati e conclusioni precedenti: [0004](../project/decisions/0004-rag-solo-codice.md),
[0005](../project/decisions/0005-reranker-facoltativo.md).
> ⚠️ NOT VERIFIED - eseguibile e pesi ONNX non presenti nell'ambiente locale al 2026-12-10 (@6c902d9): la misura hit@1/hit@5/MRR su `scripts/eval-rag.mjs` va eseguita con modello installato e repo indicizzato.
