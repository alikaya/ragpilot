//! Scope analysis for Rust: the counterpart of [`super::scope`], writing the
//! same facts.
//!
//! Most receivers in Rust sit inside a wrapper (`Option<Arc<Symbol>>`), so
//! targets here carry three more operators, written as chain segments:
//!
//! | segment | meaning                                                        |
//! |---------|----------------------------------------------------------------|
//! | `[`     | wrapped once: `Option<T>`, `Result<T, _>`, `Vec<T>`, `Mutex<T>` |
//! | `{`     | a map with values of this type                                 |
//! | `~`     | a wrapper that also acts as its content (`State<T>`)           |
//! | `*`     | what is inside: `?`, a loop, `Some(x)`                         |
//! | `#`     | the element at an index                                        |
//! | `^`     | `.await`                                                       |
//! | `=name` | a field (a struct may have a method of the same name)          |
//! | `$1_0`  | what a function hands its argument 1, a closure, as argument 0 |
//!
//! Wrappers that are only ever seen through (`&`, `Box`, `Arc`, guards) are
//! dropped. Tuples are attributes of a made-up symbol `(offset)`: `(1234)::0`.
//!
//! What the methods of those wrappers return is known to `store::rust_std`.

use std::collections::HashMap;

use tree_sitter::{Node, Parser, Tree};

use super::scope::{children, leaf_of, ScopeFacts, EXTERNAL, UNKNOWN};

/// A macro call: which macro it is cannot be told from scopes alone.
pub const MACRO: &str = "!";

const TRANSPARENT: &[&str] = &[
    "Box", "Rc", "Arc", "Cow", "Pin", "Ref", "RefMut", "MutexGuard", "RwLockReadGuard", "RwLockWriteGuard",
    "OwnedMutexGuard", "OwnedRwLockReadGuard", "OwnedRwLockWriteGuard", "LazyLock", "Lazy", "LazyCell", "ManuallyDrop",
];
const CONTENT: &[&str] = &["State", "Extension", "Json", "Path", "Query", "Form", "Data", "Reverse", "Wrapping"];
const MAPS: &[&str] = &["HashMap", "BTreeMap", "IndexMap", "DashMap", "FxHashMap", "AHashMap"];
const WRAPPERS: &[&str] = &[
    "Option", "Result", "Vec", "VecDeque", "HashSet", "BTreeSet", "IndexSet", "FxHashSet", "BinaryHeap", "LinkedList",
    "SmallVec", "ArrayVec", "Mutex", "RwLock", "RefCell", "Cell", "OnceLock", "OnceCell", "Weak", "Peekable",
    "Receiver", "UnboundedReceiver", "JoinHandle", "ArcSwap", "Iter", "IterMut", "IntoIter",
];
/// Functions whose result type is a type parameter: nothing follows from the
/// function being external.
pub const GENERIC_RESULT: &[&str] = &[
    "into", "try_into", "from", "try_from", "parse", "json", "get", "get_mut", "get_ref", "map", "and_then", "collect",
    "default", "from_str", "from_slice", "from_reader", "from_value", "deserialize", "spawn", "spawn_blocking",
    "block_on", "timeout", "take", "replace", "once", "zip", "extract", "downcast", "downcast_ref", "downcast_mut",
    "fetch_one", "fetch_all", "fetch_optional", "query_as", "recv", "join", "with", "scope", "catch_unwind", "call",
    "unwrap_or_default", "to_owned", "lock", "load", "value", "key", "get_or_init", "get_or_try_init", "join_all",
];
/// Names in scope everywhere.
const PRELUDE: &[&str] = &[
    "Option", "Some", "None", "Result", "Ok", "Err", "Vec", "String", "Box", "ToString", "ToOwned", "Into", "From",
    "TryFrom", "TryInto", "Iterator", "IntoIterator", "DoubleEndedIterator", "ExactSizeIterator", "Extend", "Default",
    "Clone", "Copy", "Send", "Sync", "Sized", "Drop", "Fn", "FnMut", "FnOnce", "AsRef", "AsMut", "PartialEq", "Eq",
    "PartialOrd", "Ord", "Debug", "Hash", "Unpin", "Future", "IntoFuture", "drop", "str", "bool", "char", "u8", "u16",
    "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize", "f32", "f64",
];
/// Methods of `Option`, `Result` and iterators that hand each element to the
/// closure they are given.
const PER_ELEMENT: &[&str] = &[
    "map", "for_each", "filter", "filter_map", "find", "find_map", "any", "all", "flat_map", "and_then", "map_or",
    "map_or_else", "take_while", "skip_while", "map_while", "position", "inspect", "is_some_and", "is_ok_and",
    "is_none_or", "sort_by_key", "sort_unstable_by_key", "sort_by_cached_key", "max_by_key", "min_by_key", "retain",
    "retain_mut", "partition", "try_for_each", "dedup_by_key", "chunk_by", "sort_by", "sort_unstable_by", "max_by",
    "min_by", "dedup_by", "reduce", "update", "and_modify",
];

pub fn walk(root: Node, src: &str, ids: &HashMap<usize, String>) -> ScopeFacts {
    let mut w = Walker {
        src, ids,
        facts: ScopeFacts::default(),
        scopes: vec![Scope { module: Some(String::new()), ..Scope::default() }],
        prefix: String::new(),
        class: None,
        variants: HashMap::new(),
        closures: HashMap::new(),
        values: HashMap::new(),
    };
    w.items(root);
    w.statements(root);
    w.facts.types.sort();
    w.facts.types.dedup();
    w.facts
}

#[derive(Debug, Clone)]
struct Binding {
    target: Option<String>,
    /// An item or module, as opposed to a variable of that type.
    item: bool,
    /// `mod name`: lives beside a function of the same name.
    module: bool,
}

#[derive(Default)]
struct Scope {
    names: HashMap<String, Binding>,
    /// Targets of the `use …::*` in this scope.
    globs: Vec<String>,
    /// File-relative id when this is the scope of a module (empty for the
    /// file itself). Names outside it are not visible from inside.
    module: Option<String>,
    /// `use super::*`
    sees_parent: bool,
}

struct Walker<'a> {
    src: &'a str,
    ids: &'a HashMap<usize, String>,
    facts: ScopeFacts,
    scopes: Vec<Scope>,
    /// What the ids of definitions here start with.
    prefix: String,
    /// Target of `Self`.
    class: Option<String>,
    /// Variants of the enums seen so far, by target.
    variants: HashMap<String, Vec<&'a str>>,
    /// What type parameters bounded by `Fn(…)` are called with.
    closures: HashMap<&'a str, Vec<Ty>>,
    /// Types of the blocks, branches and closures already visited.
    values: HashMap<usize, Option<String>>,
}

type Ty = Option<String>;

/// `target` followed by one more chain segment.
fn then(target: &str, segment: &str) -> String {
    format!("{target}{}{segment}", if target.contains('|') { '.' } else { '|' })
}

fn member(target: Ty, name: &str) -> Ty {
    let t = target?;
    if t == EXTERNAL {
        return (!GENERIC_RESULT.contains(&name)).then_some(t);
    }
    Some(then(&t, name))
}

fn field(target: Ty, name: &str) -> Ty {
    if name.starts_with(|c: char| c.is_ascii_digit()) { member(target, name) } else { member(target, &format!("={name}")) }
}

