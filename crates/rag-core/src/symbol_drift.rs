//! Pure-Rust symbol drift detection: checks active wiki pages against their listed code
//! sources using tree-sitter AST definitions and whole-word source lookups.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use wiki_core::{
    content_has_forbidden_term, extract_frontmatter_sources_and_commit, glob_match,
    load_wiki_snapshot_opts, parse_core_map_role, parse_excluded_globs, read_private_terms,
    resolve_wiki_root,
};

use crate::chunk::extract_symbols;
use crate::files::{list_files, FileEntry};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SymbolDriftHit {
    pub wiki_page: String,
    pub line: u32,
    pub symbol: String,
    pub sources: Vec<String>,
    pub moved_to: Option<String>,
}

const DEFAULT_CORE_EXACT: &[(&str, &str)] = &[
    ("index", "index.md"),
    ("log", "log.md"),
    ("tracker", "project/work-tracker.md"),
    ("handoff", "agent/handoff.md"),
    ("troubleshooting", "troubleshooting.md"),
    ("glossary", "glossary.md"),
];

const DEFAULT_CORE_DIRS: &[(&str, &str)] = &[
    ("log-archive", "log/"),
    ("decisions", "project/decisions/"),
];

const STDLIB_AND_GLOBALS: &[&str] = &[
    "window",
    "document",
    "localStorage",
    "sessionStorage",
    "requestAnimationFrame",
    "cancelAnimationFrame",
    "setTimeout",
    "clearTimeout",
    "Promise",
    "Error",
    "RegExp",
    "TextEncoder",
    "HTMLElement",
    "React",
    "Suspense",
    "Fragment",
    "Option",
    "Result",
    "Vec",
    "String",
    "Path",
    "PathBuf",
    "Mutex",
    "OnceLock",
    "Arc",
    "BTreeMap",
    "HashMap",
    "HashSet",
    "Duration",
    "Instant",
    "Command",
    "SystemTime",
    "UNIX_EPOCH",
    "TempDir",
    "AppHandle",
    "State",
    "Manager",
    "Emitter",
    "node_modules",
];

const WIKI_FIXED_TOKENS: &[&str] = &[
    "format_version",
    "source_commit",
    "generated",
    "verified",
    "confidence",
    "sources",
    "status",
    "stale_verified",
    "machine_confirmed",
    "human_reviewed",
    "include_repo_files",
    "agent_entry_files",
];

const FILE_EXTENSIONS: &[&str] = &[
    "rs", "ts", "tsx", "js", "jsx", "mjs", "cjs", "py", "md", "mdx", "markdown", "json", "toml",
    "css", "scss", "yml", "yaml", "sh", "bash", "zsh", "sqlite", "db", "exe", "dmg", "deb", "rpm",
    "msi", "appimage", "lock", "txt", "csv", "tsv", "jsonl", "ndjson", "log", "html", "svg",
    "png", "jpg", "jpeg", "gif", "webp", "ico", "icns", "tar", "gz", "sig", "conf",
];

