use anyhow::Result;
use rusqlite::params;
use std::path::PathBuf;

use crate::parser::js_package::Package;
use crate::parser::scope::leaf_of;
use crate::parser::{CallRef, ParsedFile, Symbol};
use super::resolver::{Confidence, Resolver, PACKAGE};
use super::sqlite::{open_conn, GRAPH_VERSION};

pub struct SymbolGraphStore {
    db_path: PathBuf,
}

/// Who calls a symbol, split by how sure we are.
#[derive(Debug, Default)]
pub struct Callers {
    /// The call resolves to this very definition.
    pub certain: Vec<CallRef>,
    /// Same name and a compatible shape, but the receiver could not be
    /// resolved — some of these reach another definition.
    pub possible: Vec<CallRef>,
}

/// One outgoing call. `symbol` is the definition it reaches, when known.
#[derive(Debug)]
pub struct Callee {
    pub name:    String,
    pub line:    usize,
    pub symbol:  Option<Symbol>,
}

const SYMBOL_COLUMNS: &str = "id, path, name, kind, start_line, end_line, container";

pub(super) fn symbol_row(r: &rusqlite::Row) -> rusqlite::Result<Symbol> {
    Ok(Symbol {
        id:         r.get(0)?,
        path:       r.get(1)?,
        name:       r.get(2)?,
        kind:       r.get(3)?,
        start_line: r.get::<_, i64>(4)? as usize,
        end_line:   r.get::<_, i64>(5)? as usize,
        container:  r.get(6)?,
    })
}

fn call_row(r: &rusqlite::Row) -> rusqlite::Result<CallRef> {
    Ok(CallRef {
        caller_id:   r.get(0)?,
        callee_name: r.get(1)?,
        call_line:   r.get::<_, i64>(2)? as usize,
        target:      r.get(3)?,
    })
}

/// Delete everything recorded for a file.
fn clear_path(conn: &rusqlite::Connection, path: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM symbols        WHERE path     = ?1", params![path])?;
    conn.execute("DELETE FROM symbol_imports WHERE importer = ?1", params![path])?;
    conn.execute("DELETE FROM symbol_facts   WHERE path     = ?1", params![path])?;
    // A range, not LIKE: `_` is a wildcard there, and the range uses the key.
    conn.execute(
        "DELETE FROM symbol_calls WHERE caller_id >= ?1 || '::' AND caller_id < ?1 || ':;'",
        params![path],
    )?;
    Ok(())
}

/// Aggregate counts for the `status` dashboard.
#[derive(Debug, Default)]
pub struct GraphStats {
    pub total_symbols: usize,
    pub total_calls:   usize,
    pub total_imports: usize,
    /// (kind, count) ordered by count desc.
    pub by_kind:     Vec<(String, usize)>,
    /// Most-called project symbols: (name, incoming call count) desc.
    pub hot_symbols: Vec<(String, usize)>,
    /// Files with the most defined symbols: (path, count) desc.
    pub top_files:   Vec<(String, usize)>,
}

impl SymbolGraphStore {
    pub fn new(db_path: PathBuf) -> Self {
        Self { db_path }
    }