fn inside(target: Ty) -> Ty {
    member(target, "*")
}

fn wrap(inner: Ty, with: &str) -> Ty {
    Some(then(inner.as_deref().unwrap_or(UNKNOWN), with))
}

fn external() -> Ty {
    Some(EXTERNAL.into())
}

fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() { name.to_string() } else { format!("{prefix}::{name}") }
}

/// The first type that says something; `External` only if nothing does better.
fn best(types: impl IntoIterator<Item = Ty>) -> Ty {
    let mut fallback = None;
    for t in types.into_iter().flatten() {
        if t != EXTERNAL && !t.starts_with(&format!("{UNKNOWN}|")) {
            return Some(t);
        }
        fallback = fallback.or(Some(t));
    }
    fallback
}

impl<'a> Walker<'a> {
    fn text(&self, n: Node) -> &'a str {
        &self.src[n.byte_range()]
    }

    fn bind(&mut self, name: &str, target: Ty, item: bool) {
        let scope = self.scopes.last_mut().expect("the file scope is never popped");
        scope.names.insert(name.to_string(), Binding { target, item, module: false });
    }

    fn scoped<T>(&mut self, scope: Scope, f: impl FnOnce(&mut Self) -> T) -> T {
        self.scopes.push(scope);
        let out = f(self);
        self.scopes.pop();
        out
    }

    /// Run `f` with ids starting at `prefix`.
    fn within<T>(&mut self, prefix: String, f: impl FnOnce(&mut Self) -> T) -> T {
        let outer = std::mem::replace(&mut self.prefix, prefix);
        let out = f(self);
        self.prefix = outer;
        out
    }

    fn module_target(id: &str) -> String {
        if id.is_empty() { "m:self".into() } else { format!("@{id}") }
    }

    fn lookup(&self, name: &str) -> Option<Binding> {
        self.find(name, |b| !b.module)
    }

    /// The innermost binding of a name that `fits` where it is used.
    fn find(&self, name: &str, fits: fn(&Binding) -> bool) -> Option<Binding> {
        // `use Kind::*` in a function: what it brings in is not known here, so
        // it only explains names that nothing else does.
        let mut local_glob = None;
        for scope in self.scopes.iter().rev() {
            if let Some(b) = scope.names.get(name).filter(|b| fits(b)) {
                return Some(b.clone());
            }
            let through_glob = |target: String| Some(Binding { target: Some(target), item: true, module: false });
            if let Some(g) = scope.globs.iter().find(|g| self.variants.get(*g).is_some_and(|v| v.contains(&name))) {
                return through_glob(then(g, name));
            }
            match &scope.module {
                Some(id) if !scope.globs.is_empty() => return local_glob.or(through_glob(then(&Self::module_target(id), name))),
                Some(_) if !scope.sees_parent => break,
                None if name.starts_with(char::is_uppercase) => {
                    let unknown = scope.globs.iter().find(|g| !self.variants.contains_key(*g));
                    local_glob = local_glob.or(unknown.and_then(|g| through_glob(then(g, name))));
                }
                _ => {}
            }
        }
        local_glob
    }

    // ─── Paths and types ─────────────────────────────────────────────────────

    /// The module `depth` levels above the current one.
    fn ancestor(&self, depth: usize) -> String {
        let modules: Vec<&String> = self.scopes.iter().filter_map(|s| s.module.as_ref()).collect();
        match modules.len().checked_sub(depth + 1) {
            Some(i) => Self::module_target(modules[i]),
            None => format!("m:{}", vec!["super"; depth + 1 - modules.len()].join("::")),
        }
    }

    /// What a path names.
    fn path(&self, n: Node) -> Ty {
        match n.kind() {
            "identifier" | "type_identifier" | "shorthand_field_identifier" | "primitive_type" => {
                let name = self.text(n);
                if name == "Self" {
                    return self.class.clone();
                }
                match self.find(name, |b| b.item) {
                    Some(b) => b.target,
                    None if PRELUDE.contains(&name) => external(),
                    // An upper-case name nothing binds comes out of a macro.
                    None if name.starts_with(char::is_uppercase) => None,
                    None => Some(format!("m:{name}")),
                }
            }
            "crate" => Some("m:crate".into()),
            "self" => Some(self.ancestor(0)),
            "super" => Some(self.ancestor(1)),
            "scoped_identifier" | "scoped_type_identifier" => {
                let name = self.text(n.child_by_field_name("name")?);
                let Some(base) = n.child_by_field_name("path") else {
                    return Some(format!("m:{name}")); // `::name`
                };
                if name == "super" {
                    let mut depth = 1;
                    let mut at = Some(base);
                    while let Some(b) = at {
                        depth += usize::from(b.kind() == "super" || b.child_by_field_name("name").is_some_and(|c| c.kind() == "super"));
                        at = b.child_by_field_name("path");
                    }
                    return Some(self.ancestor(depth));
                }
                // Evaluated once: a path can be very long.
                let on = self.path(base);
                if on.as_deref() == Some(EXTERNAL) {
                    // `Default::default`, `T::from`: known to be external, not
                    // what it returns.
                    return on;
                }
                member(on, name)
            }
            "generic_type" | "generic_type_with_turbofish" => self.path(n.child_by_field_name("type")?),
            "bracketed_type" | "qualified_type" => {
                let inner = n.child_by_field_name("type").or_else(|| children(n).into_iter().next())?;
                if inner.kind() == "qualified_type" { self.path(inner) } else { self.path_of_type(inner) }
            }
            "reference_type" => self.path(n.child_by_field_name("type")?),
            _ => None,
        }
    }

    fn path_of_type(&self, n: Node) -> Ty {
        match n.kind() {
            "reference_type" | "generic_type" | "type_identifier" | "scoped_type_identifier" | "primitive_type" => self.path(n),
            _ => None,
        }
    }

    /// The type a type expression denotes. `None` when it is not known, which
    /// includes `_`.
    fn ty(&mut self, n: Node) -> Ty {
        match n.kind() {
            "type_identifier" | "scoped_type_identifier" | "primitive_type" => self.path(n),
            "reference_type" | "pointer_type" => self.ty(n.child_by_field_name("type")?),
            "array_type" => {
                let inner = self.ty(n.child_by_field_name("element")?);
                wrap(inner, "[")
            }
            "tuple_type" => {
                let parts: Vec<Ty> = children(n).into_iter().map(|c| self.ty(c)).collect();
                self.tuple(n, parts)
            }
            "unit_type" | "never_type" | "function_type" => external(),
            "dynamic_type" | "abstract_type" => self.ty(n.child_by_field_name("trait")?),
            "bounded_type" => {
                let parts: Vec<Ty> = children(n).into_iter().filter(|c| c.kind() != "lifetime").map(|c| self.ty(c)).collect();
                best(parts)
            }
            "higher_ranked_trait_bound" => self.ty(n.child_by_field_name("type")?),
            "generic_type" => self.generic(n),
            "qualified_type" | "bracketed_type" => None,
            _ => None,
        }
    }

    fn generic(&mut self, n: Node) -> Ty {
        let name = n.child_by_field_name("type")?;
        let target = self.path(name);
        let args = n.child_by_field_name("type_arguments").map(children).unwrap_or_default();
        let types: Vec<Node> = args.iter().copied().filter(|a| !matches!(a.kind(), "lifetime" | "type_binding" | "block")).collect();
        let written = self.text(name).rsplit("::").next().unwrap_or("");
        let leaf = match &target {
            // `Result` is usually an alias of the crate's own.
            Some(t) if t.starts_with('@') && !matches!(written, "Result" | "Option") => return target,
            Some(t) if t != EXTERNAL => leaf_of(t).to_string(),
            _ => written.to_string(),
        };
        let leaf = leaf.as_str();
        let first = types.first().copied();
        if TRANSPARENT.contains(&leaf) {
            return first.and_then(|t| self.ty(t));
        }
        if CONTENT.contains(&leaf) && first.is_some() {
            let inner = first.and_then(|t| self.ty(t));
            return wrap(inner, "~");
        }
        if MAPS.contains(&leaf) {
            let value = types.get(1).copied().and_then(|t| self.ty(t));
            return wrap(value, "{");
        }
        if WRAPPERS.contains(&leaf) {
            let inner = first.and_then(|t| self.ty(t));
            return wrap(inner, "[");
        }
        let bound = args.iter().find(|a| a.kind() == "type_binding").and_then(|a| a.child_by_field_name("type"));
        match leaf {
            "Iterator" | "IntoIterator" | "DoubleEndedIterator" | "ExactSizeIterator" | "Stream" => {
                let inner = bound.and_then(|t| self.ty(t));
                wrap(inner, "[")
            }
            // Awaiting leaves any type but an `IntoFuture` as it is.
            "Future" => bound.and_then(|t| self.ty(t)),
            _ => target,
        }
    }

    fn tuple(&mut self, n: Node, parts: Vec<Ty>) -> Ty {
        let id = format!("({})", n.start_byte());
        for (i, part) in parts.into_iter().enumerate() {
            self.fact(format!("{id}::{i}"), part);
        }
        Some(format!("@{id}"))
    }

    fn fact(&mut self, owner: String, ty: Ty) {
        if let Some(ty) = ty {
            self.facts.types.push((owner, ty));
        }
    }

    /// Whether a type leaves something to inference.
    fn has_hole(&self, n: Node) -> bool {
        (n.kind() == "type_identifier" && self.text(n) == "_") || n.kind() == "_" || children(n).into_iter().any(|c| self.has_hole(c))
    }

    /// Bind type parameters to the trait they are bounded by.
    fn type_params(&mut self, n: Node) {
        let mut bounds: Vec<(&'a str, Vec<Node>)> = Vec::new();
        for p in n.child_by_field_name("type_parameters").map(children).unwrap_or_default() {
            if let Some(name) = p.child_by_field_name("name") {
                let bound = p.child_by_field_name("bounds").map(children).unwrap_or_default();
                bounds.push((self.text(name), bound));
            }
        }
        for clause in children(n).into_iter().filter(|c| c.kind() == "where_clause") {
            for p in children(clause) {
                let (Some(left), Some(bound)) = (p.child_by_field_name("left"), p.child_by_field_name("bounds")) else { continue };
                let name = self.text(left);
                match bounds.iter_mut().find(|(n, _)| *n == name) {
                    Some((_, b)) => b.extend(children(bound)),
                    None if left.kind() == "type_identifier" && name != "Self" => bounds.push((name, children(bound))),
                    None => {}
                }
            }
        }
        for (name, _) in &bounds {
            self.bind(name, None, true);
        }
        for (name, bound) in bounds {
            if let Some(args) = bound.iter().find_map(|b| self.closure_arguments(*b)) {
                self.closures.insert(name, args);
            }
            let mut types: Vec<Ty> = bound.into_iter().filter(|b| b.kind() != "lifetime").map(|b| self.ty(b)).collect();
            types.retain(|t| t.as_deref() != Some(EXTERNAL));
            // Two traits of the project: either may be meant.
            let one = types.len() == 1;
            self.bind(name, types.pop().flatten().filter(|_| one), true);
        }
    }

    /// The argument types of a closure type: `impl Fn(A, B)`, `Box<dyn Fn(A)>`
    /// or a parameter bounded by one.
    fn closure_arguments(&mut self, n: Node) -> Option<Vec<Ty>> {
        match n.kind() {
            "function_type" => {
                let parameters = children(n.child_by_field_name("parameters")?);
                Some(parameters.into_iter().map(|p| {
                    let t = p.child_by_field_name("type").unwrap_or(p);
                    self.ty(t)
                }).collect())
            }
            "type_identifier" => self.closures.get(self.text(n)).cloned(),
            "abstract_type" | "dynamic_type" | "reference_type" | "bounded_type" | "generic_type" | "type_arguments"
            | "higher_ranked_trait_bound" => children(n).into_iter().find_map(|c| self.closure_arguments(c)),
            _ => None,
        }
    }

    // ─── Items ───────────────────────────────────────────────────────────────

    /// Bind the items of a block or module: they are visible throughout it.
    fn items(&mut self, body: Node) {
        let mut uses = Vec::new();
        for c in children(body) {
            match c.kind() {
                "function_item" | "function_signature_item" | "struct_item" | "enum_item" | "union_item"
                | "trait_item" | "type_item" | "const_item" | "static_item" | "mod_item" => {
                    let Some(name) = c.child_by_field_name("name") else { continue };
                    let name = self.text(name);
                    let target = if c.kind() == "mod_item" && c.child_by_field_name("body").is_none() {
                        then(&self.ancestor(0), name)
                    } else {
                        format!("@{}", join(&self.prefix, name))
                    };
                    if c.kind() == "enum_item" {
                        let names = c.child_by_field_name("body").map(children).unwrap_or_default().into_iter()
                            .filter_map(|v| v.child_by_field_name("name")).map(|n| self.text(n)).collect();
                        self.variants.insert(target.clone(), names);
                    }
                    let scope = self.scopes.last_mut().expect("the file scope is never popped");
                    let module = c.kind() == "mod_item";
                    if module && scope.names.contains_key(name) { continue }
                    scope.names.insert(name.to_string(), Binding { target: Some(target), item: true, module });
                }
                "use_declaration" => uses.push(c),
                "foreign_mod_item" => {
                    if let Some(b) = c.child_by_field_name("body") { self.items(b) }
                }
                _ => {}
            }
        }
        // A `use` may start from a name another one brings in.
        for _ in 0..2 {
            for u in &uses {
                let mut found = Vec::new();
                if let Some(tree) = u.child_by_field_name("argument") {
                    self.use_tree(tree, None, &mut found);
                }
                self.apply_use(found);
            }
        }
        let scope = self.scopes.last().expect("the file scope is never popped");
        if let Some(module) = scope.module.clone() {
            let mut rows: Vec<(String, String)> = Vec::new();
            for u in &uses {
                let mut found = Vec::new();
                if let Some(tree) = u.child_by_field_name("argument") {
                    self.use_tree(tree, None, &mut found);
                }
                rows.extend(found.into_iter().map(|(name, target)| (join(&module, &name), target)));
            }
            self.facts.bindings.extend(rows);
        }
    }

    fn apply_use(&mut self, found: Vec<(String, String)>) {
        let parent = self.ancestor(1);
        for (name, target) in found {
            if name != "*" {
                if name != "_" { self.bind(&name, Some(target), true) }
                continue;
            }
            let inline = self.scopes.iter().filter(|s| s.module.is_some()).count() > 1;
            let scope = self.scopes.last_mut().expect("the file scope is never popped");
            if target == parent && inline && scope.module.is_some() {
                scope.sees_parent = true;
            } else if !target.starts_with("m:std|") && !scope.globs.contains(&target) {
                scope.globs.push(target);
            }
        }
    }

    /// Flatten a `use` tree into `(local name, target)`.
    fn use_tree(&self, n: Node, base: Option<&str>, out: &mut Vec<(String, String)>) {
        let target = |n: Node| match base {
            None => self.use_path(n),
            Some(b) => Some(self.text(n).split("::").map(str::trim).fold(b.to_string(), |t, s| {
                if s == "self" { t } else { then(&t, s) }
            })),
        };
        match n.kind() {
            "use_list" => for c in children(n) { self.use_tree(c, base, out) },
            "scoped_use_list" => {
                let prefix = match n.child_by_field_name("path") {
                    Some(p) => target(p),
                    None => None,
                };
                if let Some(list) = n.child_by_field_name("list") {
                    self.use_tree(list, prefix.as_deref(), out);
                }
            }
            "use_wildcard" => {
                if let Some(t) = children(n).first().and_then(|p| target(*p)).or(base.map(String::from)) {
                    out.push(("*".into(), t));
                }
            }
            "use_as_clause" => {
                if let (Some(p), Some(a)) = (n.child_by_field_name("path"), n.child_by_field_name("alias")) {
                    if let Some(t) = target(p) { out.push((self.text(a).into(), t)) }
                }
            }
            "self" => {
                if let Some(b) = base { out.push((leaf_of(b).into(), b.into())) }
            }
            _ => {
                let name = self.text(n).rsplit("::").next().unwrap_or("").trim();
                if let Some(t) = target(n) { out.push((name.into(), t)) }
            }
        }
    }

    fn use_path(&self, n: Node) -> Ty {
        // `use foo;` and the first segment of a path: a crate, unless the
        // module has a `foo` of its own.
        if n.kind() == "identifier" {
            let name = self.text(n);
            let own = self.find(name, |b| b.item).and_then(|b| b.target);
            return Some(own.filter(|t| leaf_of(t) == name && !t.starts_with(&format!("m:{name}|")))
                .unwrap_or_else(|| format!("m:{name}")));
        }
        if n.kind() == "scoped_identifier" {
            if let (Some(base), Some(name)) = (n.child_by_field_name("path"), n.child_by_field_name("name")) {
                if name.kind() != "super" && self.text(name) != "super" {
                    return Some(then(&self.use_path(base)?, self.text(name)));
                }
            }
        }
        self.path(n)
    }

    fn visit_children(&mut self, n: Node) {
        for c in children(n) {
            self.visit(c);
        }
    }

    fn statements(&mut self, n: Node) {
        self.visit_children(n);
    }

    fn function(&mut self, n: Node) {
        let id = self.ids.get(&n.start_byte()).cloned();
        let own = id.clone().unwrap_or_else(|| self.prefix.clone());
        self.within(own, |w| w.scoped(Scope::default(), |w| {
            w.type_params(n);
            if let Some(id) = &id {
                let ret = match n.child_by_field_name("return_type") {
                    Some(t) => w.ty(t),
                    None => external(),
                };
                w.fact(id.clone(), ret);
            }
            let mut position = 0;
            for p in n.child_by_field_name("parameters").map(children).unwrap_or_default() {
                if p.kind() == "self_parameter" {
                    let class = w.class.clone();
                    w.bind("self", class, false);
                } else if let (Some(pattern), Some(t)) = (p.child_by_field_name("pattern"), p.child_by_field_name("type")) {
                    if let (Some(args), Some(id)) = (w.closure_arguments(t), &id) {
                        for (i, arg) in args.into_iter().enumerate() {
                            w.fact(format!("{id}::${position}_{i}"), arg);
                        }
                    }
                    position += 1;
                    let t = w.ty(t);
                    w.pattern(pattern, t);
                    if w.text(pattern) == "self" {
                        let class = w.class.clone();
                        w.bind("self", class, false);
                    }
                }
            }
            if let Some(body) = n.child_by_field_name("body") { w.visit(body) }
        }));
    }

    /// Fields of a struct or enum variant as attributes of `owner`.
    fn fields(&mut self, owner: &str, body: Node) {
        if body.kind() == "ordered_field_declaration_list" {
            let mut c = body.walk();
            let types: Vec<Node> = body.children_by_field_name("type", &mut c).collect();
            for (i, t) in types.into_iter().enumerate() {
                let t = self.ty(t);
                self.fact(format!("{owner}::{i}"), t);
            }
            return;
        }
        for f in children(body) {
            if let (Some(name), Some(t)) = (f.child_by_field_name("name"), f.child_by_field_name("type")) {
                let t = self.ty(t);
                self.fact(format!("{owner}::={}", self.text(name)), t);
            }
        }
    }

    /// `#[derive(Walk)]` implements `Walk`, should it be a trait of ours.
    fn derives(&mut self, item: Node, id: &str) {
        let mut at = item.prev_named_sibling();
        while let Some(a) = at.filter(|a| matches!(a.kind(), "attribute_item" | "line_comment" | "block_comment")) {
            if let Some(list) = self.text(a).strip_prefix("#[derive(").and_then(|t| t.split(')').next()) {
                for name in list.split(',').map(str::trim).filter(|n| !n.is_empty() && !PRELUDE.contains(n)) {
                    let leaf = name.rsplit("::").next().unwrap_or(name);
                    if let Some(target) = self.find(leaf, |b| b.item).and_then(|b| b.target) {
                        self.facts.bases.push((id.to_string(), target));
                    }
                }
            }
            at = a.prev_named_sibling();
        }
    }

    fn implementation(&mut self, n: Node) {
        self.scoped(Scope::default(), |w| {
            w.type_params(n);
            let Some(subject) = n.child_by_field_name("type") else { return };
            let mut named = subject;
            while named.kind() == "reference_type" {
                let Some(t) = named.child_by_field_name("type") else { break };
                named = t;
            }
            let target = w.ty(named);
            let name = match named.kind() {
                "generic_type" => named.child_by_field_name("type").unwrap_or(named),
                _ => named,
            };
            let name = w.text(name).rsplit("::").next().unwrap_or("");
            let id = join(&w.prefix, name);
            if w.scopes.last().is_some_and(|s| s.names.contains_key(name)) {
                // `impl<T: Walk> Tree for T` is for any type.
                w.facts.impls.push((id.clone(), UNKNOWN.into()));
            } else if target.as_deref() != Some(format!("@{id}").as_str()) {
                w.facts.impls.push((id.clone(), target.clone().unwrap_or_else(|| UNKNOWN.into())));
            }
            if let Some(t) = n.child_by_field_name("trait") {
                let base = w.path(t).unwrap_or_else(|| UNKNOWN.into());
                w.facts.bases.push((id.clone(), base));
            }
            let outer = std::mem::replace(&mut w.class, target);
            if let Some(body) = n.child_by_field_name("body") {
                w.within(id, |w| w.statements(body));
            }
            w.class = outer;
        });
    }

    fn trait_item(&mut self, n: Node) {
        let Some(id) = self.ids.get(&n.start_byte()).cloned() else { return };
        self.scoped(Scope::default(), |w| {
            w.type_params(n);
            for b in n.child_by_field_name("bounds").map(children).unwrap_or_default() {
                if b.kind() == "lifetime" { continue }
                let base = w.ty(b).unwrap_or_else(|| UNKNOWN.into());
                w.facts.bases.push((id.clone(), base));
            }
            let outer = w.class.replace(format!("@{id}"));
            if let Some(body) = n.child_by_field_name("body") {
                for a in children(body).into_iter().filter(|c| c.kind() == "associated_type") {
                    if let (Some(name), Some(b)) = (a.child_by_field_name("name"), a.child_by_field_name("bounds")) {
                        let bound = children(b).into_iter().filter(|b| b.kind() != "lifetime").map(|b| w.ty(b)).collect::<Vec<_>>();
                        w.fact(format!("{id}::{}", w.text(name)), best(bound));
                    }
                }
                w.within(id, |w| w.statements(body));
            }
            w.class = outer;
        });
    }

    fn visit(&mut self, n: Node) {
        match n.kind() {
            "function_item" | "function_signature_item" => self.function(n),
            "impl_item" => self.implementation(n),
            "trait_item" => self.trait_item(n),
            "use_declaration" | "line_comment" | "block_comment" | "attribute_item" | "macro_definition" => {}
            "mod_item" => {
                let (Some(name), Some(body)) = (n.child_by_field_name("name"), n.child_by_field_name("body")) else { return };
                let id = join(&self.prefix, self.text(name));
                let class = self.class.take();
                self.within(id.clone(), |w| w.scoped(Scope { module: Some(id), ..Scope::default() }, |w| {
                    w.items(body);
                    w.statements(body);
                }));
                self.class = class;
            }
            "struct_item" | "union_item" | "enum_item" => {
                let (Some(name), Some(body)) = (n.child_by_field_name("name"), n.child_by_field_name("body")) else { return };
                let id = join(&self.prefix, self.text(name));
                self.derives(n, &id);
                self.scoped(Scope::default(), |w| {
                    w.type_params(n);
                    let class = w.class.replace(format!("@{id}"));
                    if n.kind() != "enum_item" {
                        w.fields(&id, body);
                    }
                    for v in children(body).into_iter().filter(|v| v.kind() == "enum_variant") {
                        let Some(name) = v.child_by_field_name("name") else { continue };
                        let variant = format!("{id}::{}", w.text(name));
                        w.fact(variant.clone(), Some(format!("@{id}")));
                        if let Some(b) = v.child_by_field_name("body") { w.fields(&variant, b) }
                    }
                    w.class = class;
                });
            }
            "type_item" | "const_item" | "static_item" => {
                if let Some(v) = n.child_by_field_name("value") { self.visit(v) }
                if let (Some(name), Some(t)) = (n.child_by_field_name("name"), n.child_by_field_name("type")) {
                    let id = join(&self.prefix, self.text(name));
                    self.scoped(Scope::default(), |w| {
                        w.type_params(n);
                        let t = w.ty(t);
                        w.fact(id, t);
                    });
                }
            }
            "block" => {
                let value = self.scoped(Scope::default(), |w| {
                    w.items(n);
                    w.statements(n);
                    let tail = children(n).into_iter().rfind(|c| !c.kind().ends_with("comment"))?;
                    // `if`/`match` as the last line parse as a statement.
                    let tail = match tail.kind() {
                        "expression_statement" if !w.text(tail).ends_with(';') => children(tail).into_iter().next()?,
                        _ => tail,
                    };
                    w.eval(tail)
                });
                self.values.insert(n.id(), value);
            }
            "let_declaration" => {
                let value = n.child_by_field_name("value");
                if let Some(v) = value { self.visit(v) }
                if let Some(e) = n.child_by_field_name("alternative") { self.visit(e) }
                let declared = match n.child_by_field_name("type") {
                    Some(t) if !self.has_hole(t) => self.ty(t),
                    _ => None,
                };
                let ty = declared.or_else(|| value.and_then(|v| self.eval(v)));
                if let Some(p) = n.child_by_field_name("pattern") { self.pattern(p, ty) }
            }
            "let_condition" => {
                let Some(v) = n.child_by_field_name("value") else { return };
                self.visit(v);
                let ty = self.eval(v);
                if let Some(p) = n.child_by_field_name("pattern") { self.pattern(p, ty) }
            }
            "if_expression" | "while_expression" => {
                let value = self.scoped(Scope::default(), |w| {
                    if let Some(c) = n.child_by_field_name("condition") { w.visit(c) }
                    let body = n.child_by_field_name("consequence").or(n.child_by_field_name("body"))?;
                    w.visit(body);
                    w.eval(body)
                });
                let other = n.child_by_field_name("alternative").and_then(|e| children(e).into_iter().next());
                let other = other.and_then(|e| { self.visit(e); self.eval(e) });
                self.values.insert(n.id(), best([value, other]));
            }
            "match_expression" => {
                let Some(v) = n.child_by_field_name("value") else { return };
                self.visit(v);
                let on = self.eval(v);
                let mut arms = Vec::new();
                for arm in n.child_by_field_name("body").map(children).unwrap_or_default() {
                    if arm.kind() != "match_arm" { continue }
                    arms.push(self.scoped(Scope::default(), |w| {
                        if let Some(p) = arm.child_by_field_name("pattern") {
                            if let Some(inner) = children(p).first() { w.pattern(*inner, on.clone()) }
                            if let Some(c) = p.child_by_field_name("condition") { w.visit(c) }
                        }
                        let value = arm.child_by_field_name("value")?;
                        w.visit(value);
                        w.eval(value)
                    }));
                }
                self.values.insert(n.id(), best(arms));
            }
            "for_expression" => {
                let Some(v) = n.child_by_field_name("value") else { return };
                self.visit(v);
                let element = inside(self.eval(v));
                self.scoped(Scope::default(), |w| {
                    if let Some(p) = n.child_by_field_name("pattern") { w.pattern(p, element) }
                    if let Some(b) = n.child_by_field_name("body") { w.visit(b) }
                });
            }
            "closure_expression" => { self.closure(n, Vec::new()); }
            "call_expression" => self.call(n),
            _ => self.visit_children(n),
        }
    }

    // ─── Expressions ─────────────────────────────────────────────────────────

    /// Walk a closure once, its parameters having the given types, and return
    /// the type of its body.
    fn closure(&mut self, n: Node, params: Vec<Ty>) -> Ty {
        if let Some(seen) = self.values.get(&n.id()) {
            return seen.clone();
        }
        let value = self.scoped(Scope::default(), |w| {
            let patterns = n.child_by_field_name("parameters").map(children).unwrap_or_default();
            for (i, p) in patterns.into_iter().enumerate() {
                let given = params.get(i).cloned().flatten();
                match (p.child_by_field_name("pattern"), p.child_by_field_name("type")) {
                    (Some(inner), Some(t)) if p.kind() == "parameter" => {
                        let t = w.ty(t).or(given);
                        w.pattern(inner, t);
                    }
                    _ => w.pattern(p, given),
                }
            }
            let declared = n.child_by_field_name("return_type").and_then(|t| w.ty(t));
            let body = n.child_by_field_name("body")?;
            w.visit(body);
            declared.or_else(|| w.eval(body))
        });
        self.values.insert(n.id(), value.clone());
        value
    }

    /// `f` and `f::<T>` are called alike.
    fn callee<'t>(&self, call: Node<'t>) -> Option<(Node<'t>, Option<Node<'t>>)> {
        let f = call.child_by_field_name("function")?;
        Some(match f.kind() {
            "generic_function" => (f.child_by_field_name("function")?, f.child_by_field_name("type_arguments")),
            _ => (f, None),
        })
    }

    fn call(&mut self, n: Node) {
        let Some((f, _)) = self.callee(n) else { return };
        let mut callee = None;
        match f.kind() {
            "identifier" => {
                let target = match self.lookup(self.text(f)) {
                    _ if PRELUDE.contains(&self.text(f)) => EXTERNAL.into(),
                    Some(b) if b.item => b.target.unwrap_or_else(|| UNKNOWN.into()),
                    _ => EXTERNAL.into(),
                };
                callee = Some(target.clone());
                self.facts.targets.insert(f.start_byte(), target);
            }
            "scoped_identifier" => {
                if let Some(name) = f.child_by_field_name("name") {
                    let target = self.path(f).unwrap_or_else(|| UNKNOWN.into());
                    callee = Some(target.clone());
                    self.facts.targets.insert(name.start_byte(), target);
                }
            }
            "field_expression" => {
                if let (Some(value), Some(field)) = (f.child_by_field_name("value"), f.child_by_field_name("field")) {
                    self.visit(value);
                    let target = match self.eval(value) {
                        Some(t) if t == EXTERNAL => t,
                        Some(t) => then(&t, self.text(field)),
                        None => UNKNOWN.into(),
                    };
                    callee = Some(target.clone());
                    self.facts.targets.insert(field.start_byte(), target);
                    let element = PER_ELEMENT.contains(&self.text(field)).then(|| self.eval(value));
                    let fold = matches!(self.text(field), "fold" | "try_fold").then(|| self.eval(value));
                    for a in n.child_by_field_name("arguments").map(children).unwrap_or_default() {
                        if a.kind() != "closure_expression" { continue }
                        if let Some(on) = &element {
                            let e = inside(on.clone());
                            self.closure(a, vec![e.clone(), e]);
                        } else if let Some(on) = &fold {
                            self.closure(a, vec![None, inside(on.clone())]);
                        }
                    }
                }
            }
            _ => self.visit(f),
        }
        let callee = callee.filter(|t| t.contains('|') || t.starts_with('@'));
        for (j, a) in n.child_by_field_name("arguments").map(children).unwrap_or_default().into_iter().enumerate() {
            if a.kind() != "closure_expression" {
                self.visit(a);
            } else if !self.values.contains_key(&a.id()) {
                let count = a.child_by_field_name("parameters").map_or(0, |p| p.named_child_count());
                let given = (0..count).map(|i| callee.as_ref().map(|t| then(t, &format!("${j}_{i}")))).collect();
                self.closure(a, given);
            }
        }
    }

    /// The type of an expression that has been visited.
    fn eval(&mut self, n: Node) -> Ty {
        match n.kind() {
            "identifier" => self.lookup(self.text(n)).and_then(|b| b.target),
            "self" => self.lookup("self").and_then(|b| b.target),
            "scoped_identifier" => self.path(n),
            "field_expression" => {
                let on = self.eval(n.child_by_field_name("value")?);
                let name = self.text(n.child_by_field_name("field")?);
                field(on, name)
            }
            "try_expression" => { let v = self.eval(children(n).into_iter().next()?); inside(v) }
            "await_expression" => { let v = self.eval(children(n).into_iter().next()?); member(v, "^") }
            "parenthesized_expression" | "reference_expression" =>
                self.eval(n.child_by_field_name("value").or_else(|| children(n).into_iter().find(|c| c.kind() != "mutable_specifier"))?),
            "unary_expression" => match self.text(n).starts_with('*') {
                true => self.eval(children(n).into_iter().next()?),
                false => external(),
            },
            "index_expression" => {
                let kids = children(n);
                let on = self.eval(*kids.first()?);
                if kids.get(1).is_some_and(|i| i.kind() == "range_expression") { on } else { member(on, "#") }
            }
            "struct_expression" => self.path(n.child_by_field_name("name")?),
            "type_cast_expression" => self.ty(n.child_by_field_name("type")?),
            "tuple_expression" => {
                let parts: Vec<Ty> = children(n).into_iter().map(|c| self.eval(c)).collect();
                self.tuple(n, parts)
            }
            "array_expression" => {
                let first = children(n).into_iter().next().and_then(|c| self.eval(c));
                wrap(first, "[")
            }
            "unsafe_block" | "async_block" | "const_block" | "try_block" => {
                let inner = children(n).into_iter().rfind(|c| c.kind() == "block")?;
                self.eval(inner)
            }
            "block" | "if_expression" | "match_expression" | "closure_expression" => self.values.get(&n.id()).cloned().flatten(),
            "call_expression" => self.eval_call(n),
            "binary_expression" => match n.child_by_field_name("operator").map(|o| self.text(o)) {
                Some("+" | "-" | "*" | "/" | "|" | "&" | "%") => self.eval(n.child_by_field_name("left")?).filter(|t| t == EXTERNAL),
                _ => external(),
            },
            k if k.ends_with("_literal") || matches!(k, "unit_expression" | "range_expression") => external(),
            _ => None,
        }
    }

    fn argument(&mut self, call: Node, i: usize) -> Ty {
        let a = call.child_by_field_name("arguments").map(children)?.into_iter().nth(i)?;
        self.eval(a)
    }

    fn eval_call(&mut self, n: Node) -> Ty {
        let (f, turbofish) = self.callee(n)?;
        if f.kind() == "field_expression" {
            return self.eval_method(n, f, turbofish);
        }
        let target = match f.kind() {
            "identifier" => match self.lookup(self.text(f)) {
                Some(b) if !self.text(f).ends_with('_') && !PRELUDE.contains(&self.text(f)) => {
                    // Of a closure in a variable, the type of its body is kept.
                    b.target.filter(|t| b.item || t != EXTERNAL)
                }
                _ => return self.eval_macro_or_prelude(n, self.text(f)),
            },
            "scoped_identifier" => self.path(f),
            _ => return None,
        };
        let (name, on) = (
            self.text(f).rsplit("::").next().unwrap_or("").trim(),
            f.child_by_field_name("path").map(|p| match p.child_by_field_name("type") {
                Some(t) => self.text(t),
                None => self.text(p),
            }).map(|p| p.rsplit("::").next().unwrap_or(p)).unwrap_or(""),
        );
        // `use tokio::sync::Mutex as Lock`
        let known = f.child_by_field_name("path").and_then(|p| self.path(p));
        let on = match &known {
            Some(t) if t.starts_with('@') || t.starts_with("m:crate") => "",
            Some(t) if t != EXTERNAL => leaf_of(t),
            _ => on,
        };
        if let Some(t) = turbofish.filter(|_| GENERIC_RESULT.contains(&name)) {
            let t = self.turbofish(t);
            return wrap(t, "[");
        }
        if TRANSPARENT.contains(&on) && matches!(name, "new" | "clone" | "from" | "pin") || (on == "mem" && matches!(name, "take" | "replace")) {
            return self.argument(n, 0);
        }
        if WRAPPERS.contains(&on) {
            return match name {
                "new" | "from" if matches!(on, "Mutex" | "RwLock" | "RefCell" | "Cell") => { let a = self.argument(n, 0); wrap(a, "[") }
                _ => wrap(None, "["),
            };
        }
        if MAPS.contains(&on) {
            return wrap(None, "{");
        }
        match target {
            Some(t) if t == EXTERNAL && GENERIC_RESULT.contains(&name) => None,
            t => t,
        }
    }

    fn eval_macro_or_prelude(&mut self, n: Node, name: &str) -> Ty {
        match name {
            "Some" | "Ok" => { let a = self.argument(n, 0); wrap(a, "[") }
            "vec_" => { let a = self.argument(n, 0); wrap(a, "[") }
            "Err" => wrap(None, "["),
            "dbg_" => self.argument(n, 0),
            "format_" | "concat_" | "stringify_" | "env_" | "include_str_" | "anyhow_" | "line_" | "file_" => external(),
            _ => None,
        }
    }

    /// The last type between the angle brackets that is written out.
    fn turbofish(&mut self, args: Node) -> Ty {
        let t = children(args).into_iter().rfind(|t| t.kind() != "lifetime" && !self.has_hole(*t))?;
        self.ty(t)
    }

    fn eval_method(&mut self, n: Node, f: Node, turbofish: Option<Node>) -> Ty {
        let name = self.text(f.child_by_field_name("field")?);
        let value = f.child_by_field_name("value")?;
        let args = n.child_by_field_name("arguments").map(children).unwrap_or_default();
        // What a closure (or function passed by name) returns.
        let given = args.last().and_then(|a| match a.kind() {
            "closure_expression" | "identifier" | "scoped_identifier" => self.eval(*a),
            _ => None,
        });
        match name {
            "map" | "then" => return wrap(given, "["),
            "and_then" | "filter_map" | "flat_map" | "find_map" | "map_while" | "map_or" | "map_or_else" => return given,
            "then_some" => { let a = self.argument(n, 0); return wrap(a, "[") }
            "fold" => return self.argument(n, 0),
            _ => {}
        }
        if let Some(t) = turbofish {
            if name == "collect" {
                let on = self.eval(value);
                return match children(t).into_iter().next() {
                    Some(t) if !self.has_hole(t) => self.ty(t),
                    // `collect::<Result<Vec<_>, _>>()`
                    Some(t) if self.text(t).starts_with("Result") || self.text(t).starts_with("Option") => wrap(on, "["),
                    _ => on,
                };
            }
            if GENERIC_RESULT.contains(&name) {
                let t = self.turbofish(t);
                return wrap(t, "[");
            }
        }
        let on = self.eval(value);
        member(on, name)
    }

    // ─── Patterns ────────────────────────────────────────────────────────────

    /// Bind the names of a pattern matched against a value of type `ty`.
    fn pattern(&mut self, n: Node, ty: Ty) {
        match n.kind() {
            "identifier" | "shorthand_field_identifier" => {
                let name = self.text(n);
                // `None`, `MAX`: matched against, not bound.
                if !name.starts_with(char::is_uppercase) {
                    self.bind(name, ty, false);
                }
            }
            "tuple_pattern" | "tuple_struct_pattern" | "slice_pattern" => {
                let on = n.child_by_field_name("type");
                let name = on.map(|t| self.text(t).rsplit("::").next().unwrap_or("")).unwrap_or("");
                let path = on.and_then(|t| self.path(t));
                let mut counted = true;
                let parts = children(n).into_iter().filter(|c| Some(*c) != on);
                for (i, c) in parts.enumerate() {
                    counted &= c.kind() != "remaining_field_pattern";
                    let part = if n.kind() == "slice_pattern" || matches!(name, "Some" | "Ok") {
                        inside(ty.clone())
                    } else if name == "Err" || !counted {
                        None
                    } else if on.is_none() {
                        member(ty.clone(), &i.to_string())
                    } else if CONTENT.contains(&name) {
                        inside(ty.clone())
                    } else {
                        member(path.clone(), &i.to_string())
                    };
                    self.pattern(c, part);
                }
            }
            "struct_pattern" => {
                let on = n.child_by_field_name("type").and_then(|t| self.path(t));
                for f in children(n).into_iter().filter(|c| c.kind() == "field_pattern") {
                    let Some(name) = f.child_by_field_name("name") else { continue };
                    let part = field(on.clone(), self.text(name));
                    self.pattern(f.child_by_field_name("pattern").unwrap_or(name), part);
                }
            }
            "captured_pattern" => {
                for c in children(n) { self.pattern(c, ty.clone()) }
            }
            "mut_pattern" | "ref_pattern" | "reference_pattern" | "or_pattern" | "match_pattern" => {
                for c in children(n).into_iter().filter(|c| c.kind() != "mutable_specifier") {
                    self.pattern(c, ty.clone());
                }
            }
            _ => {}
        }
    }
}