/// Checks active technical wiki pages against their listed code sources and reports cited
/// code symbols that no longer appear in those sources (with `moved_to` when defined elsewhere).
pub fn check_symbol_drift(repo_root: &Path) -> Result<Vec<SymbolDriftHit>, String> {
    let resolution = resolve_wiki_root(repo_root);
    let Some(wiki) = resolution.wiki_root else {
        return Ok(Vec::new());
    };

    // Privacy first: an unreadable .private-terms file fails closed.
    let terms = read_private_terms(&repo_root.join(&wiki))?;
    let snapshot = load_wiki_snapshot_opts(repo_root, &wiki, true)?;

    let schema_md = snapshot
        .pages
        .iter()
        .find(|p| p.wiki_rel_path == "SCHEMA.md")
        .map(|p| p.content.as_str())
        .unwrap_or("");

    let mut core_exact: Vec<String> = DEFAULT_CORE_EXACT
        .iter()
        .map(|(role, default)| parse_core_map_role(schema_md, role).unwrap_or_else(|| (*default).to_string()))
        .collect();
    core_exact.push("SCHEMA.md".to_string());

    let core_dirs: Vec<String> = DEFAULT_CORE_DIRS
        .iter()
        .map(|(role, default)| {
            parse_core_map_role(schema_md, role)
                .unwrap_or_else(|| (*default).to_string())
                .trim_end_matches('/')
                .to_string()
        })
        .filter(|d| !d.is_empty())
        .collect();

    let excluded_globs = parse_excluded_globs(schema_md);

    let code_entries = list_files(repo_root, Some(&wiki))?;
    let mut allowed_code: Vec<FileEntry> = Vec::with_capacity(code_entries.len());
    let mut repo_defs: HashMap<String, Vec<(String, u32)>> = HashMap::new();

    for entry in code_entries {
        if terms
            .as_deref()
            .is_some_and(|t| content_has_forbidden_term(t, &entry.rel_path))
        {
            continue;
        }
        let Ok(text) = fs::read_to_string(repo_root.join(&entry.rel_path)) else {
            continue;
        };
        if terms
            .as_deref()
            .is_some_and(|t| content_has_forbidden_term(t, &text))
        {
            continue;
        }
        for sym in extract_symbols(&entry.rel_path, &text) {
            repo_defs
                .entry(sym.name)
                .or_default()
                .push((entry.rel_path.clone(), sym.start_line));
        }
        allowed_code.push(entry);
    }

    let ignore_set = build_ignore_set(repo_root);
    let mut source_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut hits: Vec<SymbolDriftHit> = Vec::new();
    let wiki_prefix = wiki.trim_end_matches('/');

    for page in &snapshot.pages {
        if page.read_error.is_some() {
            continue;
        }
        if !is_active_technical_page(&page.wiki_rel_path, &core_exact, &core_dirs, &excluded_globs) {
            continue;
        }
        if terms.as_deref().is_some_and(|t| {
            content_has_forbidden_term(t, &page.wiki_rel_path)
                || content_has_forbidden_term(t, &page.content)
        }) {
            continue;
        }

        let (_, raw_sources) = extract_frontmatter_sources_and_commit(&page.content);
        let code_sources = resolve_code_sources(&raw_sources, wiki_prefix, &allowed_code);
        if code_sources.is_empty() {
            continue;
        }

        let mut loaded_texts: Vec<&str> = Vec::new();
        for src in &code_sources {
            if !source_cache.contains_key(src) {
                let text = fs::read_to_string(repo_root.join(src))
                    .ok()
                    .filter(|txt| !terms.as_deref().is_some_and(|t| content_has_forbidden_term(t, txt)));
                source_cache.insert(src.clone(), text);
            }
        }
        for src in &code_sources {
            if let Some(Some(txt)) = source_cache.get(src) {
                loaded_texts.push(txt.as_str());
            }
        }
        if loaded_texts.is_empty() {
            continue;
        }

        let mut seen_symbols: HashSet<String> = HashSet::new();
        for (line_num, span) in scan_wiki_backtick_spans(&page.content) {
            let Some(sym) = normalize_candidate(&span, &ignore_set) else {
                continue;
            };
            if seen_symbols.contains(&sym) {
                continue;
            }
            if loaded_texts.iter().any(|txt| contains_whole_ident(txt, &sym)) {
                continue;
            }

            let moved_to = repo_defs
                .get(&sym)
                .and_then(|defs| defs.first())
                .map(|(p, l)| format!("{p}:{l}"));

            if let Some(t) = terms.as_deref() {
                if content_has_forbidden_term(t, &sym)
                    || moved_to.as_deref().is_some_and(|m| content_has_forbidden_term(t, m))
                    || code_sources.iter().any(|s| content_has_forbidden_term(t, s))
                {
                    continue;
                }
            }

            seen_symbols.insert(sym.clone());
            hits.push(SymbolDriftHit {
                wiki_page: page.wiki_rel_path.clone(),
                line: line_num,
                symbol: sym,
                sources: code_sources.clone(),
                moved_to,
            });
        }
    }

    Ok(hits)
}

fn is_active_technical_page(
    rel_path: &str,
    core_exact: &[String],
    core_dirs: &[String],
    excluded_globs: &[String],
) -> bool {
    if core_exact.iter().any(|p| p == rel_path) {
        return false;
    }
    if core_dirs
        .iter()
        .any(|dir| rel_path == dir || rel_path.starts_with(&format!("{dir}/")))
    {
        return false;
    }
    if excluded_globs.iter().any(|g| glob_match(g, rel_path)) {
        return false;
    }
    true
}

