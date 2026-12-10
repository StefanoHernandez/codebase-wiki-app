use text_splitter::{
    Characters, ChunkCapacity, ChunkConfig, ChunkSizer, CodeSplitter, MarkdownSplitter, TextSplitter,
};

use crate::files::FileSource;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub start_line: u32,
    pub end_line: u32,
    pub text: String,
    /// `header\nbody`: what gets embedded and what BM25 indexes.
    pub embed_text: String,
    pub symbols: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeSymbol {
    pub name: String,
    pub kind: String,
    pub start_line: u32,
    pub end_line: u32,
}

/// Chunk sizes in the sizer's unit: model tokens in production, characters in `chunk_file`.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub min: usize,
    pub max: usize,
    /// Pieces smaller than this (a lone signature, a closing brace) merge into a neighbour.
    pub tiny: usize,
}

/// Budget for a 512-token embedding model: body ≤ 360 + a merged tiny piece ≤ 32, header
/// ≤ ~70 (path + 80-char breadcrumb), prefix and special tokens ~10.
pub const TOKEN_LIMITS: Limits = Limits { min: 96, max: 360, tiny: 32 };
const CHAR_LIMITS: Limits = Limits { min: 800, max: 1800, tiny: 80 };
const CRUMB_MAX_CHARS: usize = 80;
const CRUMB_SEP: &str = " › ";

fn line_range(text: &str, start_byte: usize, end_byte: usize) -> (u32, u32) {
    let prefix = &text[..start_byte.min(text.len())];
    let slice = &text[start_byte.min(text.len())..end_byte.min(text.len())];
    let start = prefix.matches('\n').count() as u32 + 1;
    let end = start + slice.trim_end().matches('\n').count() as u32;
    (start, end)
}

fn code_language(ext: &str) -> Option<tree_sitter::Language> {
    match ext {
        "rs" => Some(tree_sitter_rust::LANGUAGE.into()),
        "ts" => Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
        "tsx" => Some(tree_sitter_typescript::LANGUAGE_TSX.into()),
        "js" | "jsx" | "mjs" | "cjs" => Some(tree_sitter_javascript::LANGUAGE.into()),
        "py" => Some(tree_sitter_python::LANGUAGE.into()),
        "go" => Some(tree_sitter_go::LANGUAGE.into()),
        "java" => Some(tree_sitter_java::LANGUAGE.into()),
        "c" => Some(tree_sitter_c::LANGUAGE.into()),
        // `.h` is parsed as C++: a superset for headers, and most headers in mixed repos are C++.
        "h" | "hh" | "hpp" | "hxx" | "cc" | "cpp" | "cxx" => Some(tree_sitter_cpp::LANGUAGE.into()),
        "cs" => Some(tree_sitter_c_sharp::LANGUAGE.into()),
        "kt" | "kts" => Some(tree_sitter_kotlin_ng::LANGUAGE.into()),
        "swift" => Some(tree_sitter_swift::LANGUAGE.into()),
        "php" => Some(tree_sitter_php::LANGUAGE_PHP.into()),
        "rb" => Some(tree_sitter_ruby::LANGUAGE.into()),
        "sh" | "bash" | "zsh" => Some(tree_sitter_bash::LANGUAGE.into()),
        "scala" | "sc" => Some(tree_sitter_scala::LANGUAGE.into()),
        "lua" => Some(tree_sitter_lua::LANGUAGE.into()),
        _ => None,
    }
}

/// Headings in force at byte `at`: `Decisioni › 0003 › Motivazione`. Fenced code is skipped.
fn markdown_breadcrumb(text: &str, at: usize) -> Vec<String> {
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut fenced = false;
    let mut pos = 0;
    for line in text.split_inclusive('\n') {
        if pos > at {
            break;
        }
        pos += line.len();
        let t = line.trim();
        if t.starts_with("```") || t.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        let level = t.bytes().take_while(|b| *b == b'#').count();
        if fenced || level == 0 || level > 6 || t.as_bytes().get(level) != Some(&b' ') {
            continue;
        }
        stack.retain(|(l, _)| *l < level);
        stack.push((level, t[level..].trim().to_string()));
    }
    stack.into_iter().map(|(_, title)| title).collect()
}

