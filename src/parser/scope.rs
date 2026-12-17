//! Lexical scope analysis for Python and JavaScript/TypeScript, and the facts
//! shared with Rust ([`super::rust_scope`]).
//!
//! The tag queries say *where* a call is and what name it uses. That is not
//! enough to know which definition it reaches: `headers.get()` and
//! `params.get()` share a name and nothing else. This pass walks the syntax
//! tree with a scope stack and describes every call by a **target**: where its
//! receiver comes from and which members are crossed on the way.
//!
//! Targets are facts about one file only. Nothing here looks at another file,
//! so editing a file never invalidates what was recorded for its neighbours;
//! `store::resolver` joins the facts at query time.
//!
//! Target grammar (`root|seg.seg`, the last segment being the callee):
//!
//! | root        | meaning                                                   |
//! |-------------|-----------------------------------------------------------|
//! | `@A::b`     | symbol `A::b` of this file                                |
//! | `s@A`       | the bases of class `A` of this file (`super`)             |
//! | `m:./mod`   | module `./mod`, as written in the import                  |
//!
//! and three bare values: [`UNKNOWN`], [`OPEN`], [`EXTERNAL`].

use std::collections::{HashMap, HashSet};

use tree_sitter::Node;

/// A method call whose receiver type could not be determined.
pub const UNKNOWN: &str = "u";
/// A bare call to a name nothing in the file binds, where something outside
/// the file might (wildcard import, auto-imports, script globals).
pub const OPEN: &str = "o";
/// Certainly not a project definition: builtins, literals, local variables.
pub const EXTERNAL: &str = "x";

/// The last name in a target.
pub fn leaf_of(target: &str) -> &str {
    let last = target.rsplit('|').next().unwrap_or(target);
    if target.contains('|') {
        last.rsplit('.').next().unwrap_or(last)
    } else {
        last.trim_start_matches('@').rsplit("::").next().unwrap_or(last)
    }
}

/// The name of the definition a call target points at, when it says so.
pub fn callee_of(target: &str) -> Option<&str> {
    let named = target.contains('|') || target.starts_with('@');
    Some(leaf_of(target)).filter(|name| named && *name != "default")
}

/// What one file contributes to call resolution. Symbol references are ids
/// relative to the file (`Class::method`).
#[derive(Debug, Clone, Default)]
pub struct ScopeFacts {
    /// Call target keyed by the start byte of the callee name.
    pub targets: HashMap<usize, String>,
    /// Module-level names that come from elsewhere: `(local name, target)`.
    /// A `*` local name is a wildcard import or re-export.
    pub bindings: Vec<(String, String)>,
    /// Type of a variable or attribute, or return type of a function:
    /// `(symbol, target of the type)`.
    pub types: Vec<(String, String)>,
    /// Base classes and implemented interfaces: `(class, target of the base)`.
    pub bases: Vec<(String, String)>,
    /// Rust `impl` blocks of a type defined elsewhere: `(id the methods are
    /// under, target of the type)`.
    pub impls: Vec<(String, String)>,
    /// Crate this manifest builds: `(name, path of its root file)`.
    pub crates: Vec<(String, String)>,
}

/// `ids` maps the start byte of each definition node to its file-relative id.
pub fn analyze(language: &str, root: Node, src: &str, ids: &HashMap<usize, String>) -> Option<ScopeFacts> {
    let walk: fn(Node, &str, &HashMap<usize, String>) -> ScopeFacts = match language {
        "python" => |r, s, i| walk(true, r, s, i),
        "javascript" | "typescript" => |r, s, i| walk(false, r, s, i),
        "rust" => super::rust_scope::walk,
        _ => return None,
    };
    if deeper_than(root, MAX_NESTING) {
        return None;
    }
    // The walk recurses with the nesting of the source, more deeply than a
    // worker thread's stack allows.
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn_scoped(s, || walk(root, src, ids))
            .ok()?
            .join()
            .ok()
    })
}

/// Files nested deeper than this (minified bundles, generated tables, hostile
/// input) are matched by name only: running out of stack would take the whole
/// process down.
const MAX_NESTING: usize = 2000;

fn deeper_than(root: Node, limit: usize) -> bool {
    let mut cursor = root.walk();
    let mut depth = 0;
    loop {
        if cursor.goto_first_child() {
            depth += 1;
            if depth > limit {
                return true;
            }
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return false;
            }
            depth -= 1;
        }
    }
}

fn walk(python: bool, root: Node, src: &str, ids: &HashMap<usize, String>) -> ScopeFacts {
    let mut w = Walker {
        src, ids, python,
        facts: ScopeFacts::default(),
        scopes: vec![Scope::default()],
        class: None,
        returns: Vec::new(),
        wildcard: false,
        type_params: HashSet::new(),
    };
    if !python {
        w.collect_type_params(root);
    }
    w.block(root);
    w.facts.types.sort();
    w.facts.types.dedup();
    w.facts
}

#[derive(Debug, Clone)]
struct Binding {
    /// What the name stands for; `None` when that could not be determined.
    target: Option<String>,
    /// The name *is* the definition (import, `def`, `class`, plain alias)
    /// rather than a value of that type. Only these can be called directly.
    callable: bool,
}

#[derive(Default)]
struct Scope {
    names: HashMap<String, Binding>,
    /// Python class bodies are not visible from the methods inside them.
    class_body: bool,
}

struct Walker<'a> {
    src: &'a str,
    ids: &'a HashMap<usize, String>,
    python: bool,
    facts: ScopeFacts,
    scopes: Vec<Scope>,
    /// Id of the class `self` / `this` refers to.
    class: Option<String>,
    /// Types of the `return` expressions seen, one list per open function.
    returns: Vec<Vec<Option<String>>>,
    wildcard: bool,
    type_params: HashSet<String>,
}

fn known(t: &Option<String>) -> bool {
    matches!(t, Some(t) if t != EXTERNAL)
}

fn external() -> Option<String> {
    Some(EXTERNAL.to_string())
}

