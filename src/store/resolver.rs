//! Joins the per-file facts of `parser::scope` into "which definition does
//! this call reach?".
//!
//! Resolution happens at query time, from rows each file wrote about itself.
//! Storing resolved edges instead would be a little faster and quietly wrong:
//! moving a function would leave every caller in other, unchanged files
//! pointing at the old place.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

use super::rust_std::{self, Wrapper};
use super::symbol_graph::symbol_row;
use crate::parser::js_package::{package_name, Package};
use crate::parser::rust_scope::{GENERIC_RESULT, MACRO};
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
pub enum Entity {
    /// A file of the project, used as a namespace.
    Module(String),
    /// A symbol id. Also names attributes, which have a type but no symbol.
    Symbol(String),
    /// A value of a standard wrapper type (Rust only).
    Wrapped(Wrapper, Box<Entity>),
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
    /// What the chain goes on with. Differs from `found` for methods outside
    /// the project whose result is known: `foos.first()` is not a definition
    /// of ours, yet what it returns is a `Foo`.
    value: Entity,
}

impl Landing {
    fn at(found: Entity) -> Self {
        Self::on(Entity::Unknown, found)
    }

    fn on(owner: Entity, found: Entity) -> Self {
        Self { owner, value: found.clone(), found }
    }

    fn outside(owner: &Entity, value: Entity) -> Self {
        Self { owner: owner.clone(), found: Entity::External, value }
    }
}

/// Re-exports, aliases and inheritance chains longer than this are given up on
/// (they are usually cycles).
const MAX_DEPTH: usize = 16;

/// Kind of the facts that hold the project's `package.json` files.
pub(super) const PACKAGE: &str = "package";

const JS_SUFFIXES: [&str; 12] = [
    "", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".vue", ".d.ts",
    "/index.ts", "/index.tsx", "/index.js", "/index.mjs",
];

/// How many searches for `impl` blocks may be under way inside one another.
const MAX_IMPL_SEARCHES: usize = 4;

pub struct Resolver<'c> {
    conn: &'c Connection,
    landings: RefCell<HashMap<(String, String), Landing>>,
    name_counts: RefCell<HashMap<String, i64>>,
    impl_blocks: RefCell<HashMap<String, Vec<String>>>,
    /// Rust module lookups under way: glob imports often go in circles.
    looking: RefCell<HashSet<(String, String)>>,
    impl_searches: Cell<usize>,
}

fn is_class(kind: &str) -> bool {
    matches!(kind, "class" | "interface" | "struct" | "enum" | "trait" | "object")
}

/// The file part of a symbol id. Paths never contain `::`.
fn path_of(id: &str) -> &str {
    id.split("::").next().unwrap_or(id)
}

fn is_rust(path: &str) -> bool {
    path.ends_with(".rs")
}

/// The id a symbol would have if it were the only one of its name there.
fn plain_id(symbol: &Symbol) -> String {
    let marker = format!("::L{}::{}", symbol.start_line, symbol.name);
    match symbol.id.strip_suffix(&marker) {
        Some(prefix) => format!("{prefix}::{}", symbol.name),
        None => symbol.id.clone(),
    }
}