fn resolve_code_sources(
    raw_sources: &[String],
    wiki_prefix: &str,
    code_entries: &[FileEntry],
) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for raw in raw_sources {
        let cleaned = raw
            .trim()
            .trim_start_matches("./")
            .trim_start_matches('/')
            .replace('\\', "/");
        let norm = cleaned.trim_end_matches('/');
        if norm.is_empty() {
            continue;
        }
        let lower = norm.to_lowercase();
        if lower.ends_with(".md") || lower.ends_with(".mdx") || lower.ends_with(".markdown") {
            continue;
        }
        if norm == wiki_prefix || norm.starts_with(&format!("{wiki_prefix}/")) {
            continue;
        }

        let dir_prefix = format!("{norm}/");
        let is_glob = norm.contains('*') || norm.contains('?') || norm.contains('[');
        for entry in code_entries {
            let matched = entry.rel_path == norm
                || entry.rel_path.starts_with(&dir_prefix)
                || (is_glob && glob_match(norm, &entry.rel_path));
            if matched && seen.insert(entry.rel_path.clone()) {
                out.push(entry.rel_path.clone());
            }
        }
    }

    out
}

fn add_dep_variants(set: &mut HashSet<String>, raw: &str) {
    let name = raw.trim();
    if name.is_empty() {
        return;
    }
    set.insert(name.to_string());
    set.insert(name.replace('-', "_"));
    set.insert(name.replace('_', "-"));
    if let Some((_, rest)) = name.split_once('/') {
        let rest = rest.trim();
        if !rest.is_empty() {
            set.insert(rest.to_string());
            set.insert(rest.replace('-', "_"));
            set.insert(rest.replace('_', "-"));
        }
    }
}

fn collect_cargo_deps(path: &Path, set: &mut HashSet<String>) {
    let Ok(text) = fs::read_to_string(path) else {
        return;
    };
    let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
        return;
    };

    if let Some(pkg) = doc.get("package").and_then(|v| v.as_table_like()) {
        if let Some(name) = pkg.get("name").and_then(|v| v.as_str()) {
            add_dep_variants(set, name);
        }
    }

    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(tbl) = doc.get(section).and_then(|v| v.as_table_like()) {
            for (k, _) in tbl.iter() {
                add_dep_variants(set, k);
            }
        }
    }

    if let Some(ws) = doc.get("workspace").and_then(|v| v.as_table_like()) {
        if let Some(tbl) = ws.get("dependencies").and_then(|v| v.as_table_like()) {
            for (k, _) in tbl.iter() {
                add_dep_variants(set, k);
            }
        }
    }

    if let Some(targets) = doc.get("target").and_then(|v| v.as_table_like()) {
        for (_, target_item) in targets.iter() {
            if let Some(target_tbl) = target_item.as_table_like() {
                for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                    if let Some(tbl) = target_tbl.get(section).and_then(|v| v.as_table_like()) {
                        for (k, _) in tbl.iter() {
                            add_dep_variants(set, k);
                        }
                    }
                }
            }
        }
    }
}

fn collect_package_json_deps(path: &Path, set: &mut HashSet<String>) {
    let Ok(text) = fs::read_to_string(path) else {
        return;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
        return;
    };
    if let Some(name) = val.get("name").and_then(|v| v.as_str()) {
        add_dep_variants(set, name);
    }
    for key in [
        "dependencies",
        "devDependencies",
        "peerDependencies",
        "optionalDependencies",
    ] {
        if let Some(obj) = val.get(key).and_then(|v| v.as_object()) {
            for dep in obj.keys() {
                add_dep_variants(set, dep);
            }
        }
    }
}

fn build_ignore_set(repo_root: &Path) -> HashSet<String> {
    let mut set = HashSet::new();
    for s in STDLIB_AND_GLOBALS {
        set.insert((*s).to_string());
    }
    for s in WIKI_FIXED_TOKENS {
        set.insert((*s).to_string());
    }

    let mut cargo_paths: Vec<PathBuf> = vec![repo_root.join("Cargo.toml")];
    if let Ok(entries) = fs::read_dir(repo_root.join("crates")) {
        for entry in entries.flatten() {
            let candidate = entry.path().join("Cargo.toml");
            if candidate.is_file() {
                cargo_paths.push(candidate);
            }
        }
    }
    let tauri_cargo = repo_root.join("src-tauri/Cargo.toml");
    if tauri_cargo.is_file() {
        cargo_paths.push(tauri_cargo);
    }
    for path in cargo_paths {
        collect_cargo_deps(&path, &mut set);
    }

    collect_package_json_deps(&repo_root.join("package.json"), &mut set);
    set
}