fn symbol_name(node: tree_sitter::Node, src: &str) -> Option<String> {
    const KINDS: [&str; 16] = [
        "function", "method", "class", "impl", "trait", "struct", "enum", "interface", "mod_item", "type_spec",
        "type_alias_declaration", "type_item", "namespace", "module", "object", "constructor",
    ];
    let kind = node.kind();
    // Calls and references (`function_call`, `struct foo x;`) are not definitions.
    if kind.contains("call") || !KINDS.iter().any(|k| kind.contains(k)) {
        return None;
    }
    if kind.ends_with("_specifier") && node.child_by_field_name("body").is_none() {
        return None;
    }
    let name = node
        .child_by_field_name("name")
        .or_else(|| (kind == "impl_item").then(|| node.child_by_field_name("type")).flatten())
        .or_else(|| innermost_declarator(node))?;
    let s = src.get(name.byte_range())?;
    Some(s.chars().take(40).collect())
}

fn short_symbol_kind(kind: &str) -> &'static str {
    if kind.contains("function") || kind.contains("method") || kind.contains("constructor") {
        "fn"
    } else if kind.contains("struct") {
        "struct"
    } else if kind.contains("enum") {
        "enum"
    } else if kind.contains("trait") {
        "trait"
    } else if kind.contains("class") {
        "class"
    } else if kind.contains("interface") {
        "interface"
    } else if kind.contains("type") {
        "type"
    } else if kind.contains("impl") {
        "impl"
    } else if kind == "mod_item" || kind.contains("module") || kind.contains("namespace") {
        "mod"
    } else {
        "def"
    }
}

fn const_symbol_name(node: tree_sitter::Node, src: &str) -> Option<String> {
    let kind = node.kind();
    if matches!(kind, "const_item" | "static_item") {
        if !node
            .parent()
            .is_some_and(|p| matches!(p.kind(), "source_file" | "declaration_list"))
        {
            return None;
        }
        let name = node.child_by_field_name("name")?;
        let s = src.get(name.byte_range())?;
        return (s.chars().count() >= 3).then(|| s.chars().take(40).collect());
    }
    if kind == "variable_declarator" {
        let exported = node.parent().is_some_and(|p| {
            matches!(p.kind(), "lexical_declaration" | "variable_declaration")
                && p.parent().is_some_and(|gp| gp.kind() == "export_statement")
        });
        if !exported {
            return None;
        }
        let name = node.child_by_field_name("name")?;
        if name.kind() != "identifier" {
            return None;
        }
        let s = src.get(name.byte_range())?;
        return (s.chars().count() >= 3).then(|| s.chars().take(40).collect());
    }
    None
}

fn walk_symbols(node: tree_sitter::Node, text: &str, out: &mut Vec<CodeSymbol>) {
    if let Some(name) = symbol_name(node, text) {
        let (start_line, end_line) = line_range(text, node.start_byte(), node.end_byte());
        out.push(CodeSymbol {
            name,
            kind: short_symbol_kind(node.kind()).to_string(),
            start_line,
            end_line,
        });
    } else if let Some(name) = const_symbol_name(node, text) {
        let (start_line, end_line) = line_range(text, node.start_byte(), node.end_byte());
        out.push(CodeSymbol {
            name,
            kind: "const".to_string(),
            start_line,
            end_line,
        });
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk_symbols(child, text, out);
    }
}

pub fn extract_symbols(rel_path: &str, text: &str) -> Vec<CodeSymbol> {
    let ext = rel_path.rsplit('.').next().unwrap_or("");
    let Some(lang) = code_language(ext) else {
        return Vec::new();
    };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&lang).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(text, None) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    walk_symbols(tree.root_node(), text, &mut out);
    out
}

pub fn split_subwords(s: &str) -> String {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for piece in s.split(|c: char| !c.is_alphanumeric()) {
        if piece.is_empty() {
            continue;
        }
        let chars: Vec<char> = piece.chars().collect();
        let mut start = 0usize;
        for i in 1..chars.len() {
            let prev = chars[i - 1];
            let curr = chars[i];
            let next = chars.get(i + 1).copied();
            let camel = !prev.is_uppercase() && curr.is_uppercase();
            let acronym = prev.is_uppercase() && curr.is_uppercase() && next.is_some_and(|n| n.is_lowercase());
            if camel || acronym {
                let tok: String = chars[start..i].iter().collect::<String>().to_lowercase();
                if tok.chars().count() >= 2 && seen.insert(tok.clone()) {
                    out.push(tok);
                }
                start = i;
            }
        }
        let tok: String = chars[start..].iter().collect::<String>().to_lowercase();
        if tok.chars().count() >= 2 && seen.insert(tok.clone()) {
            out.push(tok);
        }
    }
    out.join(" ")
}