/// The crate a `Cargo.toml` builds, for paths that start with its name.
pub fn manifest(path: &str, content: &str) -> ScopeFacts {
    let mut facts = ScopeFacts::default();
    let Ok(doc) = content.parse::<toml::Table>() else { return facts };
    let text = |section: &str, key: &str| doc.get(section)?.get(key)?.as_str();
    if let Some(name) = text("lib", "name").or(text("package", "name")) {
        let dir = path.strip_suffix("Cargo.toml").unwrap_or("");
        let root = text("lib", "path").unwrap_or("src/lib.rs");
        facts.crates.push((name.replace('-', "_"), format!("{dir}{}", root.trim_start_matches("./"))));
    }
    facts
}

// ─── Macros ──────────────────────────────────────────────────────────────────

/// The parser leaves macro arguments as bare tokens, and with them every call
/// inside an `assert_eq!` or `format!`. Rewrite each `name!(…)` whose
/// arguments read as expressions into a call of `name_(…)`. All offsets stay
/// where they were. `None` when there is nothing to rewrite.
pub fn expose_macro_arguments(parser: &mut Parser, tree: &Tree, src: &str) -> Option<(Tree, String)> {
    let mut out = src.as_bytes().to_vec();
    if !rewrite(parser, tree.root_node(), src, 0, &mut out, 0) {
        return None;
    }
    let text = String::from_utf8(out).ok()?;
    let new = parser.parse(&text, None)?;
    (tree.root_node().has_error() || !new.root_node().has_error()).then_some((new, text))
}

