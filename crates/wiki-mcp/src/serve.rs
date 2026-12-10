use std::path::PathBuf;

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use rmcp::{
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock as Content, Implementation, ServerCapabilities, ServerConfig},
    schemars, service::RequestContext, tool, tool_handler, tool_router, ErrorData as McpError, RoleServer,
    ServerHandler, ServiceExt,
};
use rag_core::activity::{self, ActivityLine, PRIVATE_QUERY};
use rag_core::{
    data_dir, embed::{load_embedder, load_installed_reranker, rerank_hits, RERANK_POOL}, file_changed, fuse_live_hits,
    head_sha, index_path, indexed_repos, model_by_id, model_dir, read_config, repo_id, resolve_repo, wiki_root,
    FileSource, Store,
};
use wiki_core::{content_has_forbidden_term, read_private_terms};

const INSTRUCTIONS: &str = "Local search over this repository's source code. Use `search_code` for *where/how* questions (where is X defined, how does Y work, what calls Z) before grepping; then read or grep the lines it points to. Write the query in English, even when the user writes in another language, and add the file, function or type names you expect (e.g. `graph builder wiki pages source files buildGraph`): code is in English and names weigh most. It does not cover the wiki or other docs: for status, decisions, risks, handoff and *why*, read the Codebase Wiki starting from its index page (Core map). Results marked `stale: true` changed after indexing: re-read those lines from disk before relying on them. Use `check_symbol_drift` to check active wiki pages against their listed code sources and find cited code symbols that no longer exist or moved elsewhere. Outside a repository (e.g. a desktop chat), call `list_repos` and pass `repo` to the other tools.";

