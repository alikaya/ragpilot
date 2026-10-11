//! The brain's search/index runtime — one per process, built on first use.
//!
//! The brain is deliberately independent of any project: a `brain_*` tool must
//! work in an unregistered folder, because "talk to me anywhere" is the whole
//! point of having a brain rather than a project index. It therefore carries
//! its own embedder and vector store instead of borrowing a project's.

use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::sync::OnceCell;

use super::config::BrainConfig;
use crate::orchestrator::IndexOrchestrator;
use crate::store::{ScoredChunk, SearchFilters};

pub struct BrainRuntime {
    pub config: BrainConfig,
    pub orchestrator: Arc<IndexOrchestrator>,
}

static RUNTIME: OnceCell<Arc<BrainRuntime>> = OnceCell::const_new();

/// The shared runtime, loading the embedding model on first call. Fails with an
/// actionable message when no brain has been set up yet.
pub async fn runtime() -> Result<Arc<BrainRuntime>> {
    RUNTIME
        .get_or_try_init(|| async {
            if !super::exists() {
                anyhow::bail!(
                    "No brain at {} — run `ragpilot brain init` first.",
                    super::dir().display()
                );
            }
            let config = BrainConfig::load(&super::config_path())?;
            let index_config = super::index_config()?;
            let paths = crate::paths::ProjectPaths::brain();
            let orchestrator = Arc::new(
                crate::indexer::build_orchestrator_at(&paths, &index_config)
                    .context("Cannot open the brain index")?,
            );
            Ok(Arc::new(BrainRuntime { config, orchestrator }))
        })
        .await
        .cloned()
}

impl BrainRuntime {
    /// Semantic search over the vault. `area` narrows to one part of it
    /// (`knowledge`, `daily`, `skills`).
    pub async fn search(&self, query: &str, limit: u64, area: Option<&str>) -> Result<Vec<ScoredChunk>> {
        let vectors = self.orchestrator.embedder.embed(&[query.to_string()]).await?;
        let vector = vectors
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("No embedding produced"))?;

        let filters = SearchFilters {
            path_glob: area.map(|a| format!("{a}/**")),
            language: None,
            limit,
        };
        self.orchestrator.vector_store.search(&vector, filters).await
    }

    /// [`search`](Self::search), keeping only what a session at `at` may see:
    /// not another project's files, branch rules or unassigned items, and of a
    /// daily log only the lines of its own scope — a hit is cut down to those
    /// lines, or dropped when it has none.
    pub async fn search_scoped(&self, query: &str, limit: u64, area: Option<&str>, at: &super::scope::Where) -> Result<Vec<ScoredChunk>> {
        // Fetch more than asked: filtering can drop most of a page.
        let hits = self.search(query, (limit * 4).min(200), area).await?;
        let read = |rel: &str| std::fs::read_to_string(super::dir().join(rel)).unwrap_or_default();
        Ok(scoped_hits(hits, at, limit, read))
    }

    /// Index a single vault file so a note written a second ago is findable
    /// now. Cheap: one file, one embedding batch. Returns whether the file
    /// actually changed anything.
    pub async fn index_file(&self, path: &std::path::Path) -> Result<bool> {
        self.orchestrator.process_file(path).await
    }
}

/// The filter behind [`BrainRuntime::search_scoped`], apart from the store so it
/// can be tested without one. `read` returns a vault file by relative path.
fn scoped_hits(hits: Vec<ScoredChunk>, at: &super::scope::Where, limit: u64, read: impl Fn(&str) -> String) -> Vec<ScoredChunk> {
    let mut dailies: std::collections::HashMap<String, (Vec<String>, Vec<bool>)> = Default::default();
    let mut out = Vec::new();
    for mut hit in hits {
        let rel = hit.chunk.source.clone();
        if !super::scope::sees_path(at, &rel) {
            continue;
        }
        if rel.starts_with("daily/") {
            let (lines, visible) = dailies.entry(rel.clone()).or_insert_with(|| {
                let text = read(&rel);
                let visible = super::scope::visible_lines(&text, &at.scope);
                (text.lines().map(str::to_string).collect(), visible)
            });
            let (s, e) = (hit.chunk.start_line.max(1), hit.chunk.end_line.min(lines.len()));
            let kept: Vec<&str> = (s..=e)
                .filter(|i| visible.get(i - 1).copied().unwrap_or(false))
                .map(|i| lines[i - 1].as_str())
                .collect();
            if kept.iter().all(|l| l.trim().is_empty() || l.starts_with("# ")) {
                continue;
            }
            hit.chunk.content = kept.join("\n");
        }
        out.push(hit);
        if out.len() as u64 >= limit {
            break;
        }
    }
    out
}

