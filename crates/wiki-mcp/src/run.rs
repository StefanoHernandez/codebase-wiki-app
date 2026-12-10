#[cfg(all(feature = "embed", feature = "download"))]
use std::fs;
#[cfg(all(feature = "embed", feature = "download"))]
use std::path::Path;
#[cfg(all(feature = "embed", feature = "download"))]
use std::time::Instant;

#[cfg(all(feature = "embed", feature = "download"))]
use rag_core::{
    chunk::{chunk_file_tokens, extract_symbols, filter_private_chunks, filter_private_symbols, terms_hash},
    embed::load_embedder,
    list_files, model_by_id, read_config, FileSource,
    head_sha, index_path, model_dir, repo_id, resolve_repo, wiki_root, Store,
};
#[cfg(all(feature = "embed", feature = "download"))]
use sha2::{Digest, Sha256};

#[cfg(all(feature = "embed", feature = "download"))]
fn sha_bytes(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

#[cfg(all(feature = "embed", feature = "download"))]
pub fn run_index(repo: Option<&Path>, json: bool) -> i32 {
    let err = |msg: &str| -> i32 {
        if json {
            println!("{}", serde_json::json!({"event":"error","message":msg}));
        } else {
            eprintln!("{msg}");
        }
        1
    };
    let root = match resolve_repo(repo) {
        Ok(r) => r,
        Err(e) => return err(&e),
    };
    let cfg = match read_config() {
        Ok(c) => c,
        Err(e) => return err(&e),
    };
    let spec = match model_by_id(&cfg.model) {
        Some(s) => s,
        None => return err("Unknown model"),
    };
    if !rag_core::models::is_installed(spec) {
        return err("No model installed: open Codebase Wiki → Search");
    }
    let wiki = wiki_root(&root);
    let wiki_dir = wiki.as_ref().map(|w| root.join(w));
    let terms = if let Some(ref wd) = wiki_dir {
        match wiki_core::read_private_terms(wd) {
            Ok(t) => t,
            Err(e) => return err(&e),
        }
    } else {
        None
    };
    let th = terms_hash(terms.as_deref());
    let id = repo_id(&root);
    let db_path = index_path(&id);
    let mut store = match Store::open_writer(&db_path, spec.dims, spec.id) {
        Ok(s) => s,
        Err(e) => return err(&e),
    };
    // New private terms: chunks indexed before may hold a term that is now forbidden. Start over.
    let stored = store.meta_get("terms_hash").ok().flatten();
    if stored.is_some_and(|h| h != th) {
        drop(store);
        if let Err(e) = rag_core::delete_index(&db_path) {
            return err(&e);
        }
        store = match Store::open_writer(&db_path, spec.dims, spec.id) {
            Ok(s) => s,
            Err(e) => return err(&e),
        };
    }
    if let Err(e) = store.meta_set("terms_hash", &th) {
        return err(&e);
    }
    // Lets a server started outside any repo (Claude Desktop chat) list and pick indexes.
    if let Err(e) = store.meta_set("repo_root", &root.display().to_string()) {
        return err(&e);
    }
    run_index_with_store(store, root, wiki, terms, spec, json)
}

#[cfg(all(feature = "embed", feature = "download"))]
#[allow(clippy::too_many_arguments)]
fn run_index_with_store(
    store: Store,
    root: std::path::PathBuf,
    wiki: Option<String>,
    terms: Option<String>,
    spec: &'static rag_core::ModelSpec,
    json: bool,
) -> i32 {
    let emit = |v: serde_json::Value| {
        if json {
            println!("{}", v);
        }
    };
    let err = |msg: &str| -> i32 {
        if json {
            println!("{}", serde_json::json!({"event":"error","message":msg}));
        } else {
            eprintln!("{msg}");
        }
        1
    };
    let start = Instant::now();
    let all = match list_files(&root, wiki.as_deref()) {
        Ok(f) => f,
        Err(e) => return err(&e),
    };
    let mut embedder = match load_embedder(spec, &model_dir(spec.id)) {
        Ok(e) => e,
        Err(e) => return err(&e),
    };
    let tok = match embedder.chunk_tokenizer() {
        Ok(t) => t,
        Err(e) => return err(&e),
    };
    let mut skipped_private = 0u32;
    let code_files = &all;
    emit(serde_json::json!({"event":"phase","phase":"code","total":code_files.len()}));
    let mut done_code = 0usize;
    for entry in code_files {
        if index_one(&store, &root, entry, &mut embedder, &tok, terms.as_deref(), &mut skipped_private).is_err() {
            return err("Code file indexing failed");
        }
        done_code += 1;
        emit(serde_json::json!({"event":"progress","phase":"code","done":done_code,"total":code_files.len()}));
    }
    let paths: Vec<String> = all.iter().map(|e| e.rel_path.clone()).collect();
    if store.remove_missing(&paths).is_err() {
        return err("remove_missing failed");
    }
    if let Some(h) = head_sha(&root) {
        let _ = store.meta_set("indexed_head", &h);
    }
    let (files, chunks) = store.counts().unwrap_or((0, 0));
    let ms = start.elapsed().as_millis();
    emit(serde_json::json!({"event":"done","files":files,"chunks":chunks,"skipped_private":skipped_private,"ms":ms}));
    0
}

#[cfg(all(feature = "embed", feature = "download"))]
fn index_one(
    store: &Store,
    root: &Path,
    entry: &rag_core::FileEntry,
    embedder: &mut rag_core::embed::Embedder,
    tok: &rag_core::tokenizers::Tokenizer,
    terms: Option<&str>,
    skipped_private: &mut u32,
) -> Result<(), String> {
    let path = root.join(&entry.rel_path);
    // Read once: the hash and the chunks come from the same bytes. A file that vanished since
    // `git ls-files` is skipped; remove_missing drops it on the next run.
    let Ok(bytes) = fs::read(&path) else { return Ok(()) };
    let sha = sha_bytes(&bytes);
    let same_source = store.file_source(&entry.rel_path)? == Some(entry.source);
    if let Some((size, mtime, old_sha)) = store.file_record(&entry.rel_path)?.filter(|_| same_source) {
        if size == entry.size && mtime == entry.mtime {
            return Ok(());
        }
        if old_sha == sha {
            return store.touch_file(&entry.rel_path, entry.size, entry.mtime);
        }
    }
    let Ok(text) = String::from_utf8(bytes) else { return Ok(()) };
    let chunks = chunk_file_tokens(&entry.rel_path, &text, entry.source, tok);
    let (chunks, sk) = filter_private_chunks(chunks, terms);
    *skipped_private += sk;
    let symbols = filter_private_symbols(
        extract_symbols(&entry.rel_path, &text),
        &chunks,
        terms,
    );
    let embed_texts: Vec<String> = chunks.iter().map(|c| c.embed_text.clone()).collect();
    let vectors = embedder.embed_passages(&embed_texts)?;
    store.replace_file_with_symbols(entry, &sha, &chunks, &vectors, &symbols)
}

#[cfg(all(feature = "embed", feature = "download"))]
pub fn run_search(repo: Option<&Path>, k: usize, glob: Option<&str>, query: &str, json: bool) -> i32 {
    match search_hits(repo, k, glob, query) {
        Ok((hits, reranked)) => {
            for (h, stale) in hits {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"path": h.path, "start_line": h.start_line, "end_line": h.end_line,
                            "source": h.source, "score": h.score, "snippet": h.text,
                            "bm25_rank": h.bm25_rank, "vec_rank": h.vec_rank, "exact_rank": h.exact_rank,
                            "fused_rank": h.fused_rank, "reranked": reranked, "stale": stale})
                    );
                } else {
                    println!("{}:{}-{} score={:.4}", h.path, h.start_line, h.end_line, h.score);
                    println!("{}", h.text.lines().take(5).collect::<Vec<_>>().join("\n"));
                    println!("---");
                }
            }
            0
        }
        Err(e) => {
            if json {
                println!("{}", serde_json::json!({"event":"error","message":e}));
            } else {
                eprintln!("{e}");
            }
            1
        }
    }
}

