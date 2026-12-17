//! Joins the per-file facts of `parser::scope` into "which definition does
//! this call reach?".
//!
//! Resolution happens at query time, from rows each file wrote about itself.
//! Storing resolved edges instead would be a little faster and quietly wrong:
//! moving a function would leave every caller in other, unchanged files
//! pointing at the old place.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

use super::symbol_graph::symbol_row;
use crate::parser::scope::{EXTERNAL, OPEN, UNKNOWN};
use crate::parser::{CallRef, Symbol};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    Certain,
    Possible,
    No,
}

/// What an expression stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Entity {
    /// A file of the project, used as a namespace.
    Module(String),
    /// A symbol id. Also names attributes, which have a type but no symbol.
    Symbol(String),
    /// Known to live outside the project.
    External,
    Unknown,
}

/// Where a call lands: the namespace or class its last member was looked up
/// on, and what was found there.
#[derive(Debug, Clone)]
struct Landing {
    owner: Entity,
    found: Entity,
}

impl Landing {
    fn at(found: Entity) -> Self {
        Self { owner: Entity::Unknown, found }
    }
}

/// Re-exports, aliases and inheritance chains longer than this are given up on
/// (they are usually cycles).
const MAX_DEPTH: usize = 16;

pub struct Resolver<'c> {
    conn: &'c Connection,
    landings: RefCell<HashMap<(String, String), Landing>>,
    name_counts: RefCell<HashMap<String, i64>>,
}

/// The file part of a symbol id. Paths never contain `::`.
fn path_of(id: &str) -> &str {
    id.split("::").next().unwrap_or(id)
}

impl<'c> Resolver<'c> {
    pub fn new(conn: &'c Connection) -> Self {
        Self { conn, landings: RefCell::default(), name_counts: RefCell::default() }
    }

    /// Does `call` reach `symbol`? Anything but `Certain` presumes that the call
    /// uses the symbol's name.
    pub fn reaches(&self, call: &CallRef, symbol: &Symbol) -> Result<Confidence> {
        let is_member = !symbol.container.is_empty() || symbol.kind == "method";
        let possible_if = |c: bool| if c { Confidence::Possible } else { Confidence::No };
        match call.target.as_str() {
            // No scope analysis for this language: a name with one definition
            // is taken at its word, a shared one is not.
            "" => Ok(if self.definitions_of(&symbol.name)? == 1 { Confidence::Certain } else { Confidence::Possible }),
            EXTERNAL => Ok(Confidence::No),
            UNKNOWN => Ok(possible_if(is_member)),
            OPEN => Ok(possible_if(!is_member)),
            target => {
                let landing = self.land(path_of(&call.caller_id), target, 0)?;
                if landing.found == Entity::Symbol(symbol.id.clone()) {
                    return Ok(Confidence::Certain);
                }
                // A call through a base class or interface may be dispatched
                // to an override.
                if let Entity::Symbol(owner) = &landing.owner {
                    if !symbol.container.is_empty() && self.inherits(&symbol.container, owner)? {
                        return Ok(Confidence::Possible);
                    }
                }
                let through_object = target.split_once('|').is_some_and(|(_, c)| c.contains('.'));
                Ok(possible_if(landing.found == Entity::Unknown && (is_member || !through_object)))
            }
        }
    }

    /// The definition `call` reaches, when there is exactly one answer.
    pub fn definition(&self, call: &CallRef) -> Result<Option<Symbol>> {
        match call.target.as_str() {
            "" => {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT id, path, name, kind, start_line, end_line, container FROM symbols WHERE name = ?1 LIMIT 2")?;
                let mut hits: Vec<Symbol> = stmt.query_map([&call.callee_name], symbol_row)?.collect::<rusqlite::Result<_>>()?;
                Ok(if hits.len() == 1 { hits.pop() } else { None })
            }
            EXTERNAL | UNKNOWN | OPEN => Ok(None),
            target => match self.land(path_of(&call.caller_id), target, 0)?.found {
                Entity::Symbol(id) => self.symbol(&id),
                _ => Ok(None),
            },
        }
    }