    /// Run `f` with a connection on the blocking pool.
    async fn with_conn<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut rusqlite::Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let db_path = self.db_path.clone();
        tokio::task::spawn_blocking(move || f(&mut open_conn(&db_path)?)).await?
    }

    /// Replace everything recorded for a file.
    pub async fn upsert(&self, parsed: ParsedFile) -> Result<()> {
        self.with_conn(move |conn| {
            let path = &parsed.path;
            let tx = conn.transaction()?;
            clear_path(&tx, path)?;

            for s in &parsed.symbols {
                tx.execute(
                    "INSERT OR REPLACE INTO symbols
                     (id, path, name, kind, start_line, end_line, container, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, datetime('now'))",
                    params![s.id, s.path, s.name, s.kind, s.start_line as i64, s.end_line as i64, s.container],
                )?;
            }

            for imp in &parsed.imports {
                tx.execute(
                    "INSERT OR REPLACE INTO symbol_imports (importer, from_module, symbol_name)
                     VALUES (?1, ?2, ?3)",
                    params![imp.importer, imp.from_module, imp.symbol_name],
                )?;
            }

            for call in &parsed.calls {
                tx.execute(
                    "INSERT OR REPLACE INTO symbol_calls (caller_id, callee_name, call_line, target)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![call.caller_id, call.callee_name, call.call_line as i64, call.target],
                )?;
            }

            let fact = |kind: &str, subject: String, target: &str| tx.execute(
                "INSERT OR IGNORE INTO symbol_facts (path, kind, subject, target, leaf) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![path, kind, subject, target, leaf_of(target)],
            );
            for (name, target) in &parsed.facts.bindings {
                fact("import", name.clone(), target)?;
            }
            for (symbol, target) in &parsed.facts.types {
                fact("type", format!("{path}::{symbol}"), target)?;
            }
            for (class, target) in &parsed.facts.bases {
                fact("base", format!("{path}::{class}"), target)?;
            }
            for (id, target) in &parsed.facts.impls {
                fact("impl", format!("{path}::{id}"), target)?;
            }
            for (name, file) in &parsed.facts.crates {
                fact("crate", name.clone(), file)?;
            }

            tx.commit()?;
            Ok(())
        }).await
    }

    /// Replace what is known about the project's own JavaScript packages. Kept
    /// apart from the rows of any file: a manifest counts even where the index
    /// settings leave it out.
    pub async fn set_packages(&self, packages: Vec<Package>) -> Result<()> {
        self.with_conn(move |conn| {
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM symbol_facts WHERE path = '' AND kind = ?1", [PACKAGE])?;
            for package in &packages {
                tx.execute(
                    "INSERT OR IGNORE INTO symbol_facts (path, kind, subject, target, leaf) VALUES ('', ?1, ?2, ?3, '')",
                    params![PACKAGE, package.name, serde_json::to_string(package)?],
                )?;
            }
            Ok(tx.commit()?)
        }).await
    }

    /// Remove everything recorded for a deleted/moved file.
    pub async fn remove(&self, path: &str) -> Result<()> {
        let path = path.to_string();
        self.with_conn(move |conn| Ok(clear_path(conn, &path)?)).await
    }

    /// Whether the rows were written by an older parser.
    pub async fn is_outdated(&self) -> Result<bool> {
        self.with_conn(|conn| {
            let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            Ok(v < GRAPH_VERSION)
        }).await
    }

    /// Record that every file has been through the current parser.
    pub async fn mark_current(&self) -> Result<()> {
        self.with_conn(|conn| Ok(conn.execute_batch(&format!("PRAGMA user_version = {GRAPH_VERSION}"))?)).await
    }

    /// Drop every file's data whose path is not in `keep` (self-heals orphans
    /// left behind when the index state and the graph diverge). Returns the
    /// number of files pruned.
    pub async fn prune_except(&self, keep: Vec<String>) -> Result<usize> {
        let db_path = self.db_path.clone();

        let removed = tokio::task::spawn_blocking(move || -> anyhow::Result<usize> {
            let conn = open_conn(&db_path)?;
            let keep: std::collections::HashSet<String> = keep.into_iter().collect();

            let paths: Vec<String> = {
                let mut stmt = conn.prepare("SELECT path FROM symbols UNION SELECT path FROM symbol_facts WHERE path != ''")?;
                let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                rows.collect::<rusqlite::Result<_>>()?
            };

            let mut removed = 0;
            for p in paths {
                if !keep.contains(&p) {
                    clear_path(&conn, &p)?;
                    removed += 1;
                }
            }
            Ok(removed)
        }).await??;

        Ok(removed)
    }

    /// Look up all symbols matching a name (exact, case-insensitive).
    pub async fn resolve(&self, name: &str) -> Result<Vec<Symbol>> {
        self.symbols_where("name = ?1 COLLATE NOCASE", name).await
    }

    /// All symbols defined in a path (for context_bundle).
    pub async fn symbols_in_file(&self, path: &str) -> Result<Vec<Symbol>> {
        self.symbols_where("path = ?1 ORDER BY start_line", path).await
    }

    /// The symbol with this id, if it is still defined.
    pub async fn symbol(&self, id: &str) -> Result<Option<Symbol>> {
        Ok(self.symbols_where("id = ?1", id).await?.pop())
    }

    async fn symbols_where(&self, condition: &'static str, arg: &str) -> Result<Vec<Symbol>> {
        let arg = arg.to_string();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(&format!("SELECT {SYMBOL_COLUMNS} FROM symbols WHERE {condition}"))?;
            let rows = stmt.query_map(params![arg], symbol_row)?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        }).await
    }

    /// Calls made BY the given symbol, each with the definition it reaches.
    /// Repeated calls to the same thing are listed once, at their first line.
    pub async fn callees(&self, symbol_id: &str) -> Result<Vec<Callee>> {
        let sid = symbol_id.to_string();
        self.with_conn(move |conn| {
            let calls: Vec<CallRef> = conn
                .prepare("SELECT caller_id, callee_name, call_line, target FROM symbol_calls
                          WHERE caller_id = ?1 ORDER BY call_line")?
                .query_map(params![sid], call_row)?
                .collect::<rusqlite::Result<_>>()?;
            let resolver = Resolver::new(conn);
            let mut seen = std::collections::HashSet::new();
            calls.into_iter().filter(|c| seen.insert((c.callee_name.clone(), c.target.clone()))).map(|c| Ok(Callee {
                symbol: resolver.definition(&c)?,
                name:   c.callee_name,
                line:   c.call_line,
            })).collect()
        }).await
    }

    /// Who calls this definition (not merely something of the same name).
    /// One entry per call line, ordered by caller.
    pub async fn callers(&self, symbol: &Symbol) -> Result<Callers> {
        let symbol = symbol.clone();
        self.with_conn(move |conn| {
            let resolver = Resolver::new(conn);
            let mut out = Callers::default();
            let mut stmt = conn.prepare(
                "SELECT caller_id, callee_name, call_line, target FROM symbol_calls
                 WHERE callee_name = ?1 ORDER BY caller_id, call_line")?;
            for call in stmt.query_map([&symbol.name], call_row)? {
                let call = call?;
                match resolver.reaches(&call, &symbol)? {
                    Confidence::Certain  => out.certain.push(call),
                    Confidence::Possible => out.possible.push(call),
                    Confidence::No       => {}
                }
            }
            // Calls under another name count only when they resolve.
            for alias in resolver.aliases(&symbol.name)? {
                for call in stmt.query_map([&alias], call_row)? {
                    let call = call?;
                    if resolver.reaches(&call, &symbol)? == Confidence::Certain {
                        out.certain.push(call);
                    }
                }
            }
            out.certain.sort_by(|a, b| (&a.caller_id, a.call_line).cmp(&(&b.caller_id, b.call_line)));
            Ok(out)
        }).await
    }

    /// Aggregate symbol-graph statistics for `status`. `top_n` caps the
    /// hot-symbols and largest-files lists.
    pub async fn graph_stats(&self, top_n: usize) -> Result<GraphStats> {
        let db_path = self.db_path.clone();
        let top_n   = top_n.max(1);

        let stats = tokio::task::spawn_blocking(move || -> anyhow::Result<GraphStats> {
            let conn = open_conn(&db_path)?;

            let count = |sql: &str| -> rusqlite::Result<usize> {
                conn.query_row(sql, [], |r| r.get::<_, i64>(0)).map(|n| n as usize)
            };
            let total_symbols = count("SELECT COUNT(*) FROM symbols")?;
            let total_calls   = count("SELECT COUNT(*) FROM symbol_calls")?;
            let total_imports = count("SELECT COUNT(*) FROM symbol_imports")?;

            let pairs = |sql: &str, limit: i64| -> rusqlite::Result<Vec<(String, usize)>> {
                let mut stmt = conn.prepare(sql)?;
                let rows = stmt.query_map(params![limit], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize))
                })?;
                rows.collect()
            };

            let by_kind = {
                let mut stmt = conn.prepare(
                    "SELECT kind, COUNT(*) c FROM symbols GROUP BY kind ORDER BY c DESC"
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize))
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };

            // Only count calls that resolve to a project-defined symbol, so
            // std/library calls (unwrap, clone, …) don't drown the hotspots.
            let hot_symbols = pairs(
                "SELECT callee_name, COUNT(*) c FROM symbol_calls
                 WHERE callee_name IN (SELECT name FROM symbols)
                 GROUP BY callee_name ORDER BY c DESC LIMIT ?1",
                top_n as i64,
            )?;

            let top_files = pairs(
                "SELECT path, COUNT(*) c FROM symbols
                 GROUP BY path ORDER BY c DESC LIMIT ?1",
                top_n as i64,
            )?;

            Ok(GraphStats {
                total_symbols, total_calls, total_imports,
                by_kind, hot_symbols, top_files,
            })
        }).await??;

        Ok(stats)
    }

    /// Files that import from `module_path`.
    pub async fn importers_of(&self, module_path: &str) -> Result<Vec<String>> {
        let mp      = module_path.to_string();
        let db_path = self.db_path.clone();

        let paths = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<String>> {
            let conn = open_conn(&db_path)?;
            let mut stmt = conn.prepare(
                "SELECT DISTINCT importer FROM symbol_imports WHERE from_module LIKE ?1"
            )?;
            let rows = stmt.query_map(params![format!("%{}%", mp)], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        }).await??;

        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{tree_sitter_parser::TreeSitterParser, Parser};
    use crate::store::sqlite::SqliteStore;

    struct Graph {
        store: SymbolGraphStore,
        db:    PathBuf,
    }

    impl Drop for Graph {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.db.parent().unwrap());
        }
    }

    fn temp_db() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ragpilot-graph-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("stores.db")
    }

    impl Graph {
        async fn of(files: &[(&str, &str)]) -> Self {
            let db = temp_db();
            SqliteStore::new(db.clone()).unwrap();
            let graph = Self { store: SymbolGraphStore::new(db.clone()), db };
            for (path, src) in files {
                graph.put(path, src).await;
            }
            graph
        }

        async fn put(&self, path: &str, src: &str) {
            let language = match path.rsplit('.').next().unwrap() {
                "py" => "python",
                "ts" => "typescript",
                ext @ ("js" | "jsx") => crate::indexer::file_language(ext),
                "rs" | "toml" => "rust",
                "vue" => "vue",
                "go" => "go",
                other => panic!("{other}"),
            };
            // Imports are resolved against the project tree.
            open_conn(&self.db).unwrap()
                .execute("INSERT OR IGNORE INTO tree_nodes (path) VALUES (?1)", [path]).unwrap();
            self.store.upsert(TreeSitterParser::new().parse(path, src, language)).await.unwrap();
        }

        /// `path:line` of the certain and of the possible callers of an id.
        async fn callers(&self, id: &str) -> (Vec<String>, Vec<String>) {
            let symbol = self.store.symbol(id).await.unwrap().unwrap_or_else(|| panic!("no symbol {id}"));
            let callers = self.store.callers(&symbol).await.unwrap();
            let show = |calls: &[CallRef]| calls.iter()
                .map(|c| format!("{}:{}", c.split_caller().0, c.call_line)).collect();
            (show(&callers.certain), show(&callers.possible))
        }
    }

    fn at(places: &[&str]) -> Vec<String> {
        places.iter().map(|p| p.to_string()).collect()
    }

    #[tokio::test]
    async fn a_package_imported_by_its_own_name_is_not_outside_the_project() {
        let g = Graph::of(&[
            ("packages/zod/src/v4/index.ts", "export * from './schemas.js';\n"),
            ("packages/zod/src/v4/schemas.ts", "export function string() {}\nexport class Doc { write() {} }\n"),
            ("packages/zod/src/hidden.ts", "export function secret() {}\n"),
            ("packages/zod/tests/a.test.ts", "import * as z from 'zod/v4';\nimport { string, Doc } from 'zod/v4';\nz.string();\nstring();\nnew Doc().write();\n"),
            ("packages/bench/b.ts", "import { secret } from 'zod/unlisted';\nimport { string } from 'other';\nsecret();\nstring();\n"),
        ]).await;
        let string = "packages/zod/src/v4/schemas.ts::string";
        // As it was: taken for a library, without even a possible caller.
        assert_eq!(g.callers(string).await, (vec![], vec![]));

        let manifest = r#"{"name": "zod", "exports": {"./v4": {"types": "./dist/v4/index.d.ts", "import": "./dist/v4/index.js"}}}"#;
        g.store.set_packages(vec![Package::read("packages/zod/package.json", manifest).unwrap()]).await.unwrap();
        assert_eq!(g.callers(string).await, (at(&["packages/zod/tests/a.test.ts:3", "packages/zod/tests/a.test.ts:4"]), vec![]));
        assert_eq!(g.callers("packages/zod/src/v4/schemas.ts::Doc::write").await.0, at(&["packages/zod/tests/a.test.ts:5"]));
        // Nothing says what this subpath is: possible, not silently dropped.
        assert_eq!(g.callers("packages/zod/src/hidden.ts::secret").await, (vec![], at(&["packages/bench/b.ts:3"])));

        // Rows of the project outlive the clean-up of files, not their own update.
        g.store.prune_except(vec!["packages/zod/src/v4/index.ts".into(), "packages/zod/src/v4/schemas.ts".into(), "packages/zod/tests/a.test.ts".into()]).await.unwrap();
        assert_eq!(g.callers(string).await.0.len(), 2);
        g.store.set_packages(vec![]).await.unwrap();
        assert_eq!(g.callers(string).await, (vec![], vec![]));
    }

    #[tokio::test]
    async fn same_named_methods_are_told_apart_by_receiver_type() {
        let g = Graph::of(&[
            ("a.py", "class A:\n    def get(self): pass\n\nclass B:\n    def get(self): pass\n"),
            ("use.py", "from a import A, B\n\ndef one():\n    A().get()\n\ndef two(b: B):\n    b.get()\n\ndef three(x):\n    x.get()\n"),
        ]).await;
        assert_eq!(g.callers("a.py::A::get").await, (at(&["use.py:4"]), at(&["use.py:10"])));
        assert_eq!(g.callers("a.py::B::get").await, (at(&["use.py:7"]), at(&["use.py:10"])));
    }

    #[tokio::test]
    async fn python_reexports_and_inheritance_are_followed() {
        let g = Graph::of(&[
            ("pkg/__init__.py", "from .core import Base as Root\n"),
            ("pkg/core.py", "class Base:\n    def run(self): pass\n"),
            ("app.py", "from pkg import Root\n\nclass App(Root):\n    def go(self):\n        self.run()\n"),
        ]).await;
        assert_eq!(g.callers("pkg/core.py::Base::run").await, (at(&["app.py:5"]), vec![]));
    }

    #[tokio::test]
    async fn a_call_through_the_base_class_may_reach_an_override() {
        let g = Graph::of(&[("a.py",
            "class Base:\n    def run(self): pass\n\nclass Sub(Base):\n    def run(self): pass\n\ndef go(b: Base):\n    b.run()\n")]).await;
        assert_eq!(g.callers("a.py::Base::run").await, (at(&["a.py:8"]), vec![]));
        assert_eq!(g.callers("a.py::Sub::run").await, (vec![], at(&["a.py:8"])));
    }

    #[tokio::test]
    async fn typescript_new_renames_and_anonymous_callers() {
        let g = Graph::of(&[
            ("lib.ts", "export class Box {\n  open() {}\n}\nfunction make() {}\nexport { make as build }\n"),
            ("use.ts", "import { Box, build } from './lib'\ntest('x', () => {\n  const b = new Box()\n  b.open()\n  build()\n})\n"),
        ]).await;
        assert_eq!(g.callers("lib.ts::Box").await, (at(&["use.ts:3"]), vec![]));
        assert_eq!(g.callers("lib.ts::Box::open").await, (at(&["use.ts:4"]), vec![]));
        assert_eq!(g.callers("lib.ts::make").await, (at(&["use.ts:5"]), vec![]));
    }

    #[tokio::test]
    async fn javascript_is_resolved_like_typescript() {
        let g = Graph::of(&[
            ("lib.js", "export default class Box {\n  open() {}\n}\nexport class Other {\n  open() {}\n}\n"),
            ("use.js", "import Crate from './lib.js'\nconst b = new Crate()\nb.open()\n"),
        ]).await;
        assert_eq!(g.callers("lib.js::Box").await, (at(&["use.js:2"]), vec![]));
        assert_eq!(g.callers("lib.js::Box::open").await, (at(&["use.js:3"]), vec![]));
        assert_eq!(g.callers("lib.js::Other::open").await, (vec![], vec![]));
    }

    #[tokio::test]
    async fn a_call_into_a_library_is_not_a_caller() {
        let g = Graph::of(&[
            ("own.ts", "export function readFile() {}\n"),
            ("use.ts", "import { readFile } from 'node:fs'\nreadFile()\n"),
        ]).await;
        assert_eq!(g.callers("own.ts::readFile").await, (vec![], vec![]));
    }

    #[tokio::test]
    async fn an_absolute_python_import_does_not_start_inside_a_package() {
        let g = Graph::of(&[
            ("flask/__init__.py", ""),
            ("flask/json/__init__.py", "def loads(s): pass\n"),
            ("flask/app.py", "import json\nfrom flask.json import loads\n\njson.loads('')\nloads('')\n"),
        ]).await;
        assert_eq!(g.callers("flask/json/__init__.py::loads").await, (at(&["flask/app.py:5"]), vec![]));
    }

    #[tokio::test]
    async fn every_call_line_is_kept_but_a_callee_is_listed_once() {
        let g = Graph::of(&[("a.py", "def f(): pass\n\ndef g():\n    f()\n    f()\n")]).await;
        assert_eq!(g.callers("a.py::f").await.0, at(&["a.py:4", "a.py:5"]));
        let callees = g.store.callees("a.py::g").await.unwrap();
        assert_eq!(callees.len(), 1);
        assert_eq!(callees[0].symbol.as_ref().unwrap().id, "a.py::f");
    }

    #[tokio::test]
    async fn an_overloaded_function_keeps_its_plain_id_for_the_implementation() {
        let g = Graph::of(&[("a.py",
            "@overload\ndef f(x: int): ...\n@overload\ndef f(x: str): ...\ndef f(x): pass\n\nf(1)\n")]).await;
        assert_eq!(g.store.symbol("a.py::f").await.unwrap().unwrap().start_line, 5);
        assert_eq!(g.callers("a.py::f").await.0, at(&["a.py:7"]));
    }

    #[tokio::test]
    async fn moving_a_definition_leaves_no_stale_edge() {
        let g = Graph::of(&[
            ("a.py", "def f(): pass\n"),
            ("b.py", "def f(): pass\n"),
            ("use.py", "from m import f\nf()\n"),
            ("m.py", "from a import f\n"),
        ]).await;
        assert_eq!(g.callers("a.py::f").await.0, at(&["use.py:2"]));
        g.put("m.py", "from b import f\n").await; // use.py is not re-parsed
        assert_eq!(g.callers("a.py::f").await.0, at(&[]));
        assert_eq!(g.callers("b.py::f").await.0, at(&["use.py:2"]));
    }

    #[tokio::test]
    async fn rust_methods_are_told_apart_by_type() {
        let g = Graph::of(&[("src/lib.rs",
            "use std::sync::Arc;\nstruct A;\nimpl A { fn new() -> Self { A } fn get(&self) {} }\nstruct B { a: Option<Arc<A>> }\n\
             impl B { fn get(&self) {}\n fn go(&self) {\n  self.get();\n  if let Some(a) = &self.a {\n   a.get();\n  }\n  self.a.as_ref().unwrap().get();\n }\n}\n\
             fn run() {\n let a = A::new();\n a.get();\n assert!(matches!(a.get(), ()));\n vec![A::new()].iter().for_each(|x| x.get());\n}\n")]).await;
        assert_eq!(g.callers("src/lib.rs::A::get").await, (at(&[
            "src/lib.rs:9", "src/lib.rs:11", "src/lib.rs:16", "src/lib.rs:17", "src/lib.rs:18"]), vec![]));
        assert_eq!(g.callers("src/lib.rs::B::get").await, (at(&["src/lib.rs:7"]), vec![]));
    }

    #[tokio::test]
    async fn rust_paths_go_through_modules_crates_and_reexports() {
        let g = Graph::of(&[
            ("core/Cargo.toml", "[package]\nname = \"my-core\"\n"),
            ("core/src/lib.rs", "mod run;\npub mod other;\npub use run::start;\n"),
            ("core/src/run.rs", "pub fn start() {}\n"),
            ("core/src/other.rs", "pub fn start() {}\nfn f() { super::run::start(); start(); crate::start(); }\n"),
            ("app/Cargo.toml", "[package]\nname = \"app\"\n"),
            ("app/src/main.rs", "use my_core::{other, start as go};\nfn main() {\n go();\n other::start();\n std::thread::start();\n}\n"),
        ]).await;
        assert_eq!(g.callers("core/src/run.rs::start").await, (at(&["app/src/main.rs:3", "core/src/other.rs:2", "core/src/other.rs:2"]), vec![]));
        assert_eq!(g.callers("core/src/other.rs::start").await, (at(&["app/src/main.rs:4", "core/src/other.rs:2"]), vec![]));
    }

    #[tokio::test]
    async fn rust_traits_reach_every_implementation_but_none_for_certain() {
        let g = Graph::of(&[
            ("src/lib.rs", "mod a;\npub trait Run { fn run(&self); }\nfn go(r: &dyn Run, a: a::A) {\n r.run();\n a.run();\n}\n"),
            ("src/a.rs", "use crate::Run;\npub struct A;\nimpl Run for A { fn run(&self) {} }\npub struct B;\nimpl B { fn run(&self) {} }\n"),
        ]).await;
        assert_eq!(g.callers("src/lib.rs::Run::run").await.0, at(&["src/lib.rs:4"]));
        assert_eq!(g.callers("src/a.rs::A::run").await, (at(&["src/lib.rs:5"]), at(&["src/lib.rs:4"])));
        assert_eq!(g.callers("src/a.rs::B::run").await, (vec![], vec![]));
    }

    #[tokio::test]
    async fn a_rust_field_and_the_method_named_like_it_are_not_confused() {
        let g = Graph::of(&[("src/lib.rs",
            "struct In;\nimpl In { fn hit(&self) {} }\nstruct Out { inner: In }\nimpl Out { fn inner(&self) -> Other { Other }\n}\n\
             struct Other;\nimpl Other { fn hit(&self) {} }\nfn go(o: Out) {\n o.inner.hit();\n o.inner().hit();\n}\n")]).await;
        assert_eq!(g.callers("src/lib.rs::In::hit").await, (at(&["src/lib.rs:9"]), vec![]));
        assert_eq!(g.callers("src/lib.rs::Other::hit").await, (at(&["src/lib.rs:10"]), vec![]));
    }

    #[tokio::test]
    async fn functions_handed_out_in_an_object_are_followed() {
        let g = Graph::of(&[
            ("use.ts", "export class User { save() {} }\nexport function useMenu(): Menu {\n  const user = new User()\n  function open() {}\n  \
                const close = () => {}\n  return { open, shut: close, user, also() {} }\n}\nexport function open() {}\n"),
            ("app.ts", "import { useMenu } from './use'\nconst { open, shut } = useMenu()\nopen()\nshut()\n\
                const menu = useMenu()\nmenu.open()\nmenu.user.save()\nmenu.also()\nmenu.user()\n"),
        ]).await;
        assert_eq!(g.callers("use.ts::useMenu::open").await, (at(&["app.ts:3", "app.ts:6"]), vec![]));
        assert_eq!(g.callers("use.ts::open").await, (vec![], vec![]));
        assert_eq!(g.callers("use.ts::useMenu::close").await, (at(&["app.ts:4"]), vec![]));
        assert_eq!(g.callers("use.ts::User::save").await, (at(&["app.ts:7"]), vec![]));
        assert_eq!(g.callers("use.ts::useMenu::also").await, (at(&["app.ts:8"]), vec![]));
        assert_eq!(g.callers("use.ts::User").await, (at(&["use.ts:3"]), vec![]));
    }

    #[tokio::test]
    async fn awaited_imports_are_taken_apart() {
        let g = Graph::of(&[
            ("a.ts", "export function one() {}\nexport function two() {}\n"),
            ("b.ts", "export function three() {}\n"),
            ("use.ts", "const real = await load<typeof import('./a')>()\nconst [{ one }, , b] = await Promise.all([import('./a'), 1, import('./b')])\n\
                one()\nb.three()\nconst { two } = anything()\ntwo()\nfunction last() {}\n"),
        ]).await;
        assert_eq!(g.callers("a.ts::one").await, (at(&["use.ts:3"]), vec![]));
        assert_eq!(g.callers("b.ts::three").await, (at(&["use.ts:4"]), vec![]));
        assert_eq!(g.callers("a.ts::two").await, (vec![], at(&["use.ts:6"])));
        assert_eq!(g.callers("use.ts::last").await, (vec![], vec![]));
    }

    /// What each `impl` is for depends on where those of the next type are.
    #[tokio::test]
    async fn a_long_chain_of_rust_impls_does_not_exhaust_the_stack() {
        let mut files = vec![("src/lib.rs".to_string(), (0..3000).map(|i| format!("mod m{i};\n")).collect::<String>())];
        for i in 0..3000 {
            files.push((format!("src/m{i}.rs"), format!(
                "pub struct S{i};\nmod k {{ impl crate::m{n}::S{n}::S{i} {{ fn go(&self) {{}} }} }}\npub fn f(s: S{i}) {{ s.go(); }}\n", n = i + 1)));
        }
        let files: Vec<(&str, &str)> = files.iter().map(|(p, s)| (p.as_str(), s.as_str())).collect();
        let g = Graph::of(&files).await;
        g.callers("src/m0.rs::k::S0::go").await;
    }

    #[tokio::test]
    async fn jsx_files_are_read_as_javascript() {
        let g = Graph::of(&[
            ("src/api.js", "export function load() {}\n"),
            ("src/App.jsx", "import { load } from './api'\nexport const App = () => (\n  <ul onClick={() => load()}>{load()}</ul>\n)\n"),
            ("src/Page.jsx", "import { App } from './App'\nexport function Page() {\n  return App()\n}\n"),
        ]).await;
        assert_eq!(g.callers("src/api.js::load").await, (at(&["src/App.jsx:3"]), vec![]));
        assert_eq!(g.callers("src/App.jsx::App").await, (at(&["src/Page.jsx:3"]), vec![]));
    }

    #[tokio::test]
    async fn vue_components_and_what_they_call_are_found() {
        let g = Graph::of(&[
            ("src/api.ts", "export function load() {}\n"),
            ("src/Other.vue", "<script setup>\nfunction save() {}\n</script>\n"),
            ("src/Dialog.vue", "<template><b @click=\"save\">{{ load() }}</b></template>\n<script setup lang=\"ts\">\n\
                import { load } from './api'\nfunction save() { load() }\n</script>\n"),
            ("src/App.vue", "<template>\n <my-dialog/>\n</template>\n<script setup>\nimport MyDialog from './Dialog.vue'\n</script>\n"),
        ]).await;
        assert_eq!(g.callers("src/api.ts::load").await, (at(&["src/Dialog.vue:1", "src/Dialog.vue:4"]), vec![]));
        assert_eq!(g.callers("src/Dialog.vue::save").await, (at(&["src/Dialog.vue:1"]), vec![]));
        assert_eq!(g.callers("src/Other.vue::save").await, (vec![], vec![]));
        assert_eq!(g.callers("src/Dialog.vue::Dialog").await, (at(&["src/App.vue:2"]), vec![]));
    }

    #[tokio::test]
    async fn languages_without_scope_analysis_are_certain_only_for_unique_names() {
        let g = Graph::of(&[("a.go",
            "package a\ntype A struct{}\nfunc (a A) Get() {}\ntype B struct{}\nfunc (b B) Get() {}\nfunc solo() {}\nfunc run(a A) {\n\ta.Get()\n\tsolo()\n}\n")]).await;
        assert_eq!(g.callers("a.go::solo").await, (at(&["a.go:9"]), vec![]));
        assert_eq!(g.callers("a.go::Get").await, (vec![], at(&["a.go:8"])));
    }

    #[tokio::test]
    async fn a_graph_from_an_older_version_is_kept_and_marked_outdated() {
        let db = temp_db();
        rusqlite::Connection::open(&db).unwrap().execute_batch(
            "CREATE TABLE symbols (id TEXT PRIMARY KEY, path TEXT NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL,
                 start_line INTEGER NOT NULL DEFAULT 1, end_line INTEGER NOT NULL DEFAULT 1,
                 updated_at TEXT NOT NULL DEFAULT (datetime('now')));
             CREATE TABLE symbol_calls (caller_id TEXT NOT NULL, callee_name TEXT NOT NULL,
                 call_line INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (caller_id, callee_name));
             CREATE INDEX idx_calls_callee ON symbol_calls(callee_name);
             INSERT INTO symbols (id, path, name, kind) VALUES ('a.py::f', 'a.py', 'f', 'function');
             INSERT INTO symbol_calls VALUES ('b.py::g', 'f', 3);").unwrap();
        SqliteStore::new(db.clone()).unwrap();
        SqliteStore::new(db.clone()).unwrap(); // a second open changes nothing
        let g = Graph { store: SymbolGraphStore::new(db.clone()), db };

        assert!(g.store.is_outdated().await.unwrap());
        assert_eq!(g.callers("a.py::f").await.0, at(&["b.py:3"]));
        g.store.mark_current().await.unwrap();
        assert!(!g.store.is_outdated().await.unwrap());
    }
}