/// The repo the server was started in, if any. A server started outside a repo (Claude Desktop
/// chat, Cowork) has none and every tool takes `repo` instead.
static REPO: OnceLock<PathBuf> = OnceLock::new();
/// The embedder of the active model, loaded at the first search. Reloaded when the person picks
/// another model in the app while this server runs.
static EMBEDDER: Mutex<Option<(&'static str, rag_core::embed::Embedder)>> = Mutex::new(None);
/// The optional reranker, loaded at the first search after its model is installed.
static RERANKER: Mutex<Option<rag_core::embed::Reranker>> = Mutex::new(None);
/// Time of the last search. The models (1–2 GB once ONNX Runtime has run) are dropped after
/// IDLE without searches, so an open agent session does not hold that memory all day.
static LAST_SEARCH: Mutex<Option<Instant>> = Mutex::new(None);
const IDLE: Duration = Duration::from_secs(5 * 60);

#[derive(Clone)]
pub struct WikiMcp;

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct SearchParams {
    /// What to look for, in English: a short description plus the file, function or type names you expect.
    query: String,
    /// Number of results (default 8, max 20).
    #[serde(default = "default_k_code")]
    k: usize,
    /// Optional fnmatch glob on the repo-relative path, e.g. `crates/*` or `*.tsx`.
    path_glob: Option<String>,
    /// Repository to search: its absolute path or its folder name from `list_repos`.
    /// Omit when the session is already inside a repository.
    repo: Option<String>,
}

fn default_k_code() -> usize {
    8
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct RepoParams {
    /// Repository: its absolute path or its folder name from `list_repos`. Omit inside a repository.
    repo: Option<String>,
}

fn active_spec() -> Result<&'static rag_core::ModelSpec, String> {
    let cfg = read_config().map_err(|e| e.to_string())?;
    let spec = model_by_id(&cfg.model).ok_or_else(|| format!("Unknown model: {}", cfg.model))?;
    if !rag_core::models::is_installed(spec) {
        return Err("No model installed: open Codebase Wiki → Search".into());
    }
    Ok(spec)
}

impl WikiMcp {
    pub fn new() -> Self {
        Self
    }

    fn search_inner(&self, repo: Option<&str>, query: &str, k: usize, path_glob: Option<&str>) -> Result<String, String> {
        if let Ok(mut t) = LAST_SEARCH.lock() {
            *t = Some(Instant::now());
        }
        let root = &pick_repo(repo)?;
        let spec = active_spec()?;
        let store = Store::open_reader(&index_path(&repo_id(root)), spec.dims, spec.id)?;
        // Privacy first: an unreadable terms file means no results at all (fail-closed).
        let terms = match wiki_root(root) {
            Some(w) => read_private_terms(&root.join(w))?,
            None => None,
        };
        let qv = {
            let mut guard = EMBEDDER.lock().map_err(|e| e.to_string())?;
            if guard.as_ref().map(|(id, _)| *id) != Some(spec.id) {
                *guard = Some((spec.id, load_embedder(spec, &model_dir(spec.id))?));
            }
            guard.as_mut().map(|(_, e)| e.embed_query(query)).ok_or("embedder")??
        };
        let source = FileSource::Code;
        let k = k.clamp(1, 20);
        let hits = {
            let mut rr = RERANKER.lock().map_err(|e| e.to_string())?;
            if rr.is_none() {
                // A broken reranker must not break search: fall back to the RRF order.
                *rr = load_installed_reranker().unwrap_or_else(|e| {
                    eprintln!("reranker: {e}");
                    None
                });
            }
            let pool = if rr.is_some() { RERANK_POOL.max(k) } else { k };
            let base_hits = store.search(&qv, query, source, pool, path_glob)?;
            let fused = fuse_live_hits(root, &store, base_hits, query, pool, path_glob, terms.as_deref())?;
            rerank_hits(rr.as_mut(), query, fused, k)?
        };
        let mut lines = vec![status_header(root, &store)?];
        for h in hits {
            if terms.as_deref().is_some_and(|tc| hit_is_private(tc, &h.path, &h.text)) {
                continue;
            }
            let stale = match store.file_record(&h.path)? {
                Some((size, mtime, _)) => file_changed(root, &h.path, size, mtime),
                None => true,
            };
            let snippet = h.text.lines().take(40).collect::<Vec<_>>().join("\n");
            lines.push(
                serde_json::json!({
                    "path": h.path, "start_line": h.start_line, "end_line": h.end_line,
                    "source": h.source, "score": (h.score * 10000.0).round() / 10000.0,
                    "exact_rank": h.exact_rank, "stale": stale, "snippet": snippet,
                })
                .to_string(),
            );
        }
        if lines.len() == 1 {
            lines.push("No results.".into());
        }
        Ok(lines.join("\n"))
    }
}

fn repo_names() -> String {
    let repos = indexed_repos(&data_dir().join("indexes"));
    if repos.is_empty() {
        return "no indexed projects: open Codebase Wiki → Search → Index".into();
    }
    repos.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ")
}

/// `repo` as an absolute path or an indexed folder name; otherwise the repo the server started in.
fn pick_repo(repo: Option<&str>) -> Result<PathBuf, String> {
    let wanted = repo.map(str::trim).filter(|r| !r.is_empty());
    let Some(wanted) = wanted else {
        return REPO
            .get()
            .cloned()
            .ok_or_else(|| format!("No repo in this session: pass `repo`. Indexed projects: {}", repo_names()));
    };
    let path = std::path::Path::new(wanted);
    if path.is_absolute() {
        return resolve_repo(Some(path));
    }
    let matches: Vec<_> = indexed_repos(&data_dir().join("indexes"))
        .into_iter()
        .filter(|r| r.name.eq_ignore_ascii_case(wanted))
        .collect();
    match matches.as_slice() {
        [one] => Ok(one.root.clone()),
        [] => Err(format!("No indexed project is named {wanted:?}. Indexed projects: {}", repo_names())),
        many => Err(format!(
            "Several projects are named {wanted:?}: pass the absolute path ({})",
            many.iter().map(|r| r.root.display().to_string()).collect::<Vec<_>>().join(", ")
        )),
    }
}

fn short_sha(s: &str) -> String {
    s.chars().take(7).collect()
}

fn status_header(root: &std::path::Path, store: &Store) -> Result<String, String> {
    let ih = store.meta_get("indexed_head")?.unwrap_or_default();
    let head = head_sha(root).unwrap_or_default();
    let changed = store.count_changed(root)?;
    Ok(format!(
        "index @{} · HEAD @{} · {changed} files changed since index",
        short_sha(&ih),
        short_sha(&head)
    ))
}

fn tool_result(r: Result<String, String>) -> Result<CallToolResult, McpError> {
    Ok(match r {
        Ok(text) => CallToolResult::success(vec![Content::text(text)]),
        Err(e) => CallToolResult::error(vec![Content::text(e)]),
    })
}

/// A hit is private when its text or its file path holds a private term: the path reaches the
/// agent and the activity log too.
fn hit_is_private(terms: &str, path: &str, text: &str) -> bool {
    content_has_forbidden_term(terms, path) || content_has_forbidden_term(terms, text)
}

/// First three distinct `path` values of the JSON hit lines in a `search_code` result.
fn top_paths(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines().skip(1) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if let Some(p) = v.get("path").and_then(|p| p.as_str()) {
            if !out.iter().any(|o| o == p) {
                out.push(p.to_string());
            }
        }
        if out.len() == 3 {
            break;
        }
    }
    out
}

/// The query as it goes into the log: masked when it holds a private term or when the terms
/// file cannot be read (fail-closed).
fn logged_query(q: &str, terms: Result<Option<String>, String>) -> String {
    match terms {
        Ok(None) => q.to_string(),
        Ok(Some(t)) if !content_has_forbidden_term(&t, q) => q.to_string(),
        _ => PRIVATE_QUERY.to_string(),
    }
}

