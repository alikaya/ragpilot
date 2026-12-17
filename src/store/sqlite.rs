use anyhow::{Context, Result};
use rusqlite::Connection;
use std::path::{Path, PathBuf};

/// Thin wrapper around a SQLite file path. Opens a new WAL-mode connection
/// per operation — cheap and safe for our async + tokio context.
pub struct SqliteStore {
    pub db_path: PathBuf,
}

impl SqliteStore {
    pub fn new(db_path: PathBuf) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Cannot create dir {}", parent.display()))?;
        }
        let store = Self { db_path };
        store.init_schema()?;
        Ok(store)
    }

    pub fn conn(&self) -> Result<Connection> {
        let conn = Connection::open(&self.db_path)
            .with_context(|| format!("SQLite open: {}", self.db_path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA foreign_keys=ON;"
        )?;
        Ok(conn)
    }

    fn init_schema(&self) -> Result<()> {
        let conn = self.conn()?;
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch(GRAPH_SCHEMA)?;

        // Databases written before 0.12 lack these columns. Their rows are
        // kept (and matched by name) until the next refresh replaces them.
        let lacks = |table: &str, column: &str| conn.query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
            [table, column], |r| r.get::<_, bool>(0),
        );
        if lacks("symbols", "container")? {
            conn.execute_batch("ALTER TABLE symbols ADD COLUMN container TEXT NOT NULL DEFAULT ''")?;
        }
        if lacks("symbol_calls", "target")? {
            // `target` is part of the key, so the table has to be rebuilt.
            conn.execute_batch(&format!(
                "BEGIN IMMEDIATE;
                 ALTER TABLE symbol_calls RENAME TO symbol_calls_old;
                 {GRAPH_SCHEMA}
                 INSERT INTO symbol_calls (caller_id, callee_name, call_line)
                     SELECT caller_id, callee_name, call_line FROM symbol_calls_old;
                 DROP TABLE symbol_calls_old;
                 {GRAPH_SCHEMA}
                 COMMIT;"))?;
        }
        Ok(())
    }
}

/// Version of what the parser writes into the symbol graph, kept in
/// `PRAGMA user_version`. Raise it when a parser change makes the rows of
/// unchanged files worth recomputing: the next index run then re-parses every
/// file, without embedding anything again.
pub const GRAPH_VERSION: i64 = 2;

const GRAPH_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS symbols (
    id          TEXT PRIMARY KEY,
    path        TEXT NOT NULL,
    name        TEXT NOT NULL,
    kind        TEXT NOT NULL,
    start_line  INTEGER NOT NULL DEFAULT 1,
    end_line    INTEGER NOT NULL DEFAULT 1,
    updated_at  TEXT NOT NULL DEFAULT (datetime('now')),
    container   TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_symbols_name ON symbols(name);
CREATE INDEX IF NOT EXISTS idx_symbols_path ON symbols(path);

-- Where callee_name comes from is described by target (parser/scope.rs).
CREATE TABLE IF NOT EXISTS symbol_calls (
    caller_id   TEXT NOT NULL,
    callee_name TEXT NOT NULL,
    call_line   INTEGER NOT NULL DEFAULT 0,
    target      TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (caller_id, callee_name, call_line, target)
);
CREATE INDEX IF NOT EXISTS idx_calls_callee ON symbol_calls(callee_name);

CREATE TABLE IF NOT EXISTS symbol_imports (
    importer    TEXT NOT NULL,
    from_module TEXT NOT NULL,
    symbol_name TEXT NOT NULL,
    PRIMARY KEY (importer, from_module, symbol_name)
);
CREATE INDEX IF NOT EXISTS idx_imports_module ON symbol_imports(from_module);

-- What a file contributes to call resolution. kind: 'import' | 'type' | 'base' …
-- ('package' belongs to the project: its path is empty, its target is JSON);
-- subject is a local name for imports, a symbol id otherwise. leaf is the last
-- name in target, to find what a definition is renamed to.
CREATE TABLE IF NOT EXISTS symbol_facts (
    path        TEXT NOT NULL,
    kind        TEXT NOT NULL,
    subject     TEXT NOT NULL,
    target      TEXT NOT NULL,
    leaf        TEXT NOT NULL,
    PRIMARY KEY (path, kind, subject, target)
);
CREATE INDEX IF NOT EXISTS idx_facts_subject ON symbol_facts(kind, subject);
CREATE INDEX IF NOT EXISTS idx_facts_leaf ON symbol_facts(kind, leaf);
";

const SCHEMA: &str = "
-- ProjectTree
CREATE TABLE IF NOT EXISTS tree_nodes (
    path        TEXT PRIMARY KEY,
    parent      TEXT,
    node_type   TEXT NOT NULL DEFAULT 'file',
    language    TEXT NOT NULL DEFAULT '',
    size_bytes  INTEGER NOT NULL DEFAULT 0,
    hash        TEXT NOT NULL DEFAULT '',
    depth       INTEGER NOT NULL DEFAULT 0,
    updated_at  TEXT NOT NULL DEFAULT (datetime('now'))
);
CREATE INDEX IF NOT EXISTS idx_tree_parent ON tree_nodes(parent);

-- ImpactIndex: reverse deps (who imports what from where)
CREATE TABLE IF NOT EXISTS dependents (
    imported_path   TEXT NOT NULL,
    dependent_path  TEXT NOT NULL,
    PRIMARY KEY (imported_path, dependent_path)
);
CREATE INDEX IF NOT EXISTS idx_dep_imported ON dependents(imported_path);
";

/// Open a connection to a db at `path` — helper used by the per-store modules.
pub fn open_conn(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;"
    )?;
    Ok(conn)
}
