//! Local code + wiki index (paths, store, search).

pub mod models;
#[cfg(feature = "embed")]
pub mod embed;
#[cfg(feature = "embed")]
pub use tokenizers;
pub mod activity;
pub mod catalog;
pub mod chunk;
pub mod files;
pub mod paths;
pub mod repo;
pub mod store;
pub mod harness;
pub mod live_text;
pub mod plugin_install;
pub mod symbol_drift;

pub use catalog::{catalog, default_model_id, model_by_id, ModelSpec, Pooling};
pub use chunk::{extract_symbols, filter_private_symbols, split_subwords, Chunk, CodeSymbol};
pub use files::{list_files, FileEntry, FileSource};
pub use live_text::{fuse_live_hits, live_exact_search, ExactHit};
pub use symbol_drift::{check_symbol_drift, SymbolDriftHit};
pub use paths::{
    bin_path, config_path, data_dir, ensure_data_dirs, index_path, model_dir, models_dir,
    read_config, write_config, RagConfig,
};
pub use repo::{head_sha, repo_id, resolve_repo, wiki_root};
pub use store::{delete_index, file_changed, indexed_repos, status_json, Hit, IndexedRepo, Store, NO_INDEX_MSG};
pub use models::{custom_catalog_rows, installed_ids, is_installed, models_list_json};
#[cfg(feature = "download")]
pub use models::{pull, DownloadEvent};