const MAX_MACRO_DEPTH: usize = 8;

/// Rewrite the macros below `n`, whose text is `src`, in `out`, which starts
/// `skip` bytes into `src`.
fn rewrite(parser: &mut Parser, n: Node, src: &str, skip: usize, out: &mut [u8], depth: usize) -> bool {
    let bytes = src.as_bytes();
    let mut changed = false;
    let mut open = vec![n];
    while let Some(n) = open.pop() {
        if n.kind() != "macro_invocation" {
            open.extend(children(n));
            continue;
        }
        let (Some(name), Some(args)) = (n.child_by_field_name("macro"), children(n).into_iter().find(|c| c.kind() == "token_tree")) else { continue };
        let (start, end) = (args.start_byte(), args.end_byte());
        let bang = name.end_byte();
        if bytes.get(bang) != Some(&b'!') || depth >= MAX_MACRO_DEPTH {
            continue;
        }
        let leaf = src[name.byte_range()].rsplit("::").next().unwrap_or("");
        let item = n.parent().filter(|p| matches!(p.kind(), "declaration_list" | "source_file"));
        // In unfinished code the closing bracket may be missing.
        let closed = matches!(bytes.get(end.wrapping_sub(1)), Some(b')' | b']' | b'}'));
        let Some(inner) = src.get(start + 1..end.saturating_sub(1)).filter(|_| closed) else { continue };
        if bytes[start] == b'{' {
            if item.is_some() || leaf.contains("quote") { continue }
            let inner = match leaf {
                // `select! { pattern = future => body, … }`
                "select" => branches(parser, inner, depth),
                _ => in_function(parser, "fn f(){", inner, depth),
            };
            let Some(inner) = inner else { continue };
            out[name.start_byte() - skip..=bang - skip].fill(b' ');
            out[start + 1 - skip..end - 1 - skip].copy_from_slice(&inner);
            changed = true;
            continue;
        }
        let inner = match leaf {
            // What follows the value is a pattern, which looks like a call.
            "matches" | "assert_matches" | "debug_assert_matches" => {
                let mut text = inner.as_bytes().to_vec();
                let Some(comma) = outside_strings(inner).find(|&(_, b, nesting)| b == b',' && nesting == 0).map(|(i, _, _)| i) else { continue };
                for b in &mut text[comma..] {
                    if *b != b'\n' { *b = b' ' }
                }
                String::from_utf8(text).ok().and_then(|t| arguments(parser, &t, depth))
            }
            _ => arguments(parser, inner, depth),
        };
        let Some(inner) = inner else { continue };
        match item {
            None => {
                out[bang - skip] = b'_';
                out[start - skip] = b'(';
                out[end - 1 - skip] = b')';
            }
            // Between items only another item may stand: `fn f(){ (…) }`.
            Some(p) => {
                const HEAD: &[u8] = b"fn f(){";
                let at = name.start_byte();
                if p.parent().is_none_or(|m| m.kind() != "mod_item") || bytes.get(end) != Some(&b';') || start - at < HEAD.len() {
                    continue;
                }
                out[at - skip..start - skip].fill(b' ');
                out[at - skip..at - skip + HEAD.len()].copy_from_slice(HEAD);
                out[start - skip] = b'(';
                out[end - 1 - skip] = b')';
                out[end - skip] = b'}';
            }
        }
        out[start + 1 - skip..end - 1 - skip].copy_from_slice(&inner);
        changed = true;
    }
    changed
}

