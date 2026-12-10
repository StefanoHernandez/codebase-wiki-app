use std::fs;
use std::path::Path;
use std::process::Command;

use rag_core::activity::{self, ActivityLine, PRIVATE_QUERY};
use rag_core::chunk::{chunk_file, extract_symbols, filter_private_chunks, filter_private_symbols};
use rag_core::{fuse_live_hits, list_files, live_exact_search, repo_id, wiki_root, FileSource, Hit, Store};
use wiki_core::{content_has_forbidden_term, read_private_terms};

fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git").arg("-C").arg(repo).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?} failed");
}

fn mask_query(query: &str, terms: Option<&str>) -> String {
    match terms {
        None => query.to_string(),
        Some(t) if !content_has_forbidden_term(t, query) => query.to_string(),
        _ => PRIVATE_QUERY.to_string(),
    }
}

fn search_with_privacy(
    root: &Path,
    store: &Store,
    query: &str,
    terms: Option<&str>,
) -> Vec<Hit> {
    let qvec = vec![1.0f32, 0.0, 0.0, 0.0];
    let base = store
        .search(&qvec, query, FileSource::Code, 10, None)
        .unwrap();
    let fused = fuse_live_hits(root, store, base, query, 10, None, terms).unwrap();
    fused
        .into_iter()
        .filter(|h| {
            !terms.is_some_and(|t| {
                content_has_forbidden_term(t, &h.path) || content_has_forbidden_term(t, &h.text)
            })
        })
        .collect()
}

#[test]
fn private_terms_e2e_blocks_indexed_dirty_paths_and_activity_logs() {
    let repo_td = tempfile::tempdir().unwrap();
    let data_td = tempfile::tempdir().unwrap();
    let root = repo_td.path();

    git(root, &["init", "-q"]);
    git(root, &["config", "user.email", "test@example.com"]);
    git(root, &["config", "user.name", "Test"]);

    fs::create_dir_all(root.join("wiki")).unwrap();
    fs::write(root.join("wiki/SCHEMA.md"), "# Schema\n").unwrap();
    // Substring secret (`ProjectOmega`) and whole-word secret (`=VaultKey`).
    fs::write(root.join("wiki/.private-terms"), "ProjectOmega\n=VaultKey\n").unwrap();

    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/secret_ProjectOmega.rs"),
        "pub fn hidden_path_fn() -> &'static str {\n    \"ok\"\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("src/leaked.rs"),
        "pub fn leak_helper() {\n    let a = \"ProjectOmega\";\n    let b = \"VaultKey\";\n    println!(\"{a} {b}\");\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("src/clean.rs"),
        "pub fn public_helper() -> i32 {\n    let prefix_ok = \"VaultKeychain\";\n    let _ = prefix_ok;\n    42\n}\n",
    )
    .unwrap();

    git(
        root,
        &[
            "add",
            "wiki/SCHEMA.md",
            "src/secret_ProjectOmega.rs",
            "src/leaked.rs",
            "src/clean.rs",
        ],
    );
    git(root, &["commit", "-qm", "init"]);

    let wiki = wiki_root(root).expect("wiki root");
    let terms = read_private_terms(&root.join(&wiki)).unwrap();
    assert!(terms.is_some());

    let id = repo_id(root);
    let db_path = data_td.path().join("indexes").join(format!("{id}.sqlite"));
    let store = Store::open_writer(&db_path, 4, "test-model").unwrap();
    store
        .meta_set("repo_root", &root.display().to_string())
        .unwrap();

    let entries = list_files(root, Some(&wiki)).unwrap();
    for entry in &entries {
        let text = fs::read_to_string(root.join(&entry.rel_path)).unwrap();
        let chunks = chunk_file(&entry.rel_path, &text, entry.source);
        let (kept_chunks, _) = filter_private_chunks(chunks, terms.as_deref());
        let symbols = filter_private_symbols(
            extract_symbols(&entry.rel_path, &text),
            &kept_chunks,
            terms.as_deref(),
        );
        let vecs = vec![vec![1.0f32, 0.0, 0.0, 0.0]; kept_chunks.len()];
        store
            .replace_file_with_symbols(entry, "sha", &kept_chunks, &vecs, &symbols)
            .unwrap();
    }

    // Unindexed dirty file created after indexing, containing a private term.
    fs::write(
        root.join("src/dirty_secret.rs"),
        "pub fn dirty_leak_fn() {\n    let s = \"ProjectOmega\";\n    let _ = s;\n}\n",
    )
    .unwrap();

    let activity_dir = data_td.path().join("activity");
    let log_search = |query: &str, hits: &[Hit]| {
        let masked = mask_query(query, terms.as_deref());
        let is_priv = masked == PRIVATE_QUERY;
        let top = if is_priv {
            Vec::new()
        } else {
            hits.iter().map(|h| h.path.clone()).take(3).collect()
        };
        let line = ActivityLine {
            ts: activity::now_ms(),
            repo: Some(root.display().to_string()),
            agent: "e2e-test".into(),
            tool: "search_code".into(),
            query: Some(masked),
            top,
            ms: 1,
            error: None,
        };
        activity::append(&activity_dir, &id, &line).unwrap();
    };

    // (a) Searching for secrets returns 0 hits containing those terms (indexed, dirty, or path).
    for secret_q in ["ProjectOmega", "VaultKey", "hidden_path_fn", "leak_helper", "dirty_leak_fn"] {
        let exact = live_exact_search(root, Some(&store), secret_q, 10, None, terms.as_deref()).unwrap();
        assert!(
            exact.is_empty(),
            "expected 0 live exact hits for `{secret_q}`, got: {exact:?}"
        );
        let hits = search_with_privacy(root, &store, secret_q, terms.as_deref());
        let leaked: Vec<&Hit> = hits
            .iter()
            .filter(|h| {
                h.path.contains("secret_ProjectOmega")
                    || h.path.contains("leaked")
                    || h.path.contains("dirty_secret")
                    || content_has_forbidden_term(terms.as_deref().unwrap(), &h.path)
                    || content_has_forbidden_term(terms.as_deref().unwrap(), &h.text)
            })
            .collect();
        assert!(
            leaked.is_empty(),
            "expected 0 private hits for `{secret_q}`, got: {leaked:?}"
        );
        log_search(secret_q, &hits);
    }

    // (b) Searching for `public_helper` returns `src/clean.rs` at rank 1.
    let clean_hits = search_with_privacy(root, &store, "public_helper", terms.as_deref());
    assert!(!clean_hits.is_empty());
    assert_eq!(clean_hits[0].path, "src/clean.rs");
    log_search("public_helper", &clean_hits);

    // (c) Activity log masks secret queries and never writes secrets to disk.
    let log_file = activity_dir.join(format!("{id}.jsonl"));
    let raw_log = fs::read_to_string(&log_file).unwrap();
    assert!(!raw_log.contains("ProjectOmega"), "secret leaked in log:\n{raw_log}");
    assert!(!raw_log.contains("VaultKey"), "whole-word secret leaked in log:\n{raw_log}");

    let logged = activity::read_all(&activity_dir, 50);
    let masked_count = logged
        .iter()
        .filter(|l| l.query.as_deref() == Some(PRIVATE_QUERY))
        .count();
    assert_eq!(masked_count, 2, "expected ProjectOmega and VaultKey queries masked");
    assert!(logged
        .iter()
        .any(|l| l.query.as_deref() == Some("public_helper") && l.top == vec!["src/clean.rs"]));
}