impl<'c> Resolver<'c> {
    pub fn new(conn: &'c Connection) -> Self {
        Self {
            conn,
            landings: RefCell::default(),
            name_counts: RefCell::default(),
            impl_blocks: RefCell::default(),
            looking: RefCell::default(),
            impl_searches: Cell::default(),
        }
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
            EXTERNAL => Ok(possible_if(is_member && self.extends_others(symbol)?)),
            MACRO if symbol.kind != "macro" => Ok(Confidence::No),
            MACRO => Ok(if self.macros_called(&symbol.name)? == 1 { Confidence::Certain } else { Confidence::Possible }),
            _ if symbol.kind == "macro" => Ok(Confidence::No),
            UNKNOWN => Ok(possible_if(is_member)),
            OPEN => Ok(possible_if(!is_member)),
            target => {
                let landing = self.land(path_of(&call.caller_id), target, 0)?;
                if landing.found == Entity::Symbol(symbol.id.clone()) {
                    return Ok(if self.has_twin(symbol)? { Confidence::Possible } else { Confidence::Certain });
                }
                // `impl From<A> for X` and `impl From<B> for X`.
                if is_rust(&symbol.path) && landing.found == Entity::Symbol(plain_id(symbol)) {
                    return Ok(Confidence::Possible);
                }
                // A call through a base class or interface may be dispatched
                // to an override.
                if let Entity::Symbol(owner) = &landing.owner {
                    if !symbol.container.is_empty() && self.inherits(&symbol.container, owner)? {
                        return Ok(Confidence::Possible);
                    }
                }
                if landing.found == Entity::External && is_member && self.extends_others(symbol)? {
                    return Ok(Confidence::Possible);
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
            EXTERNAL | UNKNOWN | OPEN | MACRO => Ok(None),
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
        // `return { shut: close }`
        let mut stmt = self.conn.prepare_cached(
            "SELECT DISTINCT subject FROM symbol_facts WHERE kind = 'type' AND leaf = ?1 AND subject GLOB '*::([0-9]*)::[^=]*'")?;
        for subject in stmt.query_map([name], |r| r.get::<_, String>(0))? {
            names.extend(subject?.rsplit("::").next().filter(|n| *n != name).map(String::from));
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

    /// Is this the method of a trait of ours implemented for a type that is
    /// not ours? A call on such a type may be meant for it.
    fn extends_others(&self, symbol: &Symbol) -> Result<bool> {
        if !is_rust(&symbol.path) || symbol.container.is_empty() {
            return Ok(false);
        }
        for target in self.facts("impl", &symbol.container)? {
            if matches!(self.land(&symbol.path, &target, 0)?.value, Entity::Symbol(_)) {
                return Ok(false);
            }
        }
        for base in self.facts("base", &symbol.container)? {
            if let Entity::Symbol(t) = self.land(&symbol.path, &base, 0)?.value {
                if !self.facts("impl", &symbol.container)?.is_empty() && self.is_defined(&format!("{t}::{}", symbol.name))? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn macros_called(&self, name: &str) -> Result<i64> {
        Ok(self.conn.prepare_cached("SELECT COUNT(*) FROM symbols WHERE name = ?1 AND kind = 'macro'")?
            .query_row([name], |r| r.get(0))?)
    }

    /// Rust has no overloads: definitions of one name in one place are the
    /// same method of different trait impls, or variants under `#[cfg]`, and
    /// which of them a call means is not known.
    fn has_twin(&self, symbol: &Symbol) -> Result<bool> {
        if !is_rust(&symbol.path) {
            return Ok(false);
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, path, name, kind, start_line, end_line, container FROM symbols WHERE path = ?1 AND name = ?2 AND id <> ?3")?;
        let others: Vec<Symbol> = stmt.query_map(params![symbol.path, symbol.name, symbol.id], symbol_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(others.iter().any(|o| o.kind == symbol.kind && plain_id(o) == plain_id(symbol)))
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

        // An answer found half-way round a circle of imports is not final.
        let settled = self.looking.borrow().is_empty();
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
        let rust = is_rust(path);
        while let Some(name) = segments.next() {
            let on = landing.value;
            landing = match name {
                "[" => Landing::at(Entity::Wrapped(Wrapper::One, Box::new(on.clone()))),
                "{" => Landing::at(Entity::Wrapped(Wrapper::Map, Box::new(on.clone()))),
                "~" => Landing::at(Entity::Wrapped(Wrapper::Guard, Box::new(on.clone()))),
                _ => self.step(&on, name, depth + 1)?,
            };
            // `search::run` where the module has a function `search` as well.
            if let (true, Entity::Module(file), Entity::Symbol(_), Some(next)) = (rust, &on, &landing.found, segments.peek()) {
                if let Some(child) = self.rust_child(file, name)? {
                    if matches!(self.in_rust_module(&child, "", next, depth + 1)?, Entity::Symbol(_) | Entity::Module(_)) {
                        landing.value = Entity::Module(child);
                    }
                }
            }
            if segments.peek().is_none() || landing.value != Entity::External {
                continue;
            }
            // A member nobody declared has an unknown type; only the callee
            // itself may be reported as "not there".
            if landing.owner != Entity::External || rust && GENERIC_RESULT.contains(&name) {
                landing.value = Entity::Unknown;
            }
        }

        if settled {
            self.landings.borrow_mut().insert(key, landing.clone());
        }
        Ok(landing)
    }

    /// Look `name` up on an entity: in a module, on a class, or on the type of
    /// a variable, attribute or function result.
    fn step(&self, on: &Entity, name: &str, depth: usize) -> Result<Landing> {
        if depth > MAX_DEPTH {
            return Ok(Landing::at(Entity::Unknown));
        }
        if name.starts_with('$') {
            // What a function calls its closure argument with.
            return Ok(Landing::at(match on {
                Entity::Symbol(id) if self.is_typed(&format!("{id}::{name}"))? => Entity::Symbol(format!("{id}::{name}")),
                _ => Entity::Unknown,
            }));
        }
        if name == "^" {
            return Ok(Landing::at(match on {
                Entity::Symbol(id) if self.is_class(id)? => {
                    let output = format!("{id}::Output");
                    if self.is_typed(&output)? { self.type_of(&output, depth + 1)? } else { on.clone() }
                }
                Entity::Symbol(id) => {
                    let ty = self.type_of(id, depth + 1)?;
                    return self.step(&ty, name, depth + 1);
                }
                other => other.clone(),
            }));
        }
        match on {
            Entity::Module(path) => Ok(Landing::on(on.clone(), self.in_module(path, name, depth + 1)?)),
            Entity::Wrapped(with, inner) => match rust_std::on_wrapper(*with, inner, name) {
                Some(value) => Ok(Landing::outside(on, value)),
                None => self.step(inner, name, depth + 1),
            },
            Entity::Symbol(id) => {
                let kind = self.kind_of(id)?;
                match kind.as_deref() {
                    Some(k) if is_class(k) => return self.on_class(id, name, depth + 1),
                    Some("module") if is_rust(path_of(id)) => {
                        let (path, module) = id.split_once("::").unwrap_or((id, ""));
                        return Ok(Landing::on(on.clone(), self.in_rust_module(path, module, name, depth + 1)?));
                    }
                    // Fields of an enum variant, elements of a tuple.
                    None if is_rust(path_of(id)) && self.is_typed(&format!("{id}::{name}"))? => {
                        return Ok(Landing::on(on.clone(), Entity::Symbol(format!("{id}::{name}"))));
                    }
                    // `return { save, user: new User() }`
                    None if !is_rust(path_of(id)) && id.contains("::(") => {
                        let field = format!("{id}::={name}");
                        return match self.facts("type", &format!("{id}::{name}"))?.first() {
                            Some(function) => self.land(path_of(id), function, depth + 1),
                            None if self.is_typed(&field)? => Ok(Landing::outside(on, self.type_of(&field, depth + 1)?)),
                            None => Ok(Landing::at(Entity::Unknown)),
                        };
                    }
                    _ => {}
                }
                let ty = self.type_of(id, depth + 1)?;
                self.step(&ty, name, depth + 1)
            }
            other => Ok(Landing::on(other.clone(), other.clone())),
        }
    }

    fn kind_of(&self, id: &str) -> Result<Option<String>> {
        Ok(self.conn.prepare_cached("SELECT kind FROM symbols WHERE id = ?1")?
            .query_row([id], |r| r.get(0)).optional()?)
    }

    fn is_class(&self, id: &str) -> Result<bool> {
        Ok(self.kind_of(id)?.is_some_and(|k| is_class(&k)))
    }

    fn is_typed(&self, id: &str) -> Result<bool> {
        Ok(self.conn.prepare_cached("SELECT EXISTS (SELECT 1 FROM symbol_facts WHERE kind = 'type' AND subject = ?1)")?
            .query_row([id], |r| r.get(0))?)
    }

    fn is_defined(&self, id: &str) -> Result<bool> {
        Ok(self.conn.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM symbols WHERE id = ?1)
                 OR EXISTS (SELECT 1 FROM symbol_facts WHERE kind = 'type' AND subject = ?1)")?
            .query_row([id], |r| r.get(0))?)
    }

    fn on_class(&self, class: &str, name: &str, depth: usize) -> Result<Landing> {
        let owner = Entity::Symbol(class.to_string());
        let mut places = vec![class.to_string()];
        if is_rust(path_of(class)) {
            places.extend(self.impls_elsewhere(class)?);
        }
        for place in &places {
            let id = format!("{place}::{name}");
            if self.is_defined(&id)? {
                return Ok(Landing::on(owner, Entity::Symbol(id)));
            }
        }
        let mut found = Entity::External;
        for place in &places {
            match self.in_bases(place, name, depth + 1)?.found {
                Entity::External => {}
                Entity::Unknown => found = Entity::Unknown,
                hit => return Ok(Landing::on(owner, hit)),
            }
        }
        if is_rust(path_of(class)) {
            let target = format!("{class}::Target");
            if name != "Target" && self.is_typed(&target)? {
                let inner = self.type_of(&target, depth + 1)?;
                return self.step(&inner, name, depth + 1);
            }
            let item = format!("{class}::Item");
            if name != "Item" && self.is_typed(&item)? {
                let each = self.type_of(&item, depth + 1)?;
                return self.step(&Entity::Wrapped(Wrapper::One, Box::new(each)), name, depth + 1);
            }
            if found == Entity::External && rust_std::returns_self(name) {
                return Ok(Landing::outside(&owner, owner.clone()));
            }
        }
        Ok(Landing::on(owner, found))
    }

    /// Where the methods of a Rust type defined as `class` are, apart from the
    /// `impl` blocks next to it.
    fn impls_elsewhere(&self, class: &str) -> Result<Vec<String>> {
        if let Some(hit) = self.impl_blocks.borrow().get(class) {
            return Ok(hit.clone());
        }
        // What an `impl` is for may depend on other `impl`s. Each starts a new
        // search, so the depth of one does not bound a chain of them.
        if self.impl_searches.get() >= MAX_IMPL_SEARCHES {
            return Ok(Vec::new());
        }
        self.impl_searches.set(self.impl_searches.get() + 1);
        let found = self.find_impls(class);
        self.impl_searches.set(self.impl_searches.get() - 1);
        found
    }

    fn find_impls(&self, class: &str) -> Result<Vec<String>> {
        // Against asking again while an answer is being worked out.
        self.impl_blocks.borrow_mut().insert(class.to_string(), Vec::new());
        let leaf = class.rsplit("::").next().unwrap_or(class);
        let rows: Vec<(String, String)> = self.conn
            .prepare_cached("SELECT subject, target FROM symbol_facts WHERE kind = 'impl' AND leaf = ?1")?
            .query_map([leaf], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut out = Vec::new();
        for (subject, target) in rows {
            if subject != class && self.land(path_of(&subject), &target, 0)?.value == Entity::Symbol(class.to_string()) {
                out.push(subject);
            }
        }
        self.impl_blocks.borrow_mut().insert(class.to_string(), out.clone());
        Ok(out)
    }

    fn in_bases(&self, class: &str, name: &str, depth: usize) -> Result<Landing> {
        let mut result = Entity::External;
        if depth <= MAX_DEPTH {
            for base in self.facts("base", class)? {
                match self.land(path_of(class), &base, depth + 1)?.value {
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
            match self.land(path_of(id), t, depth + 1)?.value {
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
                if let Entity::Symbol(b) = self.land(path_of(&c), &target, 0)?.value {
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
        if is_rust(path) {
            return self.in_rust_module(path, "", name, depth);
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
        if is_rust(importer) {
            self.rust_root(importer, module)
        } else if importer.ends_with(".py") || importer.ends_with(".pyi") {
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

    /// The file an import of the project path `base` loads.
    fn js_file(&self, base: &str) -> Result<Option<String>> {
        // `./x.js` is how TypeScript refers to `./x.ts`.
        let stem = [".js", ".mjs", ".jsx"].iter().find_map(|e| base.strip_suffix(e));
        for base in std::iter::once(base).chain(stem) {
            for suffix in JS_SUFFIXES {
                let file = if base.is_empty() { suffix.trim_start_matches('/').to_string() } else { format!("{base}{suffix}") };
                if self.file_exists(&file)? {
                    return Ok(Some(file));
                }
            }
        }
        Ok(None)
    }

    /// The file a package of this project means by `module`. `None` if no
    /// package here has that name.
    fn own_package(&self, module: &str) -> Result<Option<Entity>> {
        let manifests = self.facts(PACKAGE, package_name(module))?;
        if manifests.is_empty() {
            return Ok(None);
        }
        let mut found = HashSet::new();
        for package in manifests.iter().filter_map(|m| serde_json::from_str::<Package>(m).ok()) {
            for file in package.files(module) {
                if let Some(file) = self.js_file(&file)? {
                    found.insert(file);
                    break;
                }
            }
        }
        let mut found = found.into_iter();
        // The code is in the project even when it cannot be told where.
        Ok(Some(match (found.next(), found.next()) {
            (Some(file), None) => Entity::Module(file),
            _ => Entity::Unknown,
        }))
    }

    fn js_module(&self, importer: &str, module: &str) -> Result<Entity> {
        if module.starts_with('.') {
            let mut parts: Vec<&str> = importer.rsplit_once('/').map_or("", |(d, _)| d).split('/').filter(|p| !p.is_empty()).collect();
            for p in module.split('/') {
                match p {
                    "" | "." => {}
                    ".." => { parts.pop(); }
                    p => parts.push(p),
                }
            }
            return Ok(self.js_file(&parts.join("/"))?.map_or(Entity::Unknown, Entity::Module));
        }
        if let Some(entity) = self.own_package(module)? {
            return Ok(entity);
        }
        // Path aliases: what they map to is configuration we do not read, but
        // the rest of the path is usually enough to find the file.
        let alias = ["@/", "~/", "~~/", "@@/", "#/", "$lib/"].iter().find_map(|a| module.strip_prefix(a));
        if let Some(tail) = alias.or_else(|| module.starts_with("src/").then_some(module)) {
            let tails: Vec<String> = JS_SUFFIXES.iter().map(|s| format!("{tail}{s}")).collect();
            return Ok(self.file_ending(&tails)?.map_or(Entity::Unknown, Entity::Module));
        }
        // `@scope/x` and `#x` may be custom aliases.
        Ok(if module.starts_with(['@', '#', '~']) { Entity::Unknown } else { Entity::External })
    }

    // ─── Rust modules ────────────────────────────────────────────────────────

    /// `name` in a module: the file `path`, or the inline `module` in it.
    fn in_rust_module(&self, path: &str, module: &str, name: &str, depth: usize) -> Result<Entity> {
        let inner = if module.is_empty() { name.to_string() } else { format!("{module}::{name}") };
        let key = (path.to_string(), inner);
        if depth > MAX_DEPTH {
            return Ok(Entity::Unknown);
        }
        if !self.looking.borrow_mut().insert(key.clone()) {
            // `mod serve; pub use serve::serve;` asks for the module here.
            let file = if module.is_empty() { self.rust_child(path, name)? } else { None };
            return Ok(file.map_or(Entity::Unknown, Entity::Module));
        }
        let found = self.look_in_rust_module(path, module, name, &key.1, depth);
        self.looking.borrow_mut().remove(&key);
        found
    }

    fn look_in_rust_module(&self, path: &str, module: &str, name: &str, inner: &str, depth: usize) -> Result<Entity> {
        let id = format!("{path}::{inner}");
        let file = if module.is_empty() { self.rust_child(path, name)? } else { None };
        let kind = self.kind_of(&id)?;
        if kind.as_deref().is_some_and(|k| k != "module" && k != "impl") {
            return Ok(Entity::Symbol(id));
        }
        let mut outside = None;
        for target in self.imports(path, inner)? {
            match self.land(path, &target, depth + 1)?.value {
                Entity::External => outside = Some(Entity::External),
                Entity::Unknown => outside = Some(outside.unwrap_or(Entity::Unknown)),
                hit => return Ok(hit),
            }
        }
        if let Some(file) = file {
            return Ok(Entity::Module(file));
        }
        if kind.as_deref() == Some("module") {
            return Ok(Entity::Symbol(id));
        }
        if let Some(e) = outside {
            return Ok(e);
        }
        let glob = if module.is_empty() { "*".to_string() } else { format!("{module}::*") };
        let mut unsure = false;
        for star in self.imports(path, &glob)? {
            let on = self.land(path, &star, depth + 1)?.value;
            match on {
                Entity::Module(_) | Entity::Symbol(_) => match self.step(&on, name, depth + 1)?.found {
                    hit @ (Entity::Symbol(_) | Entity::Module(_)) => return Ok(hit),
                    Entity::Unknown => unsure = true,
                    _ => {}
                },
                Entity::Unknown => unsure = true,
                _ => {}
            }
        }
        // Not an item of the module: perhaps the first segment of a path.
        if let Some(root) = self.rust_crate(name)? {
            return Ok(Entity::Module(root));
        }
        Ok(if unsure { Entity::Unknown } else { Entity::External })
    }

    /// The file of `mod name;` written in the file `path`.
    fn rust_child(&self, path: &str, name: &str) -> Result<Option<String>> {
        let (dir, file) = path.rsplit_once('/').map_or(("", path), |(d, f)| (d, f));
        let stem = file.trim_end_matches(".rs");
        let own = if dir.is_empty() { stem.to_string() } else { format!("{dir}/{stem}") };
        let dirs = match stem {
            "lib" | "main" | "mod" => vec![dir.to_string()],
            // A test, example or binary is the root of a crate of its own.
            _ if self.is_rust_root(path) => vec![dir.to_string(), own],
            _ => vec![own],
        };
        for dir in dirs {
            let slash = if dir.is_empty() { "" } else { "/" };
            for c in [format!("{dir}{slash}{name}.rs"), format!("{dir}{slash}{name}/mod.rs")] {
                if c != path && self.file_exists(&c)? {
                    return Ok(Some(c));
                }
            }
        }
        Ok(None)
    }

    fn is_rust_root(&self, path: &str) -> bool {
        let mut parts = path.rsplit('/').skip(1);
        let dir = parts.next().unwrap_or("");
        // `src/routing/tests/merge.rs` is an ordinary module.
        (matches!(dir, "tests" | "examples" | "benches") && !parts.clone().any(|p| p == "src")) || (dir == "bin" && parts.next() == Some("src")) || path == "build.rs"
            || path.ends_with("/build.rs")
    }

    /// The file whose module contains the module of the file `path`.
    fn rust_parent(&self, path: &str) -> Result<Option<String>> {
        let Some((mut dir, file)) = path.rsplit_once('/') else { return Ok(None) };
        if matches!(file, "lib.rs" | "main.rs") {
            return Ok(None);
        }
        if file == "mod.rs" {
            match dir.rsplit_once('/') {
                Some((up, _)) => dir = up,
                None => return Ok(None),
            }
        }
        for c in [format!("{dir}/mod.rs"), format!("{dir}.rs"), format!("{dir}/lib.rs"), format!("{dir}/main.rs")] {
            if self.file_exists(&c)? {
                return Ok(Some(c));
            }
        }
        Ok(None)
    }

    fn rust_root(&self, importer: &str, module: &str) -> Result<Entity> {
        let file = match module {
            "self" => Some(importer.to_string()),
            "crate" => {
                let mut at = importer.to_string();
                while !self.is_rust_root(&at) {
                    match self.rust_parent(&at)? {
                        Some(up) if up != at => at = up,
                        _ => break,
                    }
                }
                Some(at)
            }
            "std" | "core" | "alloc" => return Ok(Entity::External),
            _ if module.starts_with("super") => {
                let mut at = Some(importer.to_string());
                for _ in module.split("::") {
                    at = match at {
                        Some(p) => self.rust_parent(&p)?,
                        None => None,
                    };
                }
                return Ok(at.map_or(Entity::Unknown, Entity::Module));
            }
            _ => return Ok(self.rust_crate(module)?.map_or(Entity::External, Entity::Module)),
        };
        Ok(file.map_or(Entity::Unknown, Entity::Module))
    }

    /// Root file of a crate of this project.
    fn rust_crate(&self, name: &str) -> Result<Option<String>> {
        for file in self.facts("crate", name)? {
            if self.file_exists(&file)? {
                return Ok(Some(file));
            }
        }
        // Without its manifest in the index, a crate is known by its folder.
        if name.len() < 3 {
            return Ok(None);
        }
        self.file_ending(&[format!("{name}/src/lib.rs"), format!("{}/src/lib.rs", name.replace('_', "-"))])
    }
}
