//! Live exact-text search lane and RRF fusion over dirty/unindexed files and exact symbols.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use wiki_core::{content_has_forbidden_term, glob_match};

use crate::files::{list_files, FileSource};
use crate::repo::wiki_root;
use crate::store::{file_changed, is_test_path, Hit, Store};

const POOL: usize = 30;
const MERGE_GAP_LINES: u32 = 12;
const CTX_BEFORE: u32 = 5;
const CTX_AFTER: u32 = 10;
const MAX_WINDOW_LINES: u32 = 40;
const TEST_PENALTY: f64 = 0.5;
const RRF_K: f64 = 60.0;

/// Common language keywords skipped when another identifier is present in the query.
const SYNTAX_KEYWORDS: &[&str] = &[
    "fn", "pub", "let", "mut", "const", "static", "struct", "enum", "trait", "impl", "mod",
    "use", "type", "class", "interface", "function", "export", "import", "return", "async",
    "await", "def", "var", "val", "func", "self", "true", "false", "null", "none", "some",
];

#[derive(Debug, Clone, PartialEq)]
pub struct ExactHit {
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub text: String,
    pub score: f64,
}

#[derive(Debug, Default)]
struct ParsedQuery {
    phrases: Vec<String>,
    code_tokens: Vec<String>,
    all_tokens: Vec<String>,
}

impl ParsedQuery {
    fn has_exact_signal(&self) -> bool {
        !self.phrases.is_empty() || !self.code_tokens.is_empty()
    }

    fn has_any_signal(&self) -> bool {
        self.has_exact_signal() || !self.all_tokens.is_empty()
    }
}