fn agent_name(ctx: &RequestContext<RoleServer>) -> String {
    ctx.peer
        .peer_info()
        .map(|i| i.client_info.name.clone())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

/// Records one tool call. Never fails: a log that cannot be written is skipped.
/// Error text for the global log: a repo that could not be resolved is not echoed, since the
/// requested name may contain a private term and `_global` has no wiki to check it against.
const UNRESOLVED_REPO: &str = "repository not resolved";

fn logged_error(repo: Option<&std::path::Path>, result: &Result<String, String>) -> Option<String> {
    let err = result.as_ref().err()?;
    Some(if repo.is_some() { err.clone() } else { UNRESOLVED_REPO.into() })
}

fn log_call(agent: String, tool: &str, repo: Option<&std::path::Path>, query: Option<&str>, started: Instant, result: &Result<String, String>) {
    let query = query.map(|q| {
        let terms = match repo.and_then(|r| wiki_root(r).map(|w| r.join(w))) {
            Some(wiki) => read_private_terms(&wiki),
            None => Ok(None),
        };
        logged_query(q, terms)
    });
    let private = query.as_deref() == Some(PRIVATE_QUERY);
    let top = match result {
        Ok(text) if tool == "search_code" && !private => top_paths(text),
        _ => Vec::new(),
    };
    let line = ActivityLine {
        ts: activity::now_ms(),
        repo: repo.map(|r| r.display().to_string()),
        agent,
        tool: tool.into(),
        query,
        top,
        ms: started.elapsed().as_millis() as u64,
        error: logged_error(repo, result),
    };
    let stem = repo.map(repo_id).unwrap_or_else(|| "_global".into());
    let _ = activity::append(&rag_core::paths::activity_dir(), &stem, &line);
}

#[tool_router]
impl WikiMcp {
    #[tool(description = "Search this repository's source code (hybrid keyword + semantic). Use it for where/how questions before grepping; write the query in English with likely identifiers. Returns a header line, then one JSON object per hit: path, start_line, end_line, score, stale, snippet.")]
    fn search_code(&self, Parameters(p): Parameters<SearchParams>, ctx: RequestContext<RoleServer>) -> Result<CallToolResult, McpError> {
        let started = Instant::now();
        let r = self.search_inner(p.repo.as_deref(), &p.query, p.k, p.path_glob.as_deref());
        let repo = pick_repo(p.repo.as_deref()).ok();
        log_call(agent_name(&ctx), "search_code", repo.as_deref(), Some(&p.query), started, &r);
        tool_result(r)
    }

    #[tool(description = "State of the local index for this repository: model, indexed commit, HEAD, files, chunks, files changed since indexing.")]
    fn index_status(&self, Parameters(p): Parameters<RepoParams>, ctx: RequestContext<RoleServer>) -> Result<CallToolResult, McpError> {
        let started = Instant::now();
        let repo = pick_repo(p.repo.as_deref());
        let r = repo.as_ref().map(|r| crate::run::status_json(r).to_string()).map_err(|e| e.clone());
        log_call(agent_name(&ctx), "index_status", repo.as_deref().ok(), None, started, &r);
        tool_result(r)
    }

    #[tool(description = "Repositories with a local Codebase Wiki index: one JSON object per line with name and path, plus which one this session is in. Use a name or path as `repo` in the other tools.")]
    fn list_repos(&self, ctx: RequestContext<RoleServer>) -> Result<CallToolResult, McpError> {
        let started = Instant::now();
        let r = list_repos_text();
        log_call(agent_name(&ctx), "list_repos", None, None, started, &r);
        tool_result(r)
    }

    #[tool(description = "Check active wiki pages against their listed code sources using tree-sitter and report cited code symbols (functions, types, methods) that no longer exist in those source files or moved elsewhere in the repository.")]
    fn check_symbol_drift(&self, Parameters(p): Parameters<RepoParams>, ctx: RequestContext<RoleServer>) -> Result<CallToolResult, McpError> {
        let started = Instant::now();
        let repo = pick_repo(p.repo.as_deref());
        let r = match &repo {
            Ok(root) => rag_core::check_symbol_drift(root).map(|hits| {
                if hits.is_empty() {
                    "0 symbol drift issues.".to_string()
                } else {
                    hits.into_iter()
                        .map(|h| {
                            serde_json::json!({
                                "wiki_page": h.wiki_page,
                                "line": h.line,
                                "symbol": h.symbol,
                                "sources": h.sources,
                                "moved_to": h.moved_to,
                            })
                            .to_string()
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            }),
            Err(e) => Err(e.clone()),
        };
        log_call(agent_name(&ctx), "check_symbol_drift", repo.as_deref().ok(), None, started, &r);
        tool_result(r)
    }
}

fn list_repos_text() -> Result<String, String> {
    let current = REPO.get();
    let repos = indexed_repos(&data_dir().join("indexes"));
    if repos.is_empty() {
        return Err(repo_names());
    }
    let lines: Vec<String> = repos
        .iter()
        .map(|r| {
            serde_json::json!({
                "name": r.name, "path": r.root.display().to_string(),
                "current": current.is_some_and(|c| c.canonicalize().ok() == r.root.canonicalize().ok()),
            })
            .to_string()
        })
        .collect();
    Ok(lines.join("\n"))
}

#[tool_handler]
impl ServerHandler for WikiMcp {
    fn get_info(&self) -> ServerConfig {
        let mut info = Implementation::from_build_env();
        info.name = "codebase-wiki".into();
        info.version = env!("CARGO_PKG_VERSION").into();
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(INSTRUCTIONS)
            .with_server_info(info)
    }
}

pub fn run(repo: Option<&std::path::Path>) -> Result<(), String> {
    // An explicit --repo must exist; otherwise starting outside a repo is fine (desktop chats).
    match resolve_repo(repo) {
        Ok(root) => REPO.set(root).map_err(|_| "repo already set")?,
        Err(e) if repo.is_some() => return Err(e),
        Err(_) => eprintln!("codebase-wiki: started outside a repo, tools require `repo` (see list_repos)"),
    }
    std::thread::spawn(unload_when_idle);
    let server = WikiMcp::new();
    let rt = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    rt.block_on(async {
        server
            .serve(rmcp::transport::stdio())
            .await
            .map_err(|e| e.to_string())?
            .waiting()
            .await
            .map_err(|e| e.to_string())
    })?;
    Ok(())
}

pub(crate) fn drop_idle_models(timeout: Duration) -> bool {
    let idle = LAST_SEARCH
        .lock()
        .map(|t| t.is_some_and(|t| t.elapsed() >= timeout))
        .unwrap_or(false);
    if idle {
        if let Ok(mut e) = EMBEDDER.lock() {
            *e = None;
        }
        if let Ok(mut r) = RERANKER.lock() {
            *r = None;
        }
        if let Ok(mut t) = LAST_SEARCH.lock() {
            *t = None;
        }
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        unsafe {
            libc::malloc_trim(0);
        }
        true
    } else {
        false
    }
}

/// Drops the models after IDLE without searches; the next search loads them again (a few seconds).
fn unload_when_idle() {
    loop {
        std::thread::sleep(Duration::from_secs(30));
        drop_idle_models(IDLE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_log_does_not_echo_the_requested_repo() {
        let err: Result<String, String> = Err("Nessun repo chiamato `segreto`".into());
        assert_eq!(logged_error(None, &err).as_deref(), Some(UNRESOLVED_REPO));
        let p = std::path::Path::new("/r");
        assert_eq!(logged_error(Some(p), &err).as_deref(), Some("Nessun repo chiamato `segreto`"));
        assert_eq!(logged_error(None, &Ok("x".into())), None);
    }

    #[test]
    fn top_paths_from_result() {
        let t = "header\n{\"path\":\"a.rs\",\"score\":1}\n{\"path\":\"a.rs\"}\n{\"path\":\"b.rs\"}";
        assert_eq!(top_paths(t), vec!["a.rs", "b.rs"]);
    }

    #[test]
    fn hit_with_private_term_in_path_is_dropped() {
        assert!(hit_is_private("Acme", "clients/acme/x.rs", "fn main() {}"));
        assert!(hit_is_private("Acme", "src/x.rs", "// for ACME only"));
        assert!(!hit_is_private("Acme", "src/x.rs", "fn main() {}"));
    }

    #[test]
    fn private_query_is_masked() {
        assert_eq!(logged_query("where is acme", Ok(Some("Acme".into()))), PRIVATE_QUERY);
        assert_eq!(logged_query("where is x", Err("unreadable".into())), PRIVATE_QUERY);
        assert_eq!(logged_query("where is x", Ok(None)), "where is x");
        assert_eq!(logged_query("where is x", Ok(Some("Acme".into()))), "where is x");
    }

    #[test]
    fn idle_models_drop_and_trim_runs_cleanly() {
        if let Ok(mut t) = LAST_SEARCH.lock() {
            *t = None;
        }
        assert!(!drop_idle_models(Duration::ZERO));
        if let Ok(mut t) = LAST_SEARCH.lock() {
            *t = Some(Instant::now());
        }
        assert!(drop_idle_models(Duration::ZERO));
        let is_none = LAST_SEARCH.lock().map(|t| t.is_none()).unwrap_or(false);
        assert!(is_none);
    }
}