/// `target` extended by one member access.
pub(super) fn member(target: Option<String>, name: &str) -> Option<String> {
    let t = target?;
    if t == EXTERNAL {
        return Some(t);
    }
    Some(match t.contains('|') {
        true => format!("{t}.{name}"),
        false => format!("{t}|{name}"),
    })
}

/// The source of the first `import("…")` in an expression.
fn imported_by(n: Node) -> Option<Node> {
    if n.kind() == "call_expression" && n.child_by_field_name("function").is_some_and(|f| f.kind() == "import") {
        return n.child_by_field_name("arguments").and_then(|a| children(a).into_iter().next()).filter(|s| s.kind() == "string");
    }
    children(n).into_iter().find_map(imported_by)
}

pub(super) fn children<'t>(n: Node<'t>) -> Vec<Node<'t>> {
    let mut c = n.walk();
    n.named_children(&mut c).collect()
}

impl<'a> Walker<'a> {
    fn text(&self, n: Node) -> &'a str {
        &self.src[n.byte_range()]
    }

    fn id_at(&self, n: Node) -> Option<String> {
        self.ids.get(&n.start_byte()).cloned()
    }

    fn local(&self, n: Node) -> Option<String> {
        self.id_at(n).map(|id| format!("@{id}"))
    }

    fn bind(&mut self, name: &str, target: Option<String>, callable: bool) {
        let scope = self.scopes.last_mut().expect("the module scope is never popped");
        scope.names.insert(name.to_string(), Binding { target, callable });
    }

    /// Rebind `name` where it is declared, so an assignment inside a callback
    /// (`beforeEach(() => { app = new App() })`) is seen by its siblings.
    fn assign(&mut self, name: &str, target: Option<String>, callable: bool) {
        let depth = if self.python { self.scopes.len() - 1 } else {
            self.scopes.iter().rposition(|s| s.names.contains_key(name)).unwrap_or(self.scopes.len() - 1)
        };
        let old = self.scopes[depth].names.get(name).and_then(|b| b.target.clone());
        // An untyped reassignment does not erase a declared type.
        if target.is_none() && old.is_some() && !self.python {
            return;
        }
        self.scopes[depth].names.insert(name.to_string(), Binding { target, callable });
    }

    fn lookup(&self, name: &str) -> Option<&Binding> {
        let last = self.scopes.len() - 1;
        self.scopes.iter().enumerate().rev()
            .filter(|(i, s)| !s.class_body || *i == last)
            .find_map(|(_, s)| s.names.get(name))
    }

    fn type_fact(&mut self, owner: Option<String>, ty: &Option<String>) {
        if let (Some(owner), Some(ty)) = (owner, ty) {
            self.facts.types.push((owner, ty.clone()));
        }
    }

    /// Visit a statement list: hoist its declarations, then walk it in order.
    fn block(&mut self, body: Node) {
        self.hoist(body);
        for c in children(body) {
            self.visit(c);
        }
    }

    fn visit_children(&mut self, n: Node) {
        for c in children(n) {
            self.visit(c);
        }
    }

    fn scoped(&mut self, class_body: bool, f: impl FnOnce(&mut Self)) {
        self.scopes.push(Scope { class_body, ..Scope::default() });
        f(self);
        self.scopes.pop();
    }

    fn hoist(&mut self, body: Node) {
        if self.python { self.py_hoist(body) } else { self.js_hoist(body) }
    }

    fn visit(&mut self, n: Node) {
        if self.python { self.py_visit(n) } else { self.js_visit(n) }
    }

    fn eval(&mut self, n: Node) -> Option<String> {
        if self.python { self.py_eval(n) } else { self.js_eval(n) }
    }

    /// Record the target of a call whose callee expression is `f`.
    fn call(&mut self, mut f: Node) {
        if f.kind() == "await_expression" {
            // See the note in queries/typescript/tags.scm.
            f = children(f).into_iter().next().unwrap_or(f);
        }
        let (ident, attr, object) = if self.python {
            ("identifier", "attribute", "object")
        } else {
            ("identifier", "member_expression", "object")
        };
        if f.kind() == ident {
            let name = self.text(f);
            let target = match self.lookup(name) {
                // `const { save } = something()` may well be our `save`.
                Some(b) if b.callable => b.target.clone().unwrap_or_else(|| if self.python { EXTERNAL } else { OPEN }.into()),
                Some(_) => EXTERNAL.into(),
                None if self.python && !self.wildcard => EXTERNAL.into(),
                None => OPEN.into(),
            };
            self.facts.targets.insert(f.start_byte(), target);
        } else if f.kind() == attr {
            let field = if self.python { "attribute" } else { "property" };
            let (Some(obj), Some(prop)) = (f.child_by_field_name(object), f.child_by_field_name(field)) else { return };
            let name = self.text(prop);
            let target = member(self.eval(obj), name).unwrap_or_else(|| UNKNOWN.into());
            self.facts.targets.insert(prop.start_byte(), target);
        }
    }

    /// Walk a function body and record its return type: the annotation when
    /// there is one, otherwise what its `return` expressions agree on.
    fn function_body(&mut self, id: Option<String>, declared: Option<Option<String>>, body: Option<Node>) {
        self.returns.push(Vec::new());
        if let Some(body) = body {
            if matches!(body.kind(), "statement_block" | "block") {
                self.block(body);
            } else {
                self.visit(body);
                let t = self.eval(body);
                self.returns.last_mut().expect("pushed above").push(t);
            }
        }
        let seen = self.returns.pop().expect("pushed above");
        let returned = seen.first().cloned().flatten().filter(|first| seen.iter().all(|t| t.as_ref() == Some(first)));
        let ty = match declared {
            // An object says more than the interface it is returned as.
            Some(ty) if !returned.as_ref().is_some_and(|t| t.starts_with("@(")) => ty,
            _ => returned,
        };
        self.type_fact(id, &ty);
    }

    // ─── Python ──────────────────────────────────────────────────────────────

    fn py_hoist(&mut self, n: Node) {
        for c in children(n) {
            match c.kind() {
                "function_definition" | "class_definition" => {
                    if let Some(name) = c.child_by_field_name("name") {
                        let target = self.local(c);
                        self.bind(self.text(name), target, true);
                    }
                }
                "import_statement" | "import_from_statement" => self.py_import(c),
                "assignment" => {
                    self.py_assign(c, true);
                }
                "for_statement" => {
                    if let Some(l) = c.child_by_field_name("left") { self.bind_unknown(l) }
                    self.py_hoist(c);
                }
                "lambda" => {}
                _ => self.py_hoist(c),
            }
        }
    }

    fn bind_unknown(&mut self, n: Node) {
        if matches!(n.kind(), "identifier" | "shorthand_property_identifier_pattern") {
            self.bind(self.text(n), None, false);
        } else if !matches!(n.kind(), "attribute" | "subscript" | "member_expression" | "property_identifier") {
            for c in children(n) {
                self.bind_unknown(c);
            }
        }
    }

    fn py_import(&mut self, n: Node) {
        let mut found: Vec<(String, String)> = Vec::new();
        let module = n.child_by_field_name("module_name");
        let mut cur = n.walk();
        for c in n.children_by_field_name("name", &mut cur) {
            let (name, alias) = match c.kind() {
                "aliased_import" => (
                    c.child_by_field_name("name").map(|x| self.text(x)).unwrap_or(""),
                    c.child_by_field_name("alias").map(|x| self.text(x)),
                ),
                _ => (self.text(c), None),
            };
            match module {
                Some(m) => found.push((alias.unwrap_or(name).into(), format!("m:{}|{name}", self.text(m)))),
                // `import a.b` binds `a`; `import a.b as c` binds the module itself.
                None => match alias {
                    Some(a) => found.push((a.into(), format!("m:{name}"))),
                    None => {
                        let top = name.split('.').next().unwrap_or(name);
                        found.push((top.into(), format!("m:{top}")));
                    }
                },
            }
        }
        if let Some(m) = module {
            if children(n).iter().any(|c| c.kind() == "wildcard_import") {
                self.wildcard = true;
                self.facts.bindings.push(("*".into(), format!("m:{}", self.text(m))));
            }
        }
        for (local, target) in found {
            if self.scopes.len() == 1 {
                self.facts.bindings.push((local.clone(), target.clone()));
            }
            self.bind(&local, Some(target), true);
        }
    }

    fn py_assign(&mut self, n: Node, hoisting: bool) {
        let Some(left) = n.child_by_field_name("left") else { return };
        let right = n.child_by_field_name("right");
        let declared = n.child_by_field_name("type").map(|t| self.py_type(t));
        let alias = right.is_some_and(|r| matches!(r.kind(), "identifier" | "attribute"));
        let ty = match (&declared, right) {
            (Some(Some(t)), _) => Some(t.clone()),
            (_, Some(r)) if r.kind() == "none" => None,
            (_, Some(r)) => self.py_eval(r),
            _ => None,
        };
        match left.kind() {
            "identifier" => {
                let name = self.text(left);
                let callable = alias && declared.is_none();
                if !hoisting {
                    self.assign(name, ty.clone(), callable);
                } else if !self.scopes.last().is_some_and(|s| s.names.get(name).is_some_and(|b| b.target.is_some())) {
                    self.bind(name, ty.clone(), callable);
                }
                let owner = if self.scopes.len() == 1 {
                    Some(name.to_string())
                } else if self.scopes.last().is_some_and(|s| s.class_body) {
                    self.class.as_ref().map(|c| format!("{c}::{name}"))
                } else {
                    None
                };
                if !hoisting { self.type_fact(owner, &ty) }
            }
            "attribute" if !hoisting => {
                let on_self = left.child_by_field_name("object").map(|o| self.py_eval(o));
                if let (Some(Some(t)), Some(class), Some(a)) =
                    (on_self, self.class.clone(), left.child_by_field_name("attribute"))
                {
                    if t == format!("@{class}") {
                        self.type_fact(Some(format!("{class}::{}", self.text(a))), &ty);
                    }
                }
            }
            "attribute" | "subscript" => {}
            _ if hoisting => self.bind_unknown(left),
            _ => {}
        }
    }

    fn py_visit(&mut self, n: Node) {
        match n.kind() {
            "function_definition" => self.py_function(n),
            "class_definition" => {
                let id = self.id_at(n);
                if let Some(supers) = n.child_by_field_name("superclasses") {
                    for s in children(supers) {
                        if s.kind() == "keyword_argument" { continue }
                        self.visit(s);
                        // `Generic[T]`, `Base[int]` — the base is the subscripted name.
                        let s = if s.kind() == "subscript" { s.child_by_field_name("value").unwrap_or(s) } else { s };
                        let base = self.py_eval(s).unwrap_or_else(|| UNKNOWN.into());
                        if let Some(id) = &id { self.facts.bases.push((id.clone(), base)) }
                    }
                }
                let outer = std::mem::replace(&mut self.class, id);
                if let Some(body) = n.child_by_field_name("body") {
                    self.scoped(true, |w| w.block(body));
                }
                self.class = outer;
            }
            "lambda" => self.scoped(false, |w| {
                if let Some(p) = n.child_by_field_name("parameters") { w.bind_unknown(p) }
                w.visit_children(n);
            }),
            "list_comprehension" | "set_comprehension" | "dictionary_comprehension" | "generator_expression" => {
                self.scoped(false, |w| {
                    for c in children(n).into_iter().filter(|c| c.kind() == "for_in_clause") {
                        if let Some(l) = c.child_by_field_name("left") { w.bind_unknown(l) }
                    }
                    w.visit_children(n);
                })
            }
            "assignment" => {
                self.visit_children(n);
                self.py_assign(n, false);
            }
            "for_statement" => {
                if let Some(l) = n.child_by_field_name("left") { self.bind_unknown(l) }
                self.visit_children(n);
            }
            "as_pattern" => {
                // `with X() as y`; `except E as e` has the same shape.
                self.visit_children(n);
                let kids = children(n);
                if let (Some(value), Some(alias)) = (kids.first(), n.child_by_field_name("alias")) {
                    let ty = self.py_eval(*value);
                    match children(alias).first() {
                        Some(i) if i.kind() == "identifier" => self.bind(self.text(*i), ty, false),
                        _ => self.bind_unknown(alias),
                    }
                }
            }
            "named_expression" => {
                self.visit_children(n);
                if let (Some(l), Some(v)) = (n.child_by_field_name("name"), n.child_by_field_name("value")) {
                    let ty = self.py_eval(v);
                    self.bind(self.text(l), ty, false);
                }
            }
            "if_statement" => {
                if let Some(c) = n.child_by_field_name("condition") {
                    self.visit(c);
                    let narrowed = self.py_isinstance(c);
                    if let Some(body) = n.child_by_field_name("consequence") {
                        let old = narrowed.as_ref().map(|(name, _)| self.scopes.last().and_then(|s| s.names.get(*name).cloned()));
                        if let Some((name, ty)) = &narrowed { self.bind(name, ty.clone(), false) }
                        self.visit(body);
                        if let (Some((name, _)), Some(old)) = (narrowed, old) {
                            let names = &mut self.scopes.last_mut().expect("module scope").names;
                            match old {
                                Some(b) => { names.insert(name.to_string(), b); }
                                None => { names.remove(name); }
                            }
                        }
                    }
                }
                let mut cur = n.walk();
                let alts: Vec<Node> = n.children_by_field_name("alternative", &mut cur).collect();
                for a in alts { self.visit(a) }
            }
            "assert_statement" => {
                self.visit_children(n);
                if let Some((name, ty)) = children(n).first().and_then(|c| self.py_isinstance(*c)) {
                    self.bind(name, ty, false);
                }
            }
            "return_statement" => {
                self.visit_children(n);
                if let Some(v) = children(n).first() {
                    let t = self.py_eval(*v);
                    if let Some(r) = self.returns.last_mut() { r.push(t) }
                }
            }
            "call" => {
                if let Some(f) = n.child_by_field_name("function") { self.call(f) }
                self.visit_children(n);
            }
            _ => self.visit_children(n),
        }
    }

    /// `isinstance(name, Type)` → the narrowed type of `name`.
    fn py_isinstance(&mut self, n: Node) -> Option<(&'a str, Option<String>)> {
        if n.kind() != "call" || self.text(n.child_by_field_name("function")?) != "isinstance" {
            return None;
        }
        let args = children(n.child_by_field_name("arguments")?);
        let (name, ty) = (args.first()?, args.get(1)?);
        if name.kind() != "identifier" {
            return None;
        }
        let ty = if ty.kind() == "tuple" { None } else { self.py_eval(*ty) };
        Some((self.text(*name), ty))
    }

    fn py_function(&mut self, n: Node) {
        let id = self.id_at(n);
        let method = self.scopes.last().is_some_and(|s| s.class_body);
        let is_static = n.parent().is_some_and(|p| {
            p.kind() == "decorated_definition"
                && children(p).iter().any(|d| d.kind() == "decorator" && self.text(*d).contains("staticmethod"))
        });
        let mut bound: Vec<(&str, Option<String>)> = Vec::new();
        if let Some(params) = n.child_by_field_name("parameters") {
            for (i, p) in children(params).into_iter().enumerate() {
                if let Some(d) = p.child_by_field_name("value") { self.visit(d) }
                let name = match p.kind() {
                    "identifier" => Some(p),
                    _ => p.child_by_field_name("name").or_else(|| children(p).into_iter().next()),
                };
                let Some(name) = name else { continue };
                let ty = if i == 0 && method && !is_static {
                    self.class.as_ref().map(|c| format!("@{c}"))
                } else if matches!(name.kind(), "list_splat_pattern" | "dictionary_splat_pattern") {
                    external()
                } else {
                    p.child_by_field_name("type").and_then(|t| self.py_type(t))
                };
                let name = if name.kind() == "identifier" { Some(name) } else { children(name).into_iter().next() };
                if let Some(name) = name { bound.push((self.text(name), ty)) }
            }
        }
        let declared = n.child_by_field_name("return_type").map(|t| self.py_type(t));
        self.scoped(false, |w| {
            for (name, ty) in &bound { w.bind(name, ty.clone(), false) }
            if let Some(body) = n.child_by_field_name("body") {
                // Hoisting must not hide a typed parameter that is reassigned.
                w.function_body(id, declared, Some(body));
            }
        });
    }

    fn py_eval(&mut self, n: Node) -> Option<String> {
        match n.kind() {
            "identifier" => {
                let name = self.text(n);
                match self.lookup(name) {
                    Some(b) => b.target.clone(),
                    None if self.wildcard => None,
                    None => external(),
                }
            }
            "attribute" => {
                let obj = self.py_eval(n.child_by_field_name("object")?);
                member(obj, self.text(n.child_by_field_name("attribute")?))
            }
            "call" => {
                let f = n.child_by_field_name("function")?;
                if f.kind() == "identifier" {
                    let name = self.text(f);
                    if self.lookup(name).is_none() {
                        match name {
                            "super" => return self.class.as_ref().map(|c| format!("s@{c}")),
                            // Builtins that hand back one of their arguments.
                            "getattr" | "next" | "max" | "min" | "type" => return None,
                            _ => {}
                        }
                    }
                    if name == "cast" {
                        let args = children(n.child_by_field_name("arguments")?);
                        return self.py_type(*args.first()?);
                    }
                    if matches!(name, "TypeVar" | "NewType" | "ParamSpec") {
                        return None;
                    }
                    if self.lookup(name).is_some_and(|b| !b.callable) {
                        return None;
                    }
                }
                self.py_eval(f)
            }
            "await" | "parenthesized_expression" => self.py_eval(*children(n).first()?),
            "named_expression" => self.py_eval(n.child_by_field_name("value")?),
            "conditional_expression" => {
                let kids = children(n);
                let a = self.py_eval(*kids.first()?);
                if known(&a) { a } else { self.py_eval(*kids.get(2)?) }
            }
            "boolean_operator" => {
                let a = self.py_eval(n.child_by_field_name("left")?);
                if known(&a) { a } else { self.py_eval(n.child_by_field_name("right")?) }
            }
            "string" | "concatenated_string" | "integer" | "float" | "list" | "dictionary" | "set" | "tuple"
            | "true" | "false" | "list_comprehension" | "set_comprehension" | "dictionary_comprehension"
            | "generator_expression" | "comparison_operator" | "not_operator" => external(),
            _ => None,
        }
    }

    /// Target of a type annotation.
    fn py_type(&mut self, n: Node) -> Option<String> {
        match n.kind() {
            "type" | "parenthesized_expression" => self.py_type(*children(n).first()?),
            "none" => external(),
            "string" => {
                // A forward reference. Only plain (dotted) names are followed.
                let s = self.text(n).trim_matches(|c| c == '"' || c == '\'');
                let s = s.split(" | ").find(|p| *p != "None")?.split('[').next()?.trim();
                if s.is_empty() || !s.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.') {
                    return None;
                }
                let mut segs = s.split('.');
                let first = segs.next()?;
                let base = self.py_type_name(first);
                segs.fold(base, member)
            }
            "identifier" => self.py_type_name(self.text(n)),
            "attribute" => {
                if matches!(self.text(n), "typing.Any" | "t.Any") { return None }
                self.py_eval(n)
            }
            "binary_operator" | "union_type" => {
                let kids = children(n);
                self.union(&kids)
            }
            "generic_type" | "subscript" => {
                let kids = children(n);
                let head = kids.first()?;
                let name = self.text(*head).rsplit('.').next().unwrap_or("");
                let args: Vec<Node> = kids[1..].iter()
                    .flat_map(|k| if k.kind() == "type_parameter" { children(*k) } else { vec![*k] })
                    .collect();
                match name {
                    "Optional" | "Union" => self.union(&args),
                    "Annotated" | "ClassVar" | "Final" | "Type" | "type" | "Awaitable" => self.py_type(*args.first()?),
                    // What comes out of these matters, not what they are.
                    "Iterator" | "AsyncIterator" | "Generator" | "AsyncGenerator" | "Callable" | "Literal" => None,
                    _ => self.py_type(*head),
                }
            }
            _ => None,
        }
    }

    fn py_type_name(&mut self, name: &str) -> Option<String> {
        match name {
            "Any" | "object" => None,
            "Self" => self.class.as_ref().map(|c| format!("@{c}")),
            _ => match self.lookup(name) {
                Some(b) => b.target.clone(),
                None if self.wildcard => None,
                None => external(),
            },
        }
    }

    /// A union is usable when only one member can be a project type.
    fn union(&mut self, members: &[Node]) -> Option<String> {
        let mut hit: Option<String> = None;
        for m in members {
            let t = if self.python { self.py_type(*m) } else { self.js_type(*m) }?;
            if t != EXTERNAL && hit.replace(t).is_some() {
                return None;
            }
        }
        hit.or_else(external)
    }

    // ─── JavaScript / TypeScript ─────────────────────────────────────────────

    /// Names of type parameters, which must not be mistaken for global types.
    fn collect_type_params(&mut self, n: Node) {
        if matches!(n.kind(), "type_parameter" | "infer_type") {
            if let Some(name) = n.child_by_field_name("name").or_else(|| children(n).into_iter().next()) {
                self.type_params.insert(self.text(name).to_string());
            }
        }
        for c in children(n) {
            self.collect_type_params(c);
        }
    }

    fn js_module(&self, n: Node) -> Option<String> {
        let s = self.text(n).trim_matches(|c| c == '"' || c == '\'' || c == '`');
        (!s.is_empty()).then(|| format!("m:{s}"))
    }

    fn js_hoist(&mut self, body: Node) {
        // Functions and classes first: a `const` may be initialised from one
        // that is written further down.
        let is_var = |c: &Node| {
            let d = c.child_by_field_name("declaration").unwrap_or(*c);
            matches!(d.kind(), "lexical_declaration" | "variable_declaration")
        };
        let (vars, rest): (Vec<Node>, Vec<Node>) = children(body).into_iter().partition(is_var);
        for c in rest.into_iter().chain(vars) {
            self.js_hoist_one(c);
        }
    }

    fn js_hoist_one(&mut self, c: Node) {
        match c.kind() {
            "function_declaration" | "generator_function_declaration" | "class_declaration"
            | "abstract_class_declaration" | "interface_declaration" | "enum_declaration" => {
                if let Some(name) = c.child_by_field_name("name") {
                    let target = self.local(c);
                    let name = self.text(name);
                    // `interface X` merged with `class X`: the class wins.
                    if c.kind() != "interface_declaration" || !self.scopes.last().is_some_and(|s| s.names.contains_key(name)) {
                        self.bind(name, target, true);
                    }
                }
            }
            "type_alias_declaration" => {
                if let Some(name) = c.child_by_field_name("name") { self.bind(self.text(name), None, false) }
            }
            "lexical_declaration" | "variable_declaration" => {
                for d in children(c).into_iter().filter(|d| d.kind() == "variable_declarator") {
                    self.js_declarator(d);
                }
            }
            "import_statement" => self.js_import(c),
            "export_statement" => self.js_export(c),
            "ambient_declaration" => self.js_hoist(c),
            _ => {}
        }
    }

    fn js_import(&mut self, n: Node) {
        let Some(module) = n.child_by_field_name("source").and_then(|s| self.js_module(s)) else { return };
        let Some(clause) = children(n).into_iter().find(|c| c.kind() == "import_clause") else { return };
        let mut found = Vec::new();
        for c in children(clause) {
            match c.kind() {
                "identifier" => found.push((self.text(c), format!("{module}|default"))),
                "namespace_import" => {
                    if let Some(i) = children(c).first() { found.push((self.text(*i), module.clone())) }
                }
                "named_imports" => {
                    for s in children(c) {
                        let Some(name) = s.child_by_field_name("name") else { continue };
                        let local = s.child_by_field_name("alias").unwrap_or(name);
                        found.push((self.text(local), format!("{module}|{}", self.text(name))));
                    }
                }
                _ => {}
            }
        }
        for (local, target) in found {
            self.facts.bindings.push((local.to_string(), target.clone()));
            self.bind(local, Some(target), true);
        }
    }

    fn js_export(&mut self, n: Node) {
        if let Some(d) = n.child_by_field_name("declaration") {
            self.js_hoist_one(d);
            if self.text(n).starts_with("export default") {
                if let Some(id) = self.id_at(d) { self.facts.bindings.push(("default".into(), format!("@{id}"))) }
            }
            return;
        }
        let module = n.child_by_field_name("source").and_then(|s| self.js_module(s));
        let kids = children(n);
        if let Some(clause) = kids.iter().find(|c| c.kind() == "export_clause") {
            for s in children(*clause) {
                let Some(name) = s.child_by_field_name("name") else { continue };
                let name = self.text(name);
                let public = s.child_by_field_name("alias").map(|a| self.text(a)).unwrap_or(name);
                match &module {
                    Some(m) => self.facts.bindings.push((public.into(), format!("{m}|{name}"))),
                    None if public != name => self.facts.bindings.push((public.into(), format!("@{name}"))),
                    None => {}
                }
            }
        } else if let Some(m) = module {
            let target = match kids.iter().find(|c| c.kind() == "namespace_export").and_then(|c| children(*c).into_iter().next()) {
                Some(ns) => (self.text(ns).to_string(), m),
                None => ("*".to_string(), m),
            };
            self.facts.bindings.push(target);
        } else if let Some(v) = n.child_by_field_name("value") {
            if v.kind() == "identifier" {
                self.facts.bindings.push(("default".into(), format!("@{}", self.text(v))));
            }
        }
    }

    fn js_declarator(&mut self, d: Node) {
        let Some(name) = d.child_by_field_name("name") else { return };
        let value = d.child_by_field_name("value");
        if name.kind() == "array_pattern" {
            // `const [{ a }, { b }] = await Promise.all([import("a"), import("b")])`
            let values = value.map(|v| self.js_elements(v)).unwrap_or_default();
            let mut i = 0;
            for p in name.children(&mut name.walk()) {
                // Counted by commas: `const [, second] = …` has a gap.
                i += usize::from(p.kind() == ",");
                if !p.is_named() { continue }
                match (p.kind(), values.get(i)) {
                    ("identifier", None) => self.bind_unknown(p),
                    (_, v) => {
                        let ty = v.and_then(|v| self.js_eval(*v));
                        self.js_pattern(p, ty);
                    }
                }
            }
            return;
        }
        if name.kind() != "identifier" {
            // `const { a, b: c } = expr` — each name is a member of `expr`.
            let ty = value.and_then(|v| self.js_eval(v));
            self.js_pattern(name, ty);
            return;
        }
        let text = self.text(name);
        if value.is_some_and(|v| matches!(v.kind(), "arrow_function" | "function_expression")) {
            let target = self.local(d);
            self.bind(text, target, true);
            return;
        }
        let declared = d.child_by_field_name("type").map(|t| self.js_type(t));
        let alias = value.is_some_and(|v| matches!(v.kind(), "identifier" | "member_expression"));
        let module = value.is_some_and(|v| v.kind() == "call_expression" && self.text(v).starts_with("require("));
        let ty = match declared {
            Some(Some(t)) => Some(t),
            _ => value.and_then(|v| self.js_eval(v)),
        };
        self.bind(text, ty.clone(), alias || module);
        if self.scopes.len() == 1 {
            self.type_fact(Some(text.to_string()), &ty);
        }
    }

    /// The elements of an array literal, also when awaited together.
    fn js_elements<'t>(&self, n: Node<'t>) -> Vec<Node<'t>> {
        match n.kind() {
            "array" => children(n),
            "await_expression" | "parenthesized_expression" => children(n).first().map(|c| self.js_elements(*c)).unwrap_or_default(),
            "call_expression" if n.child_by_field_name("function").is_some_and(|f| self.text(f) == "Promise.all") => {
                n.child_by_field_name("arguments").and_then(|a| children(a).into_iter().next())
                    .filter(|a| a.kind() == "array").map(children).unwrap_or_default()
            }
            _ => Vec::new(),
        }
    }

    fn js_pattern(&mut self, p: Node, ty: Option<String>) {
        match p.kind() {
            "identifier" | "shorthand_property_identifier_pattern" => {
                let name = self.text(p);
                let t = if p.kind() == "identifier" { ty } else { member(ty, name) };
                self.bind(name, t, true);
            }
            "object_pattern" => {
                for c in children(p) {
                    match c.kind() {
                        "pair_pattern" => {
                            let (Some(k), Some(v)) = (c.child_by_field_name("key"), c.child_by_field_name("value")) else { continue };
                            let t = member(ty.clone(), self.text(k));
                            self.js_pattern(v, t);
                        }
                        "object_assignment_pattern" | "assignment_pattern" => {
                            if let Some(l) = c.child_by_field_name("left") { self.js_pattern(l, ty.clone()) }
                        }
                        "rest_pattern" => self.bind_unknown(c),
                        _ => self.js_pattern(c, ty.clone()),
                    }
                }
            }
            "assignment_pattern" => {
                if let Some(l) = p.child_by_field_name("left") { self.js_pattern(l, ty) }
            }
            _ => self.bind_unknown(p),
        }
    }

    fn js_visit(&mut self, n: Node) {
        match n.kind() {
            "statement_block" => self.scoped(false, |w| w.block(n)),
            "function_declaration" | "generator_function_declaration" | "function_expression" | "generator_function"
            | "arrow_function" | "method_definition" => self.js_function(n),
            "class_declaration" | "abstract_class_declaration" | "class" => self.js_class(n),
            "for_in_statement" | "for_statement" | "catch_clause" => self.scoped(false, |w| {
                for f in ["left", "parameter"] {
                    if let Some(l) = n.child_by_field_name(f) { w.bind_unknown(l) }
                }
                if let Some(i) = n.child_by_field_name("initializer") { w.js_hoist_one(i) }
                w.visit_children(n);
            }),
            "assignment_expression" => {
                self.visit_children(n);
                let (Some(l), Some(r)) = (n.child_by_field_name("left"), n.child_by_field_name("right")) else { return };
                let ty = self.js_eval(r);
                if l.kind() == "identifier" {
                    self.assign(self.text(l), ty, false);
                } else if l.kind() == "member_expression" {
                    let on_this = l.child_by_field_name("object").is_some_and(|o| o.kind() == "this");
                    if let (true, Some(c), Some(p)) = (on_this, self.class.clone(), l.child_by_field_name("property")) {
                        self.type_fact(Some(format!("{c}::{}", self.text(p))), &ty);
                    }
                }
            }
            "return_statement" => {
                self.visit_children(n);
                if let Some(v) = children(n).first() {
                    let t = self.js_eval(*v);
                    if let Some(r) = self.returns.last_mut() { r.push(t) }
                }
            }
            "call_expression" => {
                if let Some(f) = n.child_by_field_name("function") { self.call(f) }
                self.visit_children(n);
            }
            "new_expression" => {
                if let Some(f) = n.child_by_field_name("constructor") { self.call(f) }
                self.visit_children(n);
            }
            _ => self.visit_children(n),
        }
    }

    fn js_class(&mut self, n: Node) {
        let id = self.id_at(n);
        for h in children(n).into_iter().filter(|c| c.kind() == "class_heritage") {
            self.visit(h);
            for c in children(h) {
                let bases: Vec<Option<String>> = match c.kind() {
                    "extends_clause" => c.child_by_field_name("value").map(|v| self.js_eval(v)).into_iter().collect(),
                    "implements_clause" => children(c).into_iter().map(|t| self.js_type(t)).collect(),
                    _ => vec![self.js_eval(c)], // plain JS: `extends` expression directly
                };
                for b in bases {
                    let b = b.unwrap_or_else(|| UNKNOWN.into());
                    if let Some(id) = &id { self.facts.bases.push((id.clone(), b)) }
                }
            }
        }
        let outer = std::mem::replace(&mut self.class, id);
        if let Some(body) = n.child_by_field_name("body") {
            for f in children(body) {
                if !matches!(f.kind(), "public_field_definition" | "field_definition") {
                    continue;
                }
                let name = f.child_by_field_name("name").or_else(|| f.child_by_field_name("property"));
                let ty = match f.child_by_field_name("type").map(|t| self.js_type(t)) {
                    Some(Some(t)) => Some(t),
                    _ => f.child_by_field_name("value").and_then(|v| self.js_eval(v)),
                };
                if let (Some(c), Some(name)) = (self.class.clone(), name) {
                    self.type_fact(Some(format!("{c}::{}", self.text(name))), &ty);
                }
            }
            self.visit_children(body);
        }
        self.class = outer;
    }

    fn js_function(&mut self, n: Node) {
        // The symbol of `const f = () => …` sits on the declarator.
        let id = match n.kind() {
            "arrow_function" | "function_expression" => n.parent()
                .filter(|p| matches!(p.kind(), "variable_declarator" | "public_field_definition"))
                .and_then(|p| self.id_at(p)),
            _ => self.id_at(n),
        };
        // Everything but arrows and methods rebinds `this`.
        let rebinds = !matches!(n.kind(), "arrow_function" | "method_definition")
            || (n.kind() == "method_definition" && n.parent().is_some_and(|p| p.kind() == "object"));
        let outer = self.class.clone();
        if rebinds { self.class = None }
        self.scoped(false, |w| {
            if let Some(p) = n.child_by_field_name("parameter") { w.bind_unknown(p) }
            if let Some(params) = n.child_by_field_name("parameters") {
                for p in children(params) {
                    let pattern = p.child_by_field_name("pattern").unwrap_or(p);
                    let value = p.child_by_field_name("value");
                    let ty = match p.child_by_field_name("type").map(|t| w.js_type(t)) {
                        Some(Some(t)) => Some(t),
                        _ => value.and_then(|v| w.js_eval(v)),
                    };
                    if pattern.kind() == "identifier" {
                        let name = w.text(pattern);
                        w.bind(name, ty.clone(), false);
                        // `constructor(private x: T)` also declares a field.
                        if children(p).iter().any(|c| c.kind() == "accessibility_modifier") {
                            if let Some(c) = w.class.clone() { w.type_fact(Some(format!("{c}::{name}")), &ty) }
                        }
                    } else {
                        w.js_pattern(pattern, ty);
                    }
                    if let Some(v) = value { w.visit(v) }
                }
            }
            let declared = n.child_by_field_name("return_type").map(|t| w.js_type(t));
            w.function_body(id, declared, n.child_by_field_name("body"));
        });
        self.class = outer;
    }

    fn js_eval(&mut self, n: Node) -> Option<String> {
        match n.kind() {
            "identifier" => match self.lookup(self.text(n)) {
                Some(b) => b.target.clone(),
                None if JS_GLOBALS.contains(&self.text(n)) => external(),
                None => None,
            },
            "this" => self.class.as_ref().map(|c| format!("@{c}")),
            "super" => self.class.as_ref().map(|c| format!("s@{c}")),
            "member_expression" => {
                let obj = self.js_eval(n.child_by_field_name("object")?);
                member(obj, self.text(n.child_by_field_name("property")?))
            }
            "call_expression" => {
                let f = n.child_by_field_name("function")?;
                if f.kind() == "import" || (f.kind() == "identifier" && self.text(f) == "require") {
                    let args = children(n.child_by_field_name("arguments")?);
                    return args.first().filter(|a| a.kind() == "string").and_then(|a| self.js_module(*a));
                }
                if f.kind() == "identifier" && SAME_OBJECT.contains(&self.text(f)) {
                    return self.js_eval(*children(n.child_by_field_name("arguments")?).first()?);
                }
                if f.kind() == "identifier" && self.text(f) == "defineAsyncComponent" {
                    return imported_by(n).and_then(|source| self.js_module(source)).map(|m| format!("{m}|default"));
                }
                if f.kind() == "identifier" && self.lookup(self.text(f)).is_some_and(|b| !b.callable) {
                    return None;
                }
                self.js_eval(f)
            }
            "new_expression" => self.js_eval(n.child_by_field_name("constructor")?),
            "object" => Some(self.js_object(n)),
            "await_expression" | "parenthesized_expression" | "non_null_expression" => self.js_eval(*children(n).first()?),
            "as_expression" | "satisfies_expression" => {
                let kids = children(n);
                match kids.get(1).and_then(|t| self.js_type(*t)) {
                    Some(t) => Some(t),
                    None => self.js_eval(*kids.first()?),
                }
            }
            "ternary_expression" => {
                let a = self.js_eval(n.child_by_field_name("consequence")?);
                if known(&a) { a } else { self.js_eval(n.child_by_field_name("alternative")?) }
            }
            "binary_expression" => {
                let op = self.text(n.child_by_field_name("operator")?);
                if !matches!(op, "||" | "??" | "&&") { return external() }
                let a = self.js_eval(n.child_by_field_name("left")?);
                if known(&a) && op != "&&" { a } else { self.js_eval(n.child_by_field_name("right")?) }
            }
            "string" | "template_string" | "number" | "array" | "regex" | "true" | "false" => external(),
            _ => None,
        }
    }

    /// An object literal is a type of its own, named after its position. Its
    /// functions are recorded as `(12)::save`, other properties as `(12)::=user`.
    fn js_object(&mut self, n: Node) -> String {
        let id = format!("({})", n.start_byte());
        for p in children(n) {
            let (name, function, value) = match p.kind() {
                "shorthand_property_identifier" => {
                    let b = self.lookup(self.text(p)).cloned();
                    let function = b.as_ref().is_some_and(|b| b.callable);
                    (self.text(p), function, b.and_then(|b| b.target))
                }
                "method_definition" => {
                    let Some(name) = p.child_by_field_name("name") else { continue };
                    (self.text(name), true, self.local(p))
                }
                "pair" => {
                    let (Some(k), Some(v)) = (p.child_by_field_name("key"), p.child_by_field_name("value")) else { continue };
                    if k.kind() != "property_identifier" { continue }
                    match v.kind() {
                        "arrow_function" | "function_expression" => (self.text(k), true, self.local(p)),
                        "identifier" => {
                            let function = self.lookup(self.text(v)).is_some_and(|b| b.callable);
                            (self.text(k), function, self.js_eval(v))
                        }
                        _ => (self.text(k), false, self.js_eval(v)),
                    }
                }
                _ => continue,
            };
            let owner = format!("{id}::{}{name}", if function { "" } else { "=" });
            self.type_fact(Some(owner), &Some(value.unwrap_or_else(|| UNKNOWN.into())));
        }
        format!("@{id}")
    }

    /// Target of a type annotation.
    fn js_type(&mut self, n: Node) -> Option<String> {
        match n.kind() {
            "type_annotation" | "parenthesized_type" | "readonly_type" => self.js_type(*children(n).first()?),
            "type_identifier" | "identifier" => {
                let name = self.text(n);
                if self.type_params.contains(name) { return None }
                match self.lookup(name) {
                    Some(b) => b.target.clone(),
                    None => external(),
                }
            }
            "nested_type_identifier" => {
                let m = self.js_eval(n.child_by_field_name("module")?);
                member(m, self.text(n.child_by_field_name("name")?))
            }
            "generic_type" => {
                let head = n.child_by_field_name("name")?;
                match self.text(head) {
                    "Promise" | "Readonly" | "Partial" | "Required" | "Awaited" | "NonNullable" | "PromiseLike" => {
                        self.js_type(*children(n.child_by_field_name("type_arguments")?).first()?)
                    }
                    _ => self.js_type(head),
                }
            }
            "predefined_type" => match self.text(n) {
                "any" | "unknown" | "object" => None,
                _ => external(),
            },
            "union_type" => {
                let kids = children(n);
                self.union(&kids)
            }
            "this_type" => self.class.as_ref().map(|c| format!("@{c}")),
            "array_type" | "tuple_type" | "literal_type" | "template_literal_type" => external(),
            "type_query" => self.js_eval(*children(n).first()?),
            _ => None,
        }
    }
}

/// Vue functions whose result is used like their argument.
const SAME_OBJECT: &[&str] = &[
    "reactive", "shallowReactive", "readonly", "shallowReadonly", "markRaw", "toRaw", "toRefs", "createSharedComposable",
    "createGlobalState",
];

/// Receivers that are never a project object unless the file binds the name.
const JS_GLOBALS: &[&str] = &[
    "Array", "ArrayBuffer", "Atomics", "BigInt", "Boolean", "Buffer", "Bun", "Date", "Deno", "Error", "Function",
    "Intl", "JSON", "Map", "Math", "Number", "Object", "Promise", "Proxy", "Reflect", "RegExp", "Response", "Request",
    "Headers", "Set", "String", "Symbol", "URL", "URLSearchParams", "Uint8Array", "WeakMap", "WeakSet", "console",
    "crypto", "document", "fetch", "globalThis", "history", "localStorage", "location", "navigator", "performance",
    "process", "sessionStorage", "window",
];