    /// Other names `name` is called by: `export { name as other }`, and
    /// whatever importers call a default export.
    pub fn aliases(&self, name: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT DISTINCT subject FROM symbol_facts WHERE kind = 'import' AND leaf = ?1 AND subject NOT IN (?2, '*')")?;
        let mut renamed = |leaf: &str| -> Result<Vec<String>> {
            Ok(stmt.query_map([leaf, name], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
        };
        let mut names = renamed(name)?;
        if let Some(i) = names.iter().position(|n| n == "default") {
            names.swap_remove(i);
            names.extend(renamed("default")?);
        }
        names.sort();
        names.dedup();
        Ok(names)
    }

    fn symbol(&self, id: &str) -> Result<Option<Symbol>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, path, name, kind, start_line, end_line, container FROM symbols WHERE id = ?1")?;
        Ok(stmt.query_row([id], symbol_row).optional()?)
    }

    fn definitions_of(&self, name: &str) -> Result<i64> {
        if let Some(n) = self.name_counts.borrow().get(name) {
            return Ok(*n);
        }
        let n = self.conn.prepare_cached("SELECT COUNT(*) FROM symbols WHERE name = ?1")?.query_row([name], |r| r.get(0))?;
        self.name_counts.borrow_mut().insert(name.to_string(), n);
        Ok(n)
    }

    fn facts(&self, kind: &str, subject: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached("SELECT target FROM symbol_facts WHERE kind = ?1 AND subject = ?2")?;
        let rows = stmt.query_map([kind, subject], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn imports(&self, path: &str, name: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT target FROM symbol_facts WHERE path = ?1 AND kind = 'import' AND subject = ?2")?;
        let rows = stmt.query_map([path, name], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ─── Targets ─────────────────────────────────────────────────────────────

    /// Follow a target written in file `path`.
    fn land(&self, path: &str, target: &str, depth: usize) -> Result<Landing> {
        if depth > MAX_DEPTH {
            return Ok(Landing::at(Entity::Unknown));
        }
        let key = (path.to_string(), target.to_string());
        if let Some(hit) = self.landings.borrow().get(&key) {
            return Ok(hit.clone());
        }

        let (root, chain) = target.split_once('|').unwrap_or((target, ""));
        let mut segments = chain.split('.').filter(|s| !s.is_empty()).peekable();
        let mut landing = if let Some(id) = root.strip_prefix("s@") {
            let class = format!("{path}::{id}");
            match segments.next() {
                Some(name) => self.in_bases(&class, name, depth + 1)?,
                None => Landing::at(Entity::Unknown),
            }
        } else if let Some(id) = root.strip_prefix('@') {
            Landing::at(Entity::Symbol(format!("{path}::{id}")))
        } else if let Some(module) = root.strip_prefix("m:") {
            Landing::at(self.module(path, module)?)
        } else {
            Landing::at(if root == EXTERNAL { Entity::External } else { Entity::Unknown })
        };
        while let Some(name) = segments.next() {
            landing = self.step(&landing.found, name, depth + 1)?;
            // A member nobody declared has an unknown type; only the callee
            // itself may be reported as "not there".
            if landing.found == Entity::External && segments.peek().is_some() && landing.owner != Entity::External {
                landing.found = Entity::Unknown;
            }
        }

        self.landings.borrow_mut().insert(key, landing.clone());
        Ok(landing)
    }

    /// Look `name` up on an entity: in a module, on a class, or on the type of
    /// a variable, attribute or function result.
    fn step(&self, on: &Entity, name: &str, depth: usize) -> Result<Landing> {
        if depth > MAX_DEPTH {
            return Ok(Landing::at(Entity::Unknown));
        }
        match on {
            Entity::Module(path) => Ok(Landing { owner: on.clone(), found: self.in_module(path, name, depth + 1)? }),
            Entity::Symbol(id) if self.is_class(id)? => self.on_class(id, name, depth + 1),
            Entity::Symbol(id) => {
                let ty = self.type_of(id, depth + 1)?;
                self.step(&ty, name, depth + 1)
            }
            other => Ok(Landing { owner: other.clone(), found: other.clone() }),
        }
    }

    fn is_class(&self, id: &str) -> Result<bool> {
        let kind: Option<String> = self.conn.prepare_cached("SELECT kind FROM symbols WHERE id = ?1")?
            .query_row([id], |r| r.get(0)).optional()?;
        Ok(kind.is_some_and(|k| matches!(k.as_str(), "class" | "interface" | "struct" | "trait" | "object")))
    }

    fn is_defined(&self, id: &str) -> Result<bool> {
        Ok(self.conn.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM symbols WHERE id = ?1)
                 OR EXISTS (SELECT 1 FROM symbol_facts WHERE kind = 'type' AND subject = ?1)")?
            .query_row([id], |r| r.get(0))?)
    }

    fn on_class(&self, class: &str, name: &str, depth: usize) -> Result<Landing> {
        let id = format!("{class}::{name}");
        let owner = Entity::Symbol(class.to_string());
        if self.is_defined(&id)? {
            return Ok(Landing { owner, found: Entity::Symbol(id) });
        }
        Ok(Landing { owner, found: self.in_bases(class, name, depth + 1)?.found })
    }

    fn in_bases(&self, class: &str, name: &str, depth: usize) -> Result<Landing> {
        let mut result = Entity::External;
        if depth <= MAX_DEPTH {
            for base in self.facts("base", class)? {
                match self.land(path_of(class), &base, depth + 1)?.found {
                    Entity::Symbol(b) if b != class && self.is_class(&b)? => {
                        let hit = self.on_class(&b, name, depth + 1)?;
                        match hit.found {
                            Entity::Symbol(_) => return Ok(hit),
                            Entity::Unknown => result = Entity::Unknown,
                            _ => {}
                        }
                    }
                    Entity::External => {}
                    _ => result = Entity::Unknown,
                }
            }
        }
        Ok(Landing::at(result))
    }

    fn type_of(&self, id: &str, depth: usize) -> Result<Entity> {
        if depth > MAX_DEPTH {
            return Ok(Entity::Unknown);
        }
        let targets = self.facts("type", id)?;
        let mut hit = None;
        for t in &targets {
            match self.land(path_of(id), t, depth + 1)?.found {
                Entity::External => {}
                e if hit.as_ref().is_some_and(|h| *h != e) => return Ok(Entity::Unknown),
                e => hit = Some(e),
            }
        }
        Ok(hit.unwrap_or(if targets.is_empty() { Entity::Unknown } else { Entity::External }))
    }

    /// Is `class` a (transitive) subclass or implementation of `base`?
    fn inherits(&self, class: &str, base: &str) -> Result<bool> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut open = vec![class.to_string()];
        while let Some(c) = open.pop() {
            if !seen.insert(c.clone()) {
                continue;
            }
            for target in self.facts("base", &c)? {
                if let Entity::Symbol(b) = self.land(path_of(&c), &target, 0)?.found {
                    if b == base {
                        return Ok(true);
                    }
                    open.push(b);
                }
            }
        }
        Ok(false)
    }

    // ─── Modules ─────────────────────────────────────────────────────────────

    fn in_module(&self, path: &str, name: &str, depth: usize) -> Result<Entity> {
        if depth > MAX_DEPTH {
            return Ok(Entity::Unknown);
        }
        for target in self.imports(path, name)? {
            // `export { x as default }` in a file that does not define `x`.
            if target != format!("@{name}") {
                return Ok(self.land(path, &target, depth + 1)?.found);
            }
        }
        let id = format!("{path}::{name}");
        if self.is_defined(&id)? {
            return Ok(Entity::Symbol(id));
        }
        for star in self.imports(path, "*")? {
            if let Entity::Module(m) = self.land(path, &star, depth + 1)?.found {
                let found = self.in_module(&m, name, depth + 1)?;
                if matches!(found, Entity::Symbol(_) | Entity::Module(_)) {
                    return Ok(found);
                }
            }
        }
        if let Some(package) = path.strip_suffix("__init__.py") {
            if let Some(file) = self.python_file(package, name)? {
                return Ok(Entity::Module(file));
            }
        }
        Ok(Entity::Unknown)
    }

    fn file_exists(&self, path: &str) -> Result<bool> {
        Ok(self.conn.prepare_cached("SELECT EXISTS (SELECT 1 FROM tree_nodes WHERE path = ?1)")?
            .query_row([path], |r| r.get(0))?)
    }

    /// The single project file ending in one of `tails`, if there is just one.
    fn file_ending(&self, tails: &[String]) -> Result<Option<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT path FROM tree_nodes WHERE substr(path, -length(?1)) = ?1 LIMIT 2")?;
        for tail in tails {
            let mut hits: Vec<String> = stmt.query_map(params![format!("/{tail}")], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            if hits.len() == 1 {
                return Ok(hits.pop());
            }
        }
        Ok(None)
    }

    /// The file an import in `importer` refers to.
    fn module(&self, importer: &str, module: &str) -> Result<Entity> {
        if importer.ends_with(".py") || importer.ends_with(".pyi") {
            self.python_module(importer, module)
        } else {
            self.js_module(importer, module)
        }
    }

    fn python_file(&self, dir: &str, module: &str) -> Result<Option<String>> {
        let stem = format!("{dir}{}", module.replace('.', "/"));
        let candidates = if module.is_empty() {
            vec![format!("{dir}__init__.py")]
        } else {
            vec![format!("{stem}/__init__.py"), format!("{stem}.py"), format!("{stem}.pyi")]
        };
        for c in candidates {
            if self.file_exists(&c)? {
                return Ok(Some(c));
            }
        }
        Ok(None)
    }

    fn python_module(&self, importer: &str, module: &str) -> Result<Entity> {
        let mut dir = importer.rsplit_once('/').map_or(String::new(), |(d, _)| format!("{d}/"));
        let up = |d: &str| d.trim_end_matches('/').rsplit_once('/').map_or(String::new(), |(p, _)| format!("{p}/"));

        let dots = module.len() - module.trim_start_matches('.').len();
        if dots > 0 {
            for _ in 1..dots {
                dir = up(&dir);
            }
            return Ok(self.python_file(&dir, &module[dots..])?.map_or(Entity::Unknown, Entity::Module));
        }
        // An absolute import starts at some directory above the importer, or at
        // a source root next to one — never inside a package: `import json` in
        // `flask/app.py` is not `flask/json`.
        loop {
            let in_package = self.file_exists(&format!("{dir}__init__.py"))?;
            for root in ["", "src/", "lib/", "python/"].into_iter().filter(|_| !in_package) {
                if let Some(f) = self.python_file(&format!("{dir}{root}"), module)? {
                    return Ok(Entity::Module(f));
                }
            }
            if dir.is_empty() {
                break;
            }
            dir = up(&dir);
        }
        // A top-level package of that name somewhere else in the project may be
        // on the path at run time; a subpackage cannot be meant.
        let top = format!("{}/__init__.py", module.split('.').next().unwrap_or(module));
        Ok(match self.file_ending(std::slice::from_ref(&top))? {
            Some(f) if !self.file_exists(&format!("{}__init__.py", f.strip_suffix(&top).unwrap_or("")))? => Entity::Unknown,
            _ => Entity::External,
        })
    }

    fn js_module(&self, importer: &str, module: &str) -> Result<Entity> {
        const SUFFIXES: [&str; 12] = [
            "", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".vue", ".d.ts",
            "/index.ts", "/index.tsx", "/index.js", "/index.mjs",
        ];
        // `./x.js` is how TypeScript refers to `./x.ts`.
        let stem = [".js", ".mjs", ".jsx"].iter().find_map(|e| module.strip_suffix(e));
        let spellings = || std::iter::once(module).chain(stem);

        if module.starts_with('.') {
            let dir = importer.rsplit_once('/').map_or("", |(d, _)| d);
            for spelling in spellings() {
                let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
                for p in spelling.split('/') {
                    match p {
                        "" | "." => {}
                        ".." => { parts.pop(); }
                        p => parts.push(p),
                    }
                }
                let base = parts.join("/");
                for suffix in SUFFIXES {
                    let file = if base.is_empty() { suffix.trim_start_matches('/').to_string() } else { format!("{base}{suffix}") };
                    if self.file_exists(&file)? {
                        return Ok(Entity::Module(file));
                    }
                }
            }
            return Ok(Entity::Unknown);
        }
        // Path aliases: what they map to is configuration we do not read, but
        // the rest of the path is usually enough to find the file.
        let alias = ["@/", "~/", "~~/", "@@/", "#/", "$lib/"].iter().find_map(|a| module.strip_prefix(a));
        if let Some(tail) = alias.or_else(|| module.starts_with("src/").then_some(module)) {
            let tails: Vec<String> = SUFFIXES.iter().map(|s| format!("{tail}{s}")).collect();
            return Ok(self.file_ending(&tails)?.map_or(Entity::Unknown, Entity::Module));
        }
        // `@scope/x` and `#x` may be workspace packages or custom aliases.
        Ok(if module.starts_with(['@', '#', '~']) { Entity::Unknown } else { Entity::External })
    }
}