/// The bytes of `text` that are not in string literals or comments, each with
/// its offset and the number of brackets open around it.
fn outside_strings(text: &str) -> impl Iterator<Item = (usize, u8, i32)> + '_ {
    let b = text.as_bytes();
    let mut i = 0;
    let mut nesting = 0;
    std::iter::from_fn(move || {
        loop {
            let c = *b.get(i)?;
            let at = i;
            i += 1;
            match c {
                b'r' if matches!(b.get(i), Some(b'"' | b'#')) && (at == 0 || !(b[at - 1].is_ascii_alphanumeric() || b[at - 1] == b'_') || b[at - 1] == b'b') => {
                    let hashes = b[i..].iter().take_while(|c| **c == b'#').count();
                    if b.get(i + hashes) != Some(&b'"') { return Some((at, c, nesting)) }
                    let close = format!("\"{}", "#".repeat(hashes));
                    let from = i + hashes + 1;
                    i = text[from..].find(&close).map_or(b.len(), |p| from + p + close.len());
                }
                b'"' => {
                    while i < b.len() && b[i] != b'"' { i += if b[i] == b'\\' { 2 } else { 1 } }
                    i += 1;
                    return Some((i.min(b.len()) - 1, b'"', nesting));
                }
                // A character, not a lifetime.
                b'\'' if b.get(i) == Some(&b'\\') => {
                    i += 2;
                    while i < b.len() && b[i] != b'\'' { i += 1 }
                    i += 1;
                }
                b'\'' if b.get(i + 1) == Some(&b'\'') => i += 2,
                b'/' if b.get(i) == Some(&b'/') => i += b[i..].iter().position(|c| *c == b'\n').unwrap_or(b.len() - i),
                b'(' | b'[' | b'{' => {
                    nesting += 1;
                    return Some((at, c, nesting - 1));
                }
                b')' | b']' | b'}' => {
                    nesting -= 1;
                    return Some((at, c, nesting));
                }
                _ => return Some((at, c, nesting)),
            }
        }
    })
}