/// C/C++ `function_definition` has no `name`: it sits at the end of the declarator chain
/// (`*foo(int)` → `foo`, `Store::open` stays qualified).
fn innermost_declarator(node: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    let mut d = node.child_by_field_name("declarator")?;
    while let Some(inner) = d.child_by_field_name("declarator") {
        d = inner;
    }
    Some(d)
}

/// The widest node starting where `n` starts (`line_comment`, not its `///` marker token).
fn widest_at_start(mut n: tree_sitter::Node<'_>) -> tree_sitter::Node<'_> {
    while let Some(p) = n.parent().filter(|p| p.start_byte() == n.start_byte() && p.parent().is_some()) {
        n = p;
    }
    n
}

/// Symbols enclosing the chunk's first code byte, outermost first: `Store › search`.
/// Leading doc comments, attributes and decorators are skipped: they sit outside the item.
fn code_symbols(tree: &tree_sitter::Tree, src: &str, mut at: usize, end: usize) -> Vec<String> {
    let mut found = tree.root_node().descendant_for_byte_range(at, at);
    while let Some(n) = found.map(widest_at_start) {
        let k = n.kind();
        let leading = k.contains("comment") || k == "attribute_item" || k == "decorator";
        if !leading || n.end_byte() >= end {
            break;
        }
        at = n.end_byte() + src[n.end_byte()..end].len() - src[n.end_byte()..end].trim_start().len();
        found = tree.root_node().descendant_for_byte_range(at, at);
    }
    let Some(mut node) = found else {
        return Vec::new();
    };
    let mut names = Vec::new();
    loop {
        if let Some(n) = symbol_name(node, src) {
            names.push(n);
        }
        match node.parent() {
            Some(p) => node = p,
            None => break,
        }
    }
    names.reverse();
    names
}

/// `path` or `path › a › b`; the breadcrumb keeps its innermost parts within CRUMB_MAX_CHARS.
fn header(rel_path: &str, crumb: &[String]) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let mut len = 0;
    for p in crumb.iter().rev() {
        if len + p.chars().count() > CRUMB_MAX_CHARS && !parts.is_empty() {
            break;
        }
        len += p.chars().count() + CRUMB_SEP.len();
        parts.push(p);
    }
    parts.reverse();
    if parts.is_empty() {
        rel_path.to_string()
    } else {
        format!("{rel_path}{CRUMB_SEP}{}", parts.join(CRUMB_SEP))
    }
}

/// Character-sized chunks (no model at hand: tests, tools without the `embed` feature).
pub fn chunk_file(rel_path: &str, text: &str, source: FileSource) -> Vec<Chunk> {
    chunk_file_with(rel_path, text, source, &Characters, CHAR_LIMITS)
}

/// Chunks sized with the embedding model's tokenizer, so no chunk is cut at the model's limit.
#[cfg(feature = "embed")]
pub fn chunk_file_tokens(rel_path: &str, text: &str, source: FileSource, tok: &tokenizers::Tokenizer) -> Vec<Chunk> {
    chunk_file_with(rel_path, text, source, tok, TOKEN_LIMITS)
}