/// Scans markdown body (after frontmatter, outside fenced code blocks and HTML comments)
/// for inline single-backtick spans `` `...` ``, returning `(1_based_line, span_text)`.
fn scan_wiki_backtick_spans(markdown: &str) -> Vec<(u32, String)> {
    let normalized = markdown.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();

    let body_start = if lines.first().is_some_and(|l| l.trim() == "---") {
        lines[1..]
            .iter()
            .position(|l| l.trim() == "---")
            .map(|idx| idx + 2)
            .unwrap_or(0)
    } else {
        0
    };

    let mut out = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    let mut in_html_comment = false;

    for (idx, line) in lines.iter().enumerate().skip(body_start) {
        let trimmed_start = line.trim_start();
        let leading_spaces = line.len() - trimmed_start.len();
        if let Some((fch, flen)) = fence {
            if leading_spaces <= 3 {
                let first = trimmed_start.chars().next();
                if first == Some(fch) {
                    let count = trimmed_start.chars().take_while(|c| *c == fch).count();
                    if count >= flen && trimmed_start[count..].trim().is_empty() {
                        fence = None;
                    }
                }
            }
            continue;
        }

        if !in_html_comment && leading_spaces <= 3 {
            let first = trimmed_start.chars().next();
            if first == Some('`') || first == Some('~') {
                let fch = first.unwrap();
                let count = trimmed_start.chars().take_while(|c| *c == fch).count();
                let rest = &trimmed_start[count..];
                if count >= 3 && !(fch == '`' && rest.contains('`')) {
                    fence = Some((fch, count));
                    continue;
                }
            }
        }

        let cleaned = strip_html_comments(line, &mut in_html_comment);
        if cleaned.is_empty() {
            continue;
        }
        let line_num = (idx + 1) as u32;
        for span in extract_single_backtick_spans(&cleaned) {
            out.push((line_num, span));
        }
    }

    out
}

fn strip_html_comments(line: &str, in_comment: &mut bool) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;

    while !rest.is_empty() {
        if *in_comment {
            if let Some(end) = rest.find("-->") {
                *in_comment = false;
                rest = &rest[end + 3..];
            } else {
                break;
            }
        } else if let Some(start) = rest.find("<!--") {
            out.push_str(&rest[..start]);
            *in_comment = true;
            rest = &rest[start + 4..];
        } else {
            out.push_str(rest);
            break;
        }
    }

    out
}

fn extract_single_backtick_spans(line: &str) -> Vec<String> {
    let bytes = line.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] != b'`' {
            i += 1;
            continue;
        }
        let mut open_len = 0;
        while i + open_len < bytes.len() && bytes[i + open_len] == b'`' {
            open_len += 1;
        }
        let content_start = i + open_len;
        let mut j = content_start;
        let mut closed = false;
        while j < bytes.len() {
            if bytes[j] == b'`' {
                let mut close_len = 0;
                while j + close_len < bytes.len() && bytes[j + close_len] == b'`' {
                    close_len += 1;
                }
                if close_len == open_len {
                    if open_len == 1 {
                        spans.push(line[content_start..j].to_string());
                    }
                    i = j + close_len;
                    closed = true;
                    break;
                }
                j += close_len;
            } else {
                j += 1;
            }
        }
        if !closed {
            i = content_start;
        }
    }

    spans
}

fn strip_trailing_call_parens(s: &str) -> (&str, bool) {
    if !s.ends_with(')') {
        return (s, false);
    }
    let Some(open_idx) = s.find('(') else {
        return (s, false);
    };
    if open_idx == 0 {
        return (s, false);
    }
    let mut depth = 0usize;
    for (offset, ch) in s[open_idx..].char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let at_end = open_idx + offset + 1 == s.len();
                    if at_end {
                        return (s[..open_idx].trim_end(), true);
                    }
                    return (s, false);
                }
            }
            _ => {}
        }
    }
    (s, false)
}

fn has_file_extension(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    FILE_EXTENSIONS.iter().any(|ext| {
        lower.ends_with(&format!(".{ext}")) || lower.contains(&format!(".{ext}."))
    })
}