/// Macro arguments as an argument list of the same length, if they are one.
fn arguments(parser: &mut Parser, args: &str, depth: usize) -> Option<Vec<u8>> {
    const HEAD: &str = "fn f(){f(";
    in_function(parser, HEAD, args, depth).or_else(|| in_function(parser, HEAD, &as_expressions(args)?, depth))
}

fn in_function(parser: &mut Parser, head: &str, text: &str, depth: usize) -> Option<Vec<u8>> {
    let wrapped = format!("{head}{text}\n{}", if head.ends_with('(') { ")}" } else { "}" });
    let tree = parser.parse(&wrapped, None)?;
    if tree.root_node().has_error() {
        return None;
    }
    let mut out = text.as_bytes().to_vec();
    rewrite(parser, tree.root_node(), &wrapped, head.len(), &mut out, depth + 1);
    Some(out)
}

/// Replace the notations common macros add to expressions: `vec![x; n]`,
/// `info!(error = %e, ?id)`, `json!({ "key": value })`.
fn as_expressions(args: &str) -> Option<String> {
    let mut text = args.as_bytes().to_vec();
    let mut before = b'(';
    let mut objects = Vec::new();
    for (i, b, nesting) in outside_strings(args) {
        match b {
            b';' if nesting == 0 => text[i] = b',',
            b'%' | b'?' if matches!(before, b'(' | b',' | b'=') => text[i] = b' ',
            b'{' if matches!(before, b'(' | b'[' | b',' | b':' | b'{') => {
                objects.push(nesting);
                text[i] = b'(';
            }
            b'}' if objects.last() == Some(&nesting) => {
                objects.pop();
                text[i] = b')';
            }
            b':' if before == b'"' && objects.last() == Some(&(nesting - 1)) => text[i] = b',',
            _ => {}
        }
        if !b.is_ascii_whitespace() { before = b }
    }
    String::from_utf8(text).ok()
}