fn trim_outer_punct(s: &str) -> &str {
    let s = s.trim_matches(|c: char| {
        matches!(c, '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '?' | '!' | '`')
    });
    // Strip a single trailing '.' or ':' (sentence punctuation), preserving '::'.
    let s = s.strip_suffix('.').unwrap_or(s);
    if !s.ends_with("::") {
        s.strip_suffix(':').unwrap_or(s)
    } else {
        s
    }
}

fn is_stopword(tok: &str) -> bool {
    let lower = tok.to_lowercase();
    Store::STOP.contains(&lower.as_str())
}

fn is_syntax_keyword(tok: &str) -> bool {
    let lower = tok.to_lowercase();
    SYNTAX_KEYWORDS.contains(&lower.as_str())
}

fn is_mixed_case(tok: &str) -> bool {
    tok.chars().any(|c| c.is_lowercase()) && tok.chars().any(|c| c.is_uppercase())
}

fn is_ident_str(tok: &str) -> bool {
    !tok.is_empty() && tok.chars().all(|c| c.is_alphanumeric() || c == '_')
}

fn push_unique(out: &mut Vec<String>, item: String) {
    if !item.is_empty() && !out.iter().any(|x| x == &item) {
        out.push(item);
    }
}

fn parse_query(query: &str) -> ParsedQuery {
    let mut parsed = ParsedQuery::default();
    let mut unquoted = String::with_capacity(query.len());
    let mut rest = query;
    while let Some(open) = rest.find('"') {
        unquoted.push_str(&rest[..open]);
        unquoted.push(' ');
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('"') {
            let phrase = &after_open[..close];
            if !phrase.trim().is_empty() {
                push_unique(&mut parsed.phrases, phrase.to_string());
            }
            rest = &after_open[close + 1..];
        } else {
            unquoted.push_str(after_open);
            rest = "";
            break;
        }
    }
    unquoted.push_str(rest);

    let raw_words: Vec<&str> = unquoted.split_whitespace().collect();
    let total_words = query.split_whitespace().count();

    let mut raw_candidates: Vec<String> = Vec::new();
    let mut sub_candidates: Vec<String> = Vec::new();
    for w in raw_words {
        let tok = trim_outer_punct(w);
        if tok.chars().count() < 2 || is_stopword(tok) {
            continue;
        }
        push_unique(&mut raw_candidates, tok.to_string());
        for sub in tok.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
            if sub.chars().count() >= 2 && !is_stopword(sub) {
                push_unique(&mut sub_candidates, sub.to_string());
            }
        }
    }

    let has_non_keyword_raw = raw_candidates.iter().any(|t| !is_syntax_keyword(t));
    for tok in &raw_candidates {
        if has_non_keyword_raw && is_syntax_keyword(tok) {
            continue;
        }
        let has_code_punct =
            tok.contains('_') || tok.contains("::") || tok.contains("->") || tok.contains('.');
        let exact_short_ident = total_words <= 4 && is_ident_str(tok);
        if has_code_punct || is_mixed_case(tok) || exact_short_ident {
            push_unique(&mut parsed.code_tokens, tok.clone());
        }
        push_unique(&mut parsed.all_tokens, tok.clone());
    }

    let has_non_keyword_sub = sub_candidates.iter().any(|t| !is_syntax_keyword(t));
    for sub in sub_candidates {
        if has_non_keyword_sub && is_syntax_keyword(&sub) {
            continue;
        }
        push_unique(&mut parsed.all_tokens, sub);
    }

    parsed
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn contains_at_boundary(haystack: &str, needle: &str) -> bool {
    let check_left = needle.chars().next().is_some_and(is_ident_char);
    let check_right = needle.chars().next_back().is_some_and(is_ident_char);
    for (idx, _) in haystack.match_indices(needle) {
        let left_ok = !check_left
            || haystack[..idx]
                .chars()
                .next_back()
                .is_none_or(|c| !is_ident_char(c));
        let right_ok = !check_right
            || haystack[idx + needle.len()..]
                .chars()
                .next()
                .is_none_or(|c| !is_ident_char(c));
        if left_ok && right_ok {
            return true;
        }
    }
    false
}

/// Returns the best match score for `tok` against `line` (`4.0` exact, `2.0` case-insensitive).
fn match_token(line: &str, line_lower: &str, tok: &str, allow_substring: bool) -> Option<f64> {
    if contains_at_boundary(line, tok) {
        return Some(4.0);
    }
    let tok_lower = tok.to_lowercase();
    if contains_at_boundary(line_lower, &tok_lower) {
        return Some(2.0);
    }
    if allow_substring && tok.chars().count() >= 4 {
        if line.contains(tok) {
            return Some(2.0);
        }
        if line_lower.contains(&tok_lower) {
            return Some(1.0);
        }
    }
    None
}

fn is_definition_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with("//") || trimmed.starts_with('*') || trimmed.starts_with('#') {
        return false;
    }
    const DEFS: [&str; 8] = [
        "fn ",
        "struct ",
        "enum ",
        "trait ",
        "class ",
        "interface ",
        "function ",
        "export ",
    ];
    DEFS.iter().any(|d| line.contains(d))
}

fn path_matches_token(rel_path: &str, tok: &str) -> Option<f64> {
    if !(tok.contains('.') || tok.contains('/') || tok.contains('_') || is_mixed_case(tok)) {
        return None;
    }
    let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    let stem = file_name.split('.').next().unwrap_or(file_name);
    if rel_path.ends_with(tok) || file_name == tok || stem == tok {
        return Some(4.0);
    }
    let lower_path = rel_path.to_lowercase();
    let lower_tok = tok.to_lowercase();
    let lower_file = file_name.to_lowercase();
    let lower_stem = stem.to_lowercase();
    if lower_path.ends_with(&lower_tok) || lower_file == lower_tok || lower_stem == lower_tok {
        return Some(2.0);
    }
    None
}

struct LineMatch {
    line_no: u32,
    term_scores: Vec<(String, f64)>,
    is_def: bool,
}

fn score_file(
    rel_path: &str,
    text: &str,
    parsed: &ParsedQuery,
    is_dirty: bool,
    wants_tests: bool,
) -> Vec<ExactHit> {
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return Vec::new();
    }
    let total_lines = lines.len() as u32;
    let tokens: &[String] = if is_dirty {
        &parsed.all_tokens
    } else {
        &parsed.code_tokens
    };

    let mut line_matches: Vec<LineMatch> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let line_no = idx as u32 + 1;
        let line_lower = line.to_lowercase();
        let mut term_scores: Vec<(String, f64)> = Vec::new();

        for phrase in &parsed.phrases {
            if line.contains(phrase.as_str()) {
                term_scores.push((format!("phrase:{phrase}"), 10.0));
            }
        }
        for tok in tokens {
            if let Some(s) = match_token(line, &line_lower, tok, is_dirty) {
                term_scores.push((format!("tok:{}", tok.to_lowercase()), s));
            }
        }

        if !term_scores.is_empty() {
            line_matches.push(LineMatch {
                line_no,
                term_scores,
                is_def: is_definition_line(line),
            });
        }
    }

    // If a code-like token names this file (e.g. `live_text.rs`), ensure line 1 is eligible.
    let mut path_terms: Vec<(String, f64)> = Vec::new();
    for tok in tokens {
        if let Some(s) = path_matches_token(rel_path, tok) {
            path_terms.push((format!("path:{}", tok.to_lowercase()), s));
        }
    }
    if !path_terms.is_empty() {
        if let Some(first) = line_matches.first_mut().filter(|m| m.line_no == 1) {
            first.term_scores.extend(path_terms);
        } else {
            line_matches.insert(
                0,
                LineMatch {
                    line_no: 1,
                    term_scores: path_terms,
                    is_def: is_definition_line(lines[0]),
                },
            );
        }
    }

    if line_matches.is_empty() {
        return Vec::new();
    }

    // Group matching lines within 12 lines of each other, keeping windows within 40 lines.
    let mut groups: Vec<Vec<&LineMatch>> = Vec::new();
    let mut current: Vec<&LineMatch> = Vec::new();
    for lm in &line_matches {
        if let Some(prev) = current.last() {
            let first_line = current[0].line_no;
            let gap_ok = lm.line_no.saturating_sub(prev.line_no) <= MERGE_GAP_LINES;
            let span_ok = lm.line_no.saturating_sub(first_line) < MAX_WINDOW_LINES;
            if gap_ok && span_ok {
                current.push(lm);
                continue;
            }
        }
        if !current.is_empty() {
            groups.push(current);
        }
        current = vec![lm];
    }
    if !current.is_empty() {
        groups.push(current);
    }

    let test_mult = if !wants_tests && is_test_path(rel_path) {
        TEST_PENALTY
    } else {
        1.0
    };

    groups
        .into_iter()
        .map(|group| {
            let cluster_start = group[0].line_no;
            let cluster_end = group.last().expect("non-empty group").line_no;
            let start_line = cluster_start.saturating_sub(CTX_BEFORE).max(1);
            let mut end_line = (cluster_end + CTX_AFTER).min(total_lines);
            if end_line.saturating_sub(start_line) + 1 > MAX_WINDOW_LINES {
                end_line = (start_line + MAX_WINDOW_LINES - 1).min(total_lines);
            }

            let mut best_by_term: HashMap<&str, f64> = HashMap::new();
            let mut has_def = false;
            for lm in &group {
                has_def |= lm.is_def;
                for (key, s) in &lm.term_scores {
                    let entry = best_by_term.entry(key.as_str()).or_insert(0.0);
                    if *s > *entry {
                        *entry = *s;
                    }
                }
            }

            let mut score: f64 = best_by_term.values().sum();
            if has_def {
                score += 3.0;
            }
            score += 0.1 * (group.len().saturating_sub(1).min(5) as f64);
            score *= test_mult;

            let snippet = lines[(start_line as usize - 1)..(end_line as usize)].join("\n");
            ExactHit {
                path: rel_path.to_string(),
                start_line,
                end_line,
                text: snippet,
                score,
            }
        })
        .collect()
}

/// Searches live repository files for exact phrases, code-like tokens, and dirty/unindexed edits.
pub fn live_exact_search(
    root: &Path,
    store: Option<&Store>,
    query: &str,
    k: usize,
    path_glob: Option<&str>,
    terms: Option<&str>,
) -> Result<Vec<ExactHit>, String> {
    if k == 0 {
        return Ok(Vec::new());
    }
    if terms.is_some_and(|t| content_has_forbidden_term(t, query)) {
        return Ok(Vec::new());
    }
    let parsed = parse_query(query);
    if !parsed.has_any_signal() {
        return Ok(Vec::new());
    }

    let entries = list_files(root, wiki_root(root).as_deref())?;
    let wants_tests = query.to_lowercase().contains("test");
    let has_exact_signal = parsed.has_exact_signal();

    let mut hits: Vec<ExactHit> = Vec::new();
    for entry in entries {
        if path_glob.is_some_and(|g| !glob_match(g, &entry.rel_path)) {
            continue;
        }
        if terms.is_some_and(|t| content_has_forbidden_term(t, &entry.rel_path)) {
            continue;
        }

        let is_dirty = match store {
            None => true,
            Some(s) => match s.file_record(&entry.rel_path)? {
                None => true,
                Some((size, mtime, _)) => file_changed(root, &entry.rel_path, size, mtime),
            },
        };
        if !is_dirty && !has_exact_signal {
            continue;
        }

        let Ok(text) = fs::read_to_string(root.join(&entry.rel_path)) else {
            continue;
        };
        if terms.is_some_and(|t| content_has_forbidden_term(t, &text)) {
            continue;
        }

        hits.extend(score_file(&entry.rel_path, &text, &parsed, is_dirty, wants_tests));
    }

    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.start_line.cmp(&b.start_line))
    });
    hits.truncate(k.min(POOL));
    Ok(hits)
}

/// Fuses live exact-text hits into indexed hybrid results using RRF, refreshing stale snippets.
pub fn fuse_live_hits(
    root: &Path,
    store: &Store,
    base_hits: Vec<Hit>,
    query: &str,
    k: usize,
    path_glob: Option<&str>,
    terms: Option<&str>,
) -> Result<Vec<Hit>, String> {
    if k == 0 {
        return Ok(Vec::new());
    }
    let exact_hits = live_exact_search(root, Some(store), query, 25, path_glob, terms)?;
    let mut hits: Vec<Hit> = base_hits
        .into_iter()
        .filter(|h| {
            !terms.is_some_and(|t| {
                content_has_forbidden_term(t, &h.path) || content_has_forbidden_term(t, &h.text)
            })
        })
        .collect();

    let mut stale_cache: HashMap<String, bool> = HashMap::new();
    for (idx, eh) in exact_hits.into_iter().enumerate() {
        let exact_rank = idx as u32 + 1;
        let rrf = 1.0 / (RRF_K + exact_rank as f64);
        let mut matched_existing = false;

        for h in &mut hits {
            if h.path == eh.path && eh.start_line <= h.end_line && eh.end_line >= h.start_line {
                matched_existing = true;
                if h.exact_rank.is_none() {
                    h.score += rrf;
                    h.exact_rank = Some(exact_rank);
                    let is_stale = if let Some(&cached) = stale_cache.get(&h.path) {
                        cached
                    } else {
                        let s = match store.file_record(&h.path)? {
                            Some((size, mtime, _)) => file_changed(root, &h.path, size, mtime),
                            None => true,
                        };
                        stale_cache.insert(h.path.clone(), s);
                        s
                    };
                    if is_stale {
                        h.text = eh.text.clone();
                        h.start_line = eh.start_line;
                        h.end_line = eh.end_line;
                    }
                }
            }
        }

        if !matched_existing {
            hits.push(Hit {
                path: eh.path,
                start_line: eh.start_line,
                end_line: eh.end_line,
                source: FileSource::Code,
                score: rrf,
                text: eh.text,
                chunk_id: 0,
                bm25_rank: None,
                vec_rank: None,
                exact_rank: Some(exact_rank),
                fused_rank: 0,
            });
        }
    }

    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.start_line.cmp(&b.start_line))
    });

    let mut seen_text = HashSet::new();
    let mut out = Vec::new();
    for mut h in hits {
        if !seen_text.insert(h.text.clone()) {
            continue;
        }
        h.fused_rank = out.len() as u32 + 1;
        out.push(h);
        if out.len() >= k {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::{chunk_file, extract_symbols};
    use std::process::Command;

    fn git(repo: &Path, args: &[&str]) {
        let out = Command::new("git").arg("-C").arg(repo).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}");
    }

    fn init_repo(repo: &Path) {
        git(repo, &["init", "-q"]);
        git(repo, &["config", "user.email", "t@example.com"]);
        git(repo, &["config", "user.name", "t"]);
    }

    #[test]
    fn live_exact_finds_dirty_unindexed_edits_and_quoted_literals() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        init_repo(root);

        fs::create_dir_all(root.join("src")).unwrap();
        let clean_src = "pub fn stable_indexed_fn() -> i32 {\n    42\n}\n";
        fs::write(root.join("src/clean.rs"), clean_src).unwrap();
        let test_src = "fn test_build_widget() {\n    build_widget();\n}\n";
        fs::write(root.join("src/widget_test.rs"), test_src).unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "init"]);

        let entries = list_files(root, None).unwrap();
        let store = Store::open_writer(&td.path().join("idx.sqlite"), 4, "m").unwrap();
        for entry in &entries {
            let text = fs::read_to_string(root.join(&entry.rel_path)).unwrap();
            let chunks = chunk_file(&entry.rel_path, &text, FileSource::Code);
            let syms = extract_symbols(&entry.rel_path, &text);
            let vecs = vec![vec![1.0, 0.0, 0.0, 0.0]; chunks.len()];
            store
                .replace_file_with_symbols(entry, "sha", &chunks, &vecs, &syms)
                .unwrap();
        }

        // 1. Add a brand-new unindexed file after indexing.
        let new_src = "pub fn brand_new_unindexed_handler() {\n    let msg = \"exact quoted magic\";\n}\n";
        fs::write(root.join("src/unindexed.rs"), new_src).unwrap();

        // 2. Modify an indexed file on disk (stale) with a new symbol.
        let dirty_src = "pub fn stable_indexed_fn() -> i32 {\n    42\n}\n\npub fn freshly_edited_symbol() -> bool {\n    true\n}\n";
        // Ensure mtime/size changes reliably.
        fs::write(root.join("src/clean.rs"), dirty_src).unwrap();

        // Natural-language multi-word query finds dirty/unindexed edits.
        let dirty_hits =
            live_exact_search(root, Some(&store), "where is the freshly edited symbol handled", 5, None, None)
                .unwrap();
        assert!(!dirty_hits.is_empty());
        assert_eq!(dirty_hits[0].path, "src/clean.rs");

        // Quoted literal phrase hits unindexed file with phrase score.
        let quoted_hits =
            live_exact_search(root, Some(&store), "\"exact quoted magic\"", 5, None, None).unwrap();
        assert_eq!(quoted_hits.len(), 1);
        assert_eq!(quoted_hits[0].path, "src/unindexed.rs");

        // Fuse live hits with store.search: unindexed file and stale disk snippet both surface.
        let base_hits = store
            .search(&[1.0, 0.0, 0.0, 0.0], "brand_new_unindexed_handler", FileSource::Code, 5, None)
            .unwrap();
        let fused = fuse_live_hits(
            root,
            &store,
            base_hits,
            "brand_new_unindexed_handler",
            5,
            None,
            None,
        )
        .unwrap();
        assert!(!fused.is_empty());
        assert_eq!(fused[0].path, "src/unindexed.rs");
        assert_eq!(fused[0].exact_rank, Some(1));
        assert_eq!(fused[0].fused_rank, 1);

        // Stale indexed file gets refreshed from disk when overlapped by exact hit.
        let stale_base = store
            .search(&[1.0, 0.0, 0.0, 0.0], "stable_indexed_fn", FileSource::Code, 5, None)
            .unwrap();
        assert!(!stale_base.is_empty());
        let refreshed = fuse_live_hits(
            root,
            &store,
            stale_base,
            "stable_indexed_fn",
            5,
            None,
            None,
        )
        .unwrap();
        let clean_hit = refreshed.iter().find(|h| h.path == "src/clean.rs").unwrap();
        assert!(clean_hit.text.contains("freshly_edited_symbol"), "{}", clean_hit.text);
        assert!(clean_hit.exact_rank.is_some());
    }

    #[test]
    fn live_exact_fail_closed_on_private_terms() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        init_repo(root);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/a.rs"), "pub fn secret_token_fn() {}\n").unwrap();
        fs::write(root.join("src/b.rs"), "pub fn normal_fn() {}\n").unwrap();

        let hits = live_exact_search(root, None, "secret_token_fn", 5, None, Some("secret_token"))
            .unwrap();
        assert!(hits.is_empty());

        let hits2 = live_exact_search(root, None, "normal_fn", 5, None, Some("secret_token")).unwrap();
        assert_eq!(hits2.len(), 1);
        assert_eq!(hits2[0].path, "src/b.rs");
    }

    #[test]
    fn live_exact_definition_outranks_test_and_caller() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        init_repo(root);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::write(
            root.join("src/caller.rs"),
            "fn call() {\n    buildWidget();\n    buildWidget();\n    buildWidget();\n}\n",
        )
        .unwrap();
        fs::write(
            root.join("tests/widget.test.rs"),
            "pub fn buildWidget() {}\n",
        )
        .unwrap();
        fs::write(
            root.join("src/def.rs"),
            "pub fn buildWidget() {\n    let x = 1;\n}\n",
        )
        .unwrap();

        let hits = live_exact_search(root, None, "buildWidget", 5, None, None).unwrap();
        assert_eq!(hits[0].path, "src/def.rs");
        assert_eq!(hits.last().unwrap().path, "tests/widget.test.rs");
    }
}