fn has_bad_char(s: &str) -> bool {
    s.chars().any(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '/' | '\\'
                    | '*'
                    | '='
                    | '<'
                    | '>'
                    | '{'
                    | '}'
                    | '['
                    | ']'
                    | ';'
                    | '"'
                    | '\''
                    | '$'
                    | '@'
                    | '#'
                    | '?'
                    | '!'
                    | '%'
                    | '+'
                    | ','
            )
    })
}

fn normalize_candidate(raw: &str, ignore_set: &HashSet<String>) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let (base, is_call) = strip_trailing_call_parens(trimmed);
    if base.is_empty() || has_bad_char(base) {
        return None;
    }
    if base.starts_with('-')
        || base.starts_with('.')
        || base.chars().next().is_some_and(|c| c.is_ascii_digit())
    {
        return None;
    }
    if has_file_extension(base) {
        return None;
    }

    let mut sym = base;
    if sym.contains(':') {
        if !sym.contains("::") {
            return None;
        }
        let segments: Vec<&str> = sym.split("::").collect();
        if segments.len() < 2 || segments.iter().any(|seg| seg.is_empty() || seg.contains(':')) {
            return None;
        }
        let last = *segments.last()?;
        if last.len() < 3 {
            return None;
        }
        sym = last;
    }

    if sym.contains('.') {
        let segments: Vec<&str> = sym.split('.').collect();
        if segments.len() < 2 || segments.iter().any(|seg| seg.is_empty()) {
            return None;
        }
        let last = *segments.last()?;
        if last.len() < 3 {
            return None;
        }
        sym = last;
    }

    if sym.is_empty()
        || sym.starts_with('-')
        || sym.chars().next().is_some_and(|c| c.is_ascii_digit())
        || !sym.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }

    if ignore_set.contains(sym) {
        return None;
    }

    let has_underscore_ident = sym.contains('_') && sym.len() >= 4;
    let has_mixed_case_ident = sym.len() >= 4
        && sym.chars().any(|c| c.is_ascii_lowercase())
        && sym.chars().any(|c| c.is_ascii_uppercase());

    if !(is_call || has_underscore_ident || has_mixed_case_ident) {
        return None;
    }

    Some(sym.to_string())
}