/// Structure-aware split (tree-sitter for code, headings for Markdown), tiny pieces merged into
/// a neighbour, and a `path › symbols` or `path › headings` header for embedding and BM25.
pub fn chunk_file_with<S: ChunkSizer>(rel_path: &str, text: &str, source: FileSource, sizer: &S, limits: Limits) -> Vec<Chunk> {
    let ext = rel_path.rsplit('.').next().unwrap_or("");
    let markdown = source == FileSource::Wiki || ext == "md";
    let lang = if markdown { None } else { code_language(ext) };
    let config = || ChunkConfig::new(ChunkCapacity::from(limits.min..=limits.max)).with_sizer(sizer);

    let pieces: Vec<(usize, &str)> = if markdown {
        MarkdownSplitter::new(config()).chunk_indices(text).collect()
    } else if let Some(splitter) = lang.clone().and_then(|l| CodeSplitter::new(l, config()).ok()) {
        splitter.chunk_indices(text).collect()
    } else {
        TextSplitter::new(config()).chunk_indices(text).collect()
    };
    // Spans run to the next piece's start, so the whitespace between pieces is kept.
    let mut spans: Vec<(usize, usize)> = pieces.iter().map(|(s, p)| (*s, s + p.len())).collect();
    for i in 0..spans.len().saturating_sub(1) {
        spans[i].1 = spans[i + 1].0;
    }

    let mut merged: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < spans.len() {
        let (s, e) = spans[i];
        let tiny = sizer.size(text[s..e].trim()) < limits.tiny;
        if tiny && i + 1 < spans.len() {
            spans[i + 1].0 = s;
        } else if tiny && !merged.is_empty() {
            merged.last_mut().expect("non-empty").1 = e;
        } else {
            merged.push((s, e));
        }
        i += 1;
    }

    let tree = lang.and_then(|l| {
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&l).ok()?;
        parser.parse(text, None)
    });
    let file_symbols = tree
        .as_ref()
        .map(|t| {
            let mut out = Vec::new();
            walk_symbols(t.root_node(), text, &mut out);
            out
        })
        .unwrap_or_default();
    merged
        .into_iter()
        .filter(|(s, e)| !text[*s..*e].trim().is_empty())
        .map(|(start, end)| {
            let body = &text[start..end];
            let (start_line, end_line) = line_range(text, start, end);
            let (crumb, symbols) = if markdown {
                (markdown_breadcrumb(text, start), Vec::new())
            } else if let Some(tree) = &tree {
                let syms_at = code_symbols(tree, text, start + (body.len() - body.trim_start().len()), end);
                let mut chunk_syms = Vec::new();
                for s in &syms_at {
                    if !chunk_syms.contains(s) {
                        chunk_syms.push(s.clone());
                    }
                }
                for sym in &file_symbols {
                    if sym.start_line >= start_line && sym.start_line <= end_line && !chunk_syms.contains(&sym.name) {
                        chunk_syms.push(sym.name.clone());
                    }
                }
                (syms_at, chunk_syms)
            } else {
                (Vec::new(), Vec::new())
            };
            let body = body.trim_end();
            Chunk {
                start_line,
                end_line,
                text: body.to_string(),
                embed_text: format!("{}\n{body}", header(rel_path, &crumb)),
                symbols,
            }
        })
        .collect()
}

pub fn filter_private_chunks(
    chunks: Vec<Chunk>,
    terms: Option<&str>,
) -> (Vec<Chunk>, u32) {
    let Some(terms) = terms else {
        return (chunks, 0);
    };
    let mut kept = Vec::new();
    let mut skipped = 0u32;
    for c in chunks {
        if wiki_core::content_has_forbidden_term(terms, &c.text)
            || wiki_core::content_has_forbidden_term(terms, &c.embed_text)
            || c.symbols.iter().any(|s| wiki_core::content_has_forbidden_term(terms, s))
        {
            skipped += 1;
        } else {
            kept.push(c);
        }
    }
    (kept, skipped)
}

pub fn filter_private_symbols(
    symbols: Vec<CodeSymbol>,
    kept_chunks: &[Chunk],
    terms: Option<&str>,
) -> Vec<CodeSymbol> {
    symbols
        .into_iter()
        .filter(|sym| {
            let overlaps = kept_chunks
                .iter()
                .any(|c| sym.start_line <= c.end_line && sym.end_line >= c.start_line);
            let forbidden = terms.is_some_and(|t| wiki_core::content_has_forbidden_term(t, &sym.name));
            overlaps && !forbidden
        })
        .collect()
}