/// Hits with their `stale` flag (file changed since indexing), and whether the reranker ran.
#[cfg(all(feature = "embed", feature = "download"))]
fn search_hits(
    repo: Option<&Path>,
    k: usize,
    glob: Option<&str>,
    query: &str,
) -> Result<(Vec<(rag_core::Hit, bool)>, bool), String> {
    let root = resolve_repo(repo)?;
    let spec = active_spec()?;
    let store = Store::open_reader(&index_path(&repo_id(&root)), spec.dims, spec.id)?;
    // Same rule as `serve`: re-check the current private terms; unreadable terms → no results (fail-closed).
    let terms = match wiki_root(&root) {
        Some(w) => wiki_core::read_private_terms(&root.join(w))?,
        None => None,
    };
    let mut embedder = load_embedder(spec, &model_dir(spec.id))?;
    let qv = embedder.embed_query(query)?;
    let source = FileSource::Code;
    let mut reranker = rag_core::embed::load_installed_reranker().unwrap_or_else(|e| {
        eprintln!("reranker: {e}");
        None
    });
    let reranked = reranker.is_some();
    let k = k.clamp(1, 20);
    let pool = if reranked {
        rag_core::embed::RERANK_POOL.max(k)
    } else {
        k
    };
    let base_hits = store.search(&qv, query, source, pool, glob)?;
    let fused = rag_core::fuse_live_hits(&root, &store, base_hits, query, pool, glob, terms.as_deref())?;
    let hits = rag_core::embed::rerank_hits(reranker.as_mut(), query, fused, k)?;
    let mut out = Vec::new();
    for h in hits {
        if terms.as_deref().is_some_and(|t| {
            wiki_core::content_has_forbidden_term(t, &h.path)
                || wiki_core::content_has_forbidden_term(t, &h.text)
        }) {
            continue;
        }
        let stale = match store.file_record(&h.path)? {
            Some((size, mtime, _)) => rag_core::file_changed(&root, &h.path, size, mtime),
            None => true,
        };
        out.push((h, stale));
    }
    Ok((out, reranked))
}

#[cfg(all(feature = "embed", feature = "download"))]
fn active_spec() -> Result<&'static rag_core::ModelSpec, String> {
    let cfg = read_config().unwrap_or(rag_core::RagConfig { model: rag_core::default_model_id().to_string() });
    let spec = model_by_id(&cfg.model).ok_or_else(|| format!("Unknown model: {}", cfg.model))?;
    if !rag_core::models::is_installed(spec) {
        return Err("No model installed: open Codebase Wiki → Search".into());
    }
    Ok(spec)
}

/// `status --json`: never creates or rebuilds the index (reader only).
#[cfg(all(feature = "embed", feature = "download"))]
pub fn status_json(root: &Path) -> serde_json::Value {
    rag_core::status_json(root)
}

#[cfg(all(feature = "embed", feature = "download"))]
pub fn run_status(repo: Option<&Path>, _json: bool) -> i32 {
    match resolve_repo(repo) {
        Ok(root) => {
            println!("{}", status_json(&root));
            0
        }
        Err(e) => {
            println!("{}", serde_json::json!({"event":"error","message":e}));
            1
        }
    }
}