fn contains_whole_ident(haystack: &str, ident: &str) -> bool {
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(found) = haystack[start..].find(ident) {
        let at = start + found;
        let end = at + ident.len();
        let left_ok = at == 0 || !is_word(bytes[at - 1]);
        let right_ok = end == bytes.len() || !is_word(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        start = at + haystack[at..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(repo: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {:?} failed", args);
    }

    fn init_git_repo(repo: &Path) {
        git(repo, &["init", "-q"]);
        git(repo, &["config", "user.email", "t@example.com"]);
        git(repo, &["config", "user.name", "t"]);
    }

    #[test]
    fn renamed_and_moved_symbols_are_detected() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        init_git_repo(root);

        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/a.rs"),
            "pub fn current_parse_fn() {}\npub struct StoreConfig;\n",
        )
        .unwrap();
        fs::write(root.join("src/b.rs"), "pub fn moved_helper() {}\n").unwrap();

        fs::create_dir_all(root.join("wiki/modules")).unwrap();
        fs::write(
            root.join("wiki/SCHEMA.md"),
            "## Core map\n<!-- wiki:core-map -->\n| Role | Path |\n| --- | --- |\n| index | `index.md` |\n",
        )
        .unwrap();
        fs::write(
            root.join("wiki/modules/core.md"),
            "---\ntitle: Core\nsources:\n  - src/a.rs\n---\n# Core\n\nUses `current_parse_fn()`, `old_parse_fn()`, `StoreConfig`, and `moved_helper()`.\n",
        )
        .unwrap();

        git(root, &["add", "src/a.rs", "src/b.rs", "wiki/SCHEMA.md", "wiki/modules/core.md"]);
        git(root, &["commit", "-qm", "init"]);

        let hits = check_symbol_drift(root).unwrap();
        assert_eq!(hits.len(), 2, "hits: {hits:?}");

        assert_eq!(hits[0].wiki_page, "modules/core.md");
        assert_eq!(hits[0].line, 8);
        assert_eq!(hits[0].symbol, "old_parse_fn");
        assert_eq!(hits[0].sources, vec!["src/a.rs"]);
        assert_eq!(hits[0].moved_to, None);

        assert_eq!(hits[1].wiki_page, "modules/core.md");
        assert_eq!(hits[1].line, 8);
        assert_eq!(hits[1].symbol, "moved_helper");
        assert_eq!(hits[1].sources, vec!["src/a.rs"]);
        assert_eq!(hits[1].moved_to.as_deref(), Some("src/b.rs:1"));
    }

    #[test]
    fn core_map_and_excluded_pages_are_skipped() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        init_git_repo(root);

        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/a.rs"), "pub fn real_fn() {}\n").unwrap();

        fs::create_dir_all(root.join("wiki/project/decisions")).unwrap();
        fs::create_dir_all(root.join("wiki/agent")).unwrap();
        fs::create_dir_all(root.join("wiki/log")).unwrap();
        fs::create_dir_all(root.join("wiki/notes")).unwrap();

        fs::write(
            root.join("wiki/SCHEMA.md"),
            "## Core map\n<!-- wiki:core-map -->\n| Role | Path |\n| --- | --- |\n| index | `index.md` |\n| log | `log.md` |\n| log-archive | `log/` |\n| tracker | `project/work-tracker.md` |\n| decisions | `project/decisions/` |\n| handoff | `agent/handoff.md` |\n| troubleshooting | `troubleshooting.md` |\n| glossary | `glossary.md` |\n\n## Excluded paths\n<!-- wiki:excluded-paths -->\n- `notes/**`\n",
        )
        .unwrap();

        let page_with_missing = "---\ntitle: P\nsources:\n  - src/a.rs\n---\n\nCalls `missing_sym()`.\n";
        for rel in [
            "wiki/index.md",
            "wiki/log.md",
            "wiki/log/old.md",
            "wiki/project/work-tracker.md",
            "wiki/project/decisions/0001.md",
            "wiki/agent/handoff.md",
            "wiki/troubleshooting.md",
            "wiki/glossary.md",
            "wiki/notes/draft.md",
        ] {
            fs::write(root.join(rel), page_with_missing).unwrap();
        }

        git(root, &["add", "src/a.rs", "wiki"]);
        git(root, &["commit", "-qm", "init"]);

        let hits = check_symbol_drift(root).unwrap();
        assert!(hits.is_empty(), "expected 0 hits on skipped pages, got: {hits:?}");
    }

    #[test]
    fn filters_flags_paths_prose_deps_comments_fences_and_private_terms() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        init_git_repo(root);

        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/a.rs"), "pub fn valid_fn() {}\n").unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[dependencies]\nserde_json = \"1.0\"\n",
        )
        .unwrap();
        fs::write(
            root.join("package.json"),
            "{\"dependencies\":{\"@tauri-apps/api\":\"2.0.0\"}}\n",
        )
        .unwrap();

        fs::create_dir_all(root.join("wiki/modules")).unwrap();
        fs::write(root.join("wiki/SCHEMA.md"), "# Schema\n").unwrap();
        fs::write(root.join("wiki/.private-terms"), "secret_sym\n").unwrap();
        fs::write(
            root.join("wiki/modules/app.md"),
            concat!(
                "---\n",
                "title: App\n",
                "sources:\n",
                "  - src/a.rs\n",
                "---\n",
                "# App\n\n",
                "Flags `--json`, paths `src/api.ts`, prose `word`, `CLI`, deps `serde_json`, `api`,\n",
                "globals `HashMap`, `AppHandle`, fixed `source_commit`, `stale_verified`,\n",
                "and private `secret_sym()`.\n\n",
                "```rust\n",
                "`fenced_missing_fn()`\n",
                "```\n\n",
                "<!-- `comment_missing_fn()` -->\n",
                "<!--\n",
                "`multiline_comment_missing()`\n",
                "-->\n",
            ),
        )
        .unwrap();

        git(
            root,
            &["add", "src/a.rs", "Cargo.toml", "package.json", "wiki/SCHEMA.md", "wiki/modules/app.md"],
        );
        git(root, &["commit", "-qm", "init"]);

        let hits = check_symbol_drift(root).unwrap();
        assert!(hits.is_empty(), "expected 0 hits, got: {hits:?}");
    }

    #[test]
    fn real_repo_wiki_symbol_drift_smoke() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let hits = check_symbol_drift(repo_root).unwrap();
        assert!(
            !hits.iter().any(|h| h.symbol == "node_modules"),
            "node_modules should be ignored: {hits:?}"
        );
        assert!(hits.is_empty(), "unexpected symbol drift in repo wiki: {hits:?}");
    }
}