/// The branches of a `select!` as statements of the same length:
/// `Some(x) = rx.recv() => { … }` reads `Some(x) = rx.recv() ;  { … }`.
fn branches(parser: &mut Parser, body: &str, depth: usize) -> Option<Vec<u8>> {
    let mut text = body.as_bytes().to_vec();
    let mut start = 0;
    let mut arrow = None;
    let top: Vec<(usize, u8)> = outside_strings(body).filter(|(_, _, n)| *n == 0).map(|(i, b, _)| (i, b)).collect();
    for (k, &(i, b)) in top.iter().enumerate() {
        match b {
            b'=' if top.get(k + 1) == Some(&(i + 1, b'>')) => {
                let head = body[start..i].trim();
                if head == "else" { text[start..i].fill(b' ') }
                text[i] = if head == "else" { b' ' } else { b';' };
                text[i + 1] = b' ';
                arrow = Some(i);
            }
            b',' if arrow.is_some() => {
                text[i] = b';';
                start = i + 1;
                arrow = None;
            }
            // `, if condition =>` after the future.
            b',' => text[i] = b';',
            b'}' if arrow.is_some() => {
                start = i + 1;
                arrow = None;
            }
            _ => {}
        }
    }
    in_function(parser, "fn f(){", std::str::from_utf8(&text).ok()?, depth)
}