pub fn terms_hash(terms: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    let bytes = terms.unwrap_or("");
    let mut h = Sha256::new();
    // Matcher version: `=term` became a whole word in 0.7.7, so the same file needs a rebuild.
    h.update(b"terms-v2\0");
    h.update(bytes.as_bytes());
    format!("{:x}", h.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terms_hash_changes_with_the_matcher() {
        // 0.7.7 gave `=term` lines a new meaning: an index built with the same file must rebuild.
        use sha2::{Digest, Sha256};
        let old = format!("{:x}", Sha256::digest(b"=acme"));
        assert_ne!(terms_hash(Some("=acme")), old);
    }

  #[test]
    fn rust_two_functions_two_chunks() {
        let src = format!("fn a() {{\n{}\n}}\n\nfn b() {{\n{}\n}}\n", "x".repeat(900), "y".repeat(900));
        let chunks = chunk_file("x.rs", &src, FileSource::Code);
        assert!(chunks.len() >= 2);
        assert_eq!(chunks[0].start_line, 1);
    }

    #[test]
    fn markdown_splits_on_headings() {
        let md = format!("# One\n\n{}\n\n## Two\n\n{}\n", "a".repeat(900), "b".repeat(900));
        let chunks = chunk_file("w.md", &md, FileSource::Wiki);
        assert!(chunks.len() >= 2);
    }

    #[test]
    fn markdown_header_carries_heading_path() {
        let md = format!("# Decisioni\n\n## 0003 Runtime\n\n### Motivazione\n\n{}\n", "parola ".repeat(300));
        let chunks = chunk_file("docs/adr.md", &md, FileSource::Wiki);
        let last = chunks.last().unwrap();
        assert!(
            last.embed_text.starts_with("docs/adr.md › Decisioni › 0003 Runtime › Motivazione\n"),
            "{}",
            last.embed_text.lines().next().unwrap()
        );
    }

    #[test]
    fn python_header_names_enclosing_symbols_and_tiny_signature_merges() {
        let body: String = (0..60).map(|i| format!("        x{i} = compute({i}, 'a long enough argument')\n")).collect();
        let src = format!("class Pilot:\n    def run(self):\n{body}");
        let chunks = chunk_file("bench/pilot.py", &src, FileSource::Code);
        assert!(chunks.iter().all(|c| c.text.trim().lines().count() > 1), "no one-line chunk");
        assert!(chunks.iter().any(|c| c.embed_text.starts_with("bench/pilot.py › Pilot › run\n")));
        assert_eq!(chunks[0].start_line, 1);
        assert_eq!(chunks.last().unwrap().end_line, 62);
    }

    #[test]
    fn rust_doc_comment_does_not_hide_the_method_name() {
        let body: String = (0..40).map(|i| format!("        let v{i} = self.load({i});\n")).collect();
        let src = format!("struct Store;\n\nimpl Store {{\n    /// Opens the index.\n    #[inline]\n    pub fn open_writer(&self) {{\n{body}    }}\n}}\n");
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&code_language("rs").unwrap()).unwrap();
        let tree = parser.parse(&src, None).unwrap();
        let at = src.find("/// Opens").unwrap();
        assert_eq!(code_symbols(&tree, &src, at, src.len()), ["Store", "open_writer"]);
    }

    #[test]
    fn enclosing_symbols_in_common_languages() {
        // (extension, source, marker inside the innermost symbol, expected breadcrumb)
        let cases: [(&str, &str, &str, &[&str]); 13] = [
            ("java", "package a;\nclass Store {\n  void open() {\n    int MARK = 1;\n  }\n}\n", "MARK", &["Store", "open"]),
            ("c", "static int *open_db(int n) {\n  int MARK = n;\n  return 0;\n}\n", "MARK", &["open_db"]),
            ("cpp", "namespace rag {\nclass Store {\n  void open() {\n    int MARK = 1;\n  }\n};\n}\n", "MARK", &["rag", "Store", "open"]),
            ("cpp", "void Store::open() {\n  int MARK = 1;\n}\n", "MARK", &["Store::open"]),
            ("cs", "namespace Rag {\n  class Store {\n    void Open() {\n      var MARK = 1;\n    }\n  }\n}\n", "MARK", &["Rag", "Store", "Open"]),
            ("kt", "class Store {\n  fun open() {\n    val MARK = 1\n  }\n}\n", "MARK", &["Store", "open"]),
            ("swift", "class Store {\n  func open() {\n    let MARK = 1\n  }\n}\n", "MARK", &["Store", "open"]),
            ("php", "<?php\nclass Store {\n  function open() {\n    $MARK = 1;\n  }\n}\n", "$MARK", &["Store", "open"]),
            ("rb", "module Rag\n  class Store\n    def open\n      MARK = 1\n    end\n  end\nend\n", "MARK", &["Rag", "Store", "open"]),
            ("sh", "open_db() {\n  MARK=1\n}\n", "MARK", &["open_db"]),
            ("scala", "object Rag {\n  class Store {\n    def open(): Unit = {\n      val MARK = 1\n    }\n  }\n}\n", "MARK", &["Rag", "Store", "open"]),
            ("lua", "local function open_db()\n  local MARK = 1\nend\n", "MARK", &["open_db"]),
            ("lua", "function open_db()\n  print(MARK)\nend\n", "MARK", &["open_db"]),
        ];
        for (ext, src, mark, want) in cases {
            let mut parser = tree_sitter::Parser::new();
            parser.set_language(&code_language(ext).unwrap()).unwrap();
            let tree = parser.parse(src, None).unwrap();
            let at = src.find(mark).unwrap();
            assert_eq!(code_symbols(&tree, src, at, src.len()), want, "{ext}: {src}");
        }
    }

    #[test]
    fn spans_cover_the_whole_file_without_gaps() {
        let src = format!("fn a() {{\n{}\n}}\n\nfn b() {{\n{}\n}}\n", "x".repeat(900), "y".repeat(900));
        let chunks = chunk_file("x.rs", &src, FileSource::Code);
        for w in chunks.windows(2) {
            assert!(w[1].start_line <= w[0].end_line + 2, "{:?} then {:?}", (w[0].start_line, w[0].end_line), (w[1].start_line, w[1].end_line));
        }
    }

    #[test]
    #[cfg(unix)]
    fn unreadable_private_terms_symlink() {
        let td = tempfile::tempdir().unwrap();
        let wiki = td.path().join("wiki");
        std::fs::create_dir_all(&wiki).unwrap();
        let target = td.path().join("secret.txt");
        std::fs::write(&target, "x").unwrap();
        std::os::unix::fs::symlink(&target, wiki.join(".private-terms")).unwrap();
        assert!(wiki_core::read_private_terms(&wiki).is_err());
    }

    #[test]
    fn private_term_chunk_dropped() {
        let chunks = chunk_file("a.rs", "fn secret() {}", FileSource::Code);
        let (kept, skipped) = filter_private_chunks(chunks, Some("secret"));
        assert_eq!(skipped, 1);
        assert!(kept.is_empty());
    }

    #[test]
    fn split_subwords_splits_camel_acronym_and_snake() {
        assert_eq!(split_subwords("parseSchemaMarkdown"), "parse schema markdown");
        assert_eq!(split_subwords("HTMLParser"), "html parser");
        assert_eq!(split_subwords("load_wiki_snapshot"), "load wiki snapshot");
        assert_eq!(split_subwords("a_b_tr"), "tr");
        assert_eq!(split_subwords("parseSchema parse_schema"), "parse schema");
    }

    #[test]
    fn extract_symbols_collects_defs_and_exported_consts() {
        let rs = "pub const TOKEN_LIMITS: usize = 360;\nstatic GLOBAL_CFG: i32 = 1;\npub fn tr(it: &str, en: &str) -> &str {\n    let local_const_like = 1;\n    it\n}\nstruct Store;\n";
        let syms = extract_symbols("src/lang.rs", rs);
        let pairs: Vec<(&str, &str)> = syms.iter().map(|s| (s.name.as_str(), s.kind.as_str())).collect();
        assert!(pairs.contains(&("TOKEN_LIMITS", "const")), "{pairs:?}");
        assert!(pairs.contains(&("GLOBAL_CFG", "const")), "{pairs:?}");
        assert!(pairs.contains(&("tr", "fn")), "{pairs:?}");
        assert!(pairs.contains(&("Store", "struct")), "{pairs:?}");

        let ts = "export const Salute = () => 1;\nconst hidden = 2;\nexport function buildGraph(n: number) { return n; }\nexport interface GraphNode { id: string; }\n";
        let ts_syms = extract_symbols("src/lib/graph-builder.ts", ts);
        let ts_pairs: Vec<(&str, &str)> = ts_syms.iter().map(|s| (s.name.as_str(), s.kind.as_str())).collect();
        assert!(ts_pairs.contains(&("Salute", "const")), "{ts_pairs:?}");
        assert!(!ts_pairs.iter().any(|(n, _)| *n == "hidden"), "{ts_pairs:?}");
        assert!(ts_pairs.contains(&("buildGraph", "fn")), "{ts_pairs:?}");
        assert!(ts_pairs.contains(&("GraphNode", "interface")), "{ts_pairs:?}");
    }

    #[test]
    fn chunk_symbols_populated_for_code_and_empty_for_markdown() {
        let src = "pub fn alpha() {}\npub fn beta() {}\n";
        let chunks = chunk_file("src/lib.rs", src, FileSource::Code);
        assert!(!chunks.is_empty());
        assert!(chunks[0].symbols.contains(&"alpha".to_string()));
        assert!(chunks[0].symbols.contains(&"beta".to_string()));

        let md = "# Heading\n\nSome markdown prose.\n";
        let md_chunks = chunk_file("wiki/page.md", md, FileSource::Wiki);
        assert!(md_chunks.iter().all(|c| c.symbols.is_empty()));
    }
}