/// Areas `brain_search` accepts as a filter.
pub const AREAS: &[&str] = &["knowledge", "daily", "skills"];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn areas_match_the_vault_tree() {
        let root = crate::brain::dir();
        for area in AREAS {
            let dir = root.join(area);
            assert!(dir.starts_with(&root), "{area} is not part of the vault");
        }
        // `inbox` and `archive` are deliberately not searchable: the first is
        // unprocessed input, the second is raw imported history.
        assert!(!AREAS.contains(&"inbox"));
        assert!(!AREAS.contains(&"archive"));
    }
}

#[cfg(test)]
mod scoped_search_tests {
    use super::*;
    use crate::brain::scope::{Scope, Where};
    use crate::store::Chunk;

    fn hit(source: &str, start: usize, end: usize, content: &str) -> ScoredChunk {
        ScoredChunk {
            chunk: Chunk {
                id: format!("{source}:0"), content: content.into(), source: source.into(), chunk_index: 0, chunk_total: 1,
                start_line: start, end_line: end, file_hash: String::new(), content_type: "documentation".into(),
                language: "markdown".into(), symbol: None,
            },
            score: 0.9,
        }
    }

    #[test]
    fn search_keeps_only_what_the_session_may_see() {
        let daily = "# 2026-10-11\n\
            - 09:00 [decision] legacy untagged\n\
            \n## Session 10:00 ‹p:app-11111111›\n\nAPP WORK\n\
            - 10:30 [decision] OTHER NOTE ‹p:other-22222222›\n\
            \n## Session 11:00 ‹p:other-22222222›\n\nOTHER WORK\n";
        let read = |rel: &str| if rel == "daily/2026-10-11.md" { daily.to_string() } else { String::new() };
        let at = Where { scope: Scope::Project("app-11111111".into()), branch: None, root: None };
        let hits = vec![
            hit("daily/2026-10-11.md", 1, 12, daily),                          // mixed chunk
            hit("daily/2026-10-11.md", 9, 12, "## Session 11:00 …OTHER WORK"),  // other's block only
            hit("projects/other-22222222/rules.md", 1, 3, "their rule"),
            hit("projects/app-11111111/rules.md", 1, 3, "our rule"),
            hit("unassigned/threads.md", 1, 3, "old thread"),
            hit("knowledge/note.md", 1, 3, "shared note"),
        ];
        let out = scoped_hits(hits, &at, 10, read);
        let sources: Vec<&str> = out.iter().map(|h| h.chunk.source.as_str()).collect();
        assert_eq!(sources, vec!["daily/2026-10-11.md", "projects/app-11111111/rules.md", "knowledge/note.md"]);
        let mixed = &out[0].chunk.content;
        assert!(mixed.contains("APP WORK"));
        assert!(!mixed.contains("OTHER") && !mixed.contains("legacy"), "the chunk kept another scope's lines: {mixed}");
    }

    #[test]
    fn filtering_still_fills_the_requested_count() {
        let at = Where { scope: Scope::Project("app-11111111".into()), branch: None, root: None };
        let mut hits: Vec<ScoredChunk> = (0..6).map(|i| hit(&format!("projects/other-22222222/r{i}.md"), 1, 2, "x")).collect();
        hits.extend((0..5).map(|i| hit(&format!("knowledge/n{i}.md"), 1, 2, "y")));
        assert_eq!(scoped_hits(hits, &at, 3, |_| String::new()).len(), 3);
    }
}
