//! Tree-sitter backed parser. Table-driven and multi-language: Rust, Python,
//! JavaScript, TypeScript/TSX, Go, Java, C, C++, C#, Ruby and PHP are parsed
//! from a concrete syntax tree; any other language (or a file tree-sitter
//! cannot parse) falls back to the regex parser.
//!
//! Two extraction strategies feed one shared engine:
//!
//! * **Rust** uses a bespoke pair of symbol/call queries — it is the dogfood
//!   language and needs full fidelity (struct / enum / trait / const / static
//!   distinctions and the `rust_details` signature extraction the semantic-diff
//!   tool relies on).
//! * **Every other language** is driven by the grammar's own bundled
//!   `TAGS_QUERY` (the standard `tags.scm` convention: `@definition.*` /
//!   `@reference.call` / `@name`). This is the scalability lever — adding a new
//!   language is just "register its grammar + `TAGS_QUERY`", with no
//!   hand-written queries to maintain. The taxonomy is whatever the grammar's
//!   tags.scm defines (e.g. a C `struct` is tagged `class`).
//!
//! Imports are a separate concern (tags.scm does not capture them), so each
//! language may also supply a small hand-written import query.
//!
//! The extraction logic is language-agnostic and keys only off capture names
//! (`@name`, `@definition.*`, `@reference.call`, `@callee`, `@module`). A
//! language whose query fails to compile is skipped (its files fall back to
//! regex) rather than panicking, so a bad grammar/query degrades gracefully.
//!
//! For Python and JavaScript/TypeScript a second pass ([`super::scope`]) also
//! records where each callee comes from, so the symbol graph can tell calls to
//! same-named definitions apart. Other languages are matched by name only.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

use streaming_iterator::StreamingIterator;
use regex::Regex;
use tree_sitter::{Language, Node, Parser as TsParser, Query, QueryCursor};

use super::{CallRef, Import, ParsedFile, Parser, RegexParser, Symbol, SymbolDetail};

pub struct TreeSitterParser {
    fallback:  RegexParser,
    /// Per-project query overrides, keyed by language. Empty for `new()`.
    overrides: HashMap<String, LangSpec>,
}

impl TreeSitterParser {
    /// Parser using the built-in (embedded + grammar-upstream) queries.
    pub fn new() -> Self {
        Self { fallback: RegexParser, overrides: HashMap::new() }
    }

    /// Parser that prefers per-project query overrides found under `dir`
    /// (`<dir>/<lang>/{tags,symbols,calls,imports}.scm`), falling back to the
    /// built-in query for any slot or language without an override file. A
    /// missing directory simply yields the built-in behaviour.
    pub fn with_query_overrides(dir: &Path) -> Self {
        let overrides = if dir.is_dir() { build_overrides(dir) } else { HashMap::new() };
        Self { fallback: RegexParser, overrides }
    }
}

impl Parser for TreeSitterParser {
    /// One file that trips the parser must not end the index run or the server.
    fn parse(&self, path: &str, content: &str, language: &str) -> ParsedFile {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.parse_file(path, content, language)))
            .unwrap_or_else(|_| {
                tracing::warn!("{path}: parser failed, file left out of the symbol graph");
                ParsedFile { path: path.to_string(), ..ParsedFile::default() }
            })
    }
}

impl TreeSitterParser {
    fn parse_file(&self, path: &str, content: &str, language: &str) -> ParsedFile {
        if path == "Cargo.toml" || path.ends_with("/Cargo.toml") {
            let facts = super::rust_scope::manifest(path, content);
            return ParsedFile { path: path.to_string(), facts, ..ParsedFile::default() };
        }
        if language == "vue" {
            let mut script = super::vue::as_script(content);
            script.text = without_import_types(&script.text).into_owned();
            let spec = self.overrides.get("typescript").or_else(|| lang_spec("typescript"));
            let parsed = spec.and_then(|spec| parse_with(spec, "typescript", path, &script.text, Some("component")));
            return match parsed {
                Some(mut parsed) => {
                    super::vue::finish(&script, content, &mut parsed);
                    parsed
                }
                None => ParsedFile { path: path.to_string(), ..ParsedFile::default() },
            };
        }
        let readable = if language == "typescript" { without_import_types(content) } else { content.into() };
        let content = readable.as_ref();
        let spec = self.overrides.get(language).or_else(|| lang_spec(language));
        // In QML the file is the component: services/Audio.qml is used as
        // `Audio`, never through an import of the file. Giving the file a
        // symbol of its own is what the usage edges point at.
        let file_symbol = (language == "qml").then_some("component");
        if let Some(spec) = spec {
            if let Some(parsed) = parse_with(spec, language, path, content, file_symbol) {
                return parsed;
            }
        }
        self.fallback.parse(path, content, language)
    }
}

/// The grammar cannot read `load<typeof import('./x')>()` and loses the rest of
/// the file over it; a name of the same length stands in for the type.
fn without_import_types(src: &str) -> Cow<'_, str> {
    static IMPORT_TYPE: OnceLock<Regex> = OnceLock::new();
    let re = IMPORT_TYPE.get_or_init(|| Regex::new(r#"(\btypeof\s+import)(\(\s*(?:'[^'\n]*'|"[^"\n]*")\s*\))"#).expect("constant pattern"));
    re.replace_all(src, |m: &regex::Captures| {
        // Line breaks inside the parentheses would move what follows.
        let name: String = m[2].bytes().map(|b| if b == b'\n' { '\n' } else { '_' }).collect();
        format!("{}{name}", &m[1])
    })
}

// ─── Engine ──────────────────────────────────────────────────────────────────

/// How a language's import query maps captured nodes to `(module, symbol)`.
#[derive(Clone, Copy)]
enum ImportStyle {
    /// Rust `use` declarations — the whole node is captured and expanded
    /// (`use a::b::{c, d}` → two imports), handled by [`expand_rust_use`].
    RustUse,
    /// A single `@module` capture holding a module path or string literal
    /// (`import react`, `#include <stdio.h>`, `import java.util.List`).
    ModulePath,
}

struct Uses {
    query: Query,
    style: ImportStyle,
}

/// How a language's symbols and calls are extracted.
enum Extractor {
    /// Bespoke definition + call queries (Rust): full taxonomy + body spans.
    Bespoke { symbols: Query, calls: Query },
    /// The grammar's bundled `tags.scm` (`@definition.*` / `@reference.call`).
    Tags(Query),
}

/// A compiled grammar plus its extraction strategy and optional import query.
struct LangSpec {
    language:  Language,
    extractor: Extractor,
    uses:      Option<Uses>,
}

/// Static description of a language: grammar, how to extract symbols/calls, and
/// an optional import query. The query strings are *defaults* (ragpilot-embedded
/// or the grammar's upstream `TAGS_QUERY`); each slot can be overridden by a
/// file at parse time.
struct LangDef {
    name:      &'static str,
    language:  Language,
    extractor: ExtractorDef,
    import:    Option<(&'static str, ImportStyle)>,
}

enum ExtractorDef {
    Bespoke { symbols: &'static str, calls: &'static str },
    Tags(&'static str),
}

/// The full language table. Adding a language is a single entry here (plus the
/// grammar crate in `Cargo.toml`) — for most languages just the grammar's
/// `TAGS_QUERY` and a small import query.
fn lang_defs() -> Vec<LangDef> {
    use ExtractorDef::{Bespoke, Tags};
    use ImportStyle::{ModulePath, RustUse};

    vec![
        LangDef { name: "rust", language: tree_sitter_rust::LANGUAGE.into(),
            extractor: Bespoke { symbols: RUST_SYM, calls: RUST_CALL },
            import: Some((RUST_USE, RustUse)) },
        LangDef { name: "python", language: tree_sitter_python::LANGUAGE.into(),
            extractor: Tags(tree_sitter_python::TAGS_QUERY),
            import: Some((PY_USE, ModulePath)) },
        LangDef { name: "javascript", language: tree_sitter_javascript::LANGUAGE.into(),
            extractor: Tags(tree_sitter_javascript::TAGS_QUERY),
            import: Some((JS_USE, ModulePath)) },
        LangDef { name: "typescript", language: tree_sitter_typescript::LANGUAGE_TSX.into(),
            extractor: Tags(TS_TAGS),
            import: Some((TS_USE, ModulePath)) },
        LangDef { name: "go", language: tree_sitter_go::LANGUAGE.into(),
            extractor: Tags(tree_sitter_go::TAGS_QUERY),
            import: Some((GO_USE, ModulePath)) },
        LangDef { name: "java", language: tree_sitter_java::LANGUAGE.into(),
            extractor: Tags(tree_sitter_java::TAGS_QUERY),
            import: Some((JAVA_USE, ModulePath)) },
        LangDef { name: "c", language: tree_sitter_c::LANGUAGE.into(),
            extractor: Tags(tree_sitter_c::TAGS_QUERY),
            import: Some((C_USE, ModulePath)) },
        LangDef { name: "cpp", language: tree_sitter_cpp::LANGUAGE.into(),
            extractor: Tags(tree_sitter_cpp::TAGS_QUERY),
            import: Some((CPP_USE, ModulePath)) },
        LangDef { name: "csharp", language: tree_sitter_c_sharp::LANGUAGE.into(),
            extractor: Tags(tree_sitter_c_sharp::TAGS_QUERY),
            import: Some((CS_USE, ModulePath)) },
        LangDef { name: "ruby", language: tree_sitter_ruby::LANGUAGE.into(),
            extractor: Tags(tree_sitter_ruby::TAGS_QUERY),
            import: None },
        LangDef { name: "php", language: tree_sitter_php::LANGUAGE_PHP.into(),
            extractor: Tags(tree_sitter_php::TAGS_QUERY),
            import: Some((PHP_USE, ModulePath)) },
        LangDef { name: "lua", language: tree_sitter_lua::LANGUAGE.into(),
            extractor: Tags(tree_sitter_lua::TAGS_QUERY),
            import: Some((LUA_USE, ModulePath)) },
        LangDef { name: "gdscript", language: tree_sitter_gdscript::LANGUAGE.into(),
            extractor: Tags(GD_TAGS),
            import: Some((GD_USE, ModulePath)) },
        LangDef { name: "gdshader", language: tree_sitter_gdshader::LANGUAGE.into(),
            extractor: Tags(GDSHADER_TAGS),
            import: Some((GDSHADER_USE, ModulePath)) },
        LangDef { name: "qml", language: tree_sitter_qmljs::LANGUAGE.into(),
            extractor: Tags(QML_TAGS),
            import: Some((QML_USE, ModulePath)) },
    ]
}

/// Compile a `LangSpec` from a `LangDef`, optionally overriding any query slot
/// from `<dir>/<lang>/<slot>.scm` (slots: `symbols`, `calls`, `tags`,
/// `imports`). The extraction query is mandatory (→ `None` on failure, so the
/// language falls back to regex); a bad import query degrades to no imports.
fn build_lang_spec(def: &LangDef, dir: Option<&Path>) -> Option<LangSpec> {
    let resolve = |slot: &str, default: &str| -> String {
        if let Some(d) = dir {
            let path = d.join(def.name).join(format!("{slot}.scm"));
            if let Ok(text) = std::fs::read_to_string(&path) {
                tracing::info!(
                    "tree-sitter: '{}' {slot} query overridden from {}",
                    def.name, path.display());
                return text;
            }
        }
        default.to_string()
    };

    let extractor = match &def.extractor {
        ExtractorDef::Bespoke { symbols, calls } => Extractor::Bespoke {
            symbols: Query::new(&def.language, &resolve("symbols", symbols)).ok()?,
            calls:   Query::new(&def.language, &resolve("calls", calls)).ok()?,
        },
        ExtractorDef::Tags(tags) => {
            Extractor::Tags(Query::new(&def.language, &resolve("tags", tags)).ok()?)
        }
    };
    let uses = def.import.and_then(|(q, style)| {
        Query::new(&def.language, &resolve("imports", q))
            .ok()
            .map(|query| Uses { query, style })
    });

    Some(LangSpec { language: def.language.clone(), extractor, uses })
}

/// Process-wide default registry (embedded/upstream queries, no overrides).
/// Used for files without a per-project override and by `rust_details`.
fn lang_spec(language: &str) -> Option<&'static LangSpec> {
    static REGISTRY: OnceLock<HashMap<String, LangSpec>> = OnceLock::new();
    REGISTRY.get_or_init(|| build_registry(None)).get(language)
}

fn build_registry(dir: Option<&Path>) -> HashMap<String, LangSpec> {
    let mut m = HashMap::new();
    for def in lang_defs() {
        match build_lang_spec(&def, dir) {
            Some(spec) => { m.insert(def.name.to_string(), spec); }
            None => tracing::warn!(
                "tree-sitter: language '{}' disabled (query failed to compile)", def.name),
        }
    }
    m
}

/// Per-instance override registry: only languages with a `<dir>/<lang>/`
/// directory get a (possibly partially overridden) spec; everything else keeps
/// using the process-wide default.
fn build_overrides(dir: &Path) -> HashMap<String, LangSpec> {
    let mut m = HashMap::new();
    for def in lang_defs() {
        if !dir.join(def.name).is_dir() {
            continue;
        }
        match build_lang_spec(&def, Some(dir)) {
            Some(spec) => { m.insert(def.name.to_string(), spec); }
            None => tracing::warn!(
                "tree-sitter: override for '{}' failed to compile; using default", def.name),
        }
    }
    m
}

fn parse_with(
    spec: &LangSpec,
    language: &str,
    path: &str,
    content: &str,
    file_symbol: Option<&str>,
) -> Option<ParsedFile> {
    let mut parser = TsParser::new();
    parser.set_language(&spec.language).ok()?;
    let tree = parser.parse(content, None)?;
    let root = tree.root_node();
    let src = content.as_bytes();

    // Calls are read from a tree in which macro arguments are expressions.
    let exposed = if language == "rust" {
        super::rust_scope::expose_macro_arguments(&mut parser, &tree, content)
    } else {
        None
    };
    let (call_root, call_src) = match &exposed {
        Some((tree, text)) => (tree.root_node(), text.as_str()),
        None => (root, content),
    };

    let (defs, sites) = match &spec.extractor {
        Extractor::Bespoke { symbols, calls } => {
            let mut sites = collect_call_sites(call_src.as_bytes(), call_root, calls);
            if exposed.is_some() {
                // `name_(…)` stands for `name!(…)`.
                let is_macro = |n: &Node| n.end_byte().checked_sub(1).and_then(|i| src.get(i)) == Some(&b'!');
                sites.retain(|n| !is_macro(n));
                sites.extend(collect_call_sites(src, root, calls).into_iter().filter(|n| src.get(n.end_byte()) == Some(&b'!')));
            }
            (collect_definitions(content, src, root, symbols), sites)
        }
        Extractor::Tags(q) => collect_from_tags(content, src, root, q),
    };
    let (mut symbols, ids) = name_symbols(path, defs);
    if let Some(kind) = file_symbol {
        symbols.insert(0, file_level_symbol(path, content, kind));
    }

    let relative: HashMap<usize, String> = ids.iter()
        .map(|(range, id)| (range.start, id[path.len() + 2..].to_string()))
        .collect();
    let mut facts = super::scope::analyze(language, call_root, call_src, &relative);
    if let (Some(facts), "rust") = (&mut facts, language) {
        let macros = sites.iter().filter(|s| src.get(s.end_byte()) == Some(&b'!') && src.get(s.end_byte() + 1) != Some(&b'='));
        facts.targets.extend(macros.map(|s| (s.start_byte(), super::rust_scope::MACRO.to_string())));
    }
    let calls = link_calls(path, content, &sites, &ids, &symbols, file_symbol.is_some(), facts.as_ref());
    let imports = collect_imports(path, content, src, root, spec.uses.as_ref());

    Some(ParsedFile { path: path.to_string(), symbols, imports, calls, facts: facts.unwrap_or_default() })
}

/// A definition as captured by a query, before it is given an id.
struct Definition<'t> {
    name: String,
    kind: String,
    node: Node<'t>,
}

/// Node holding the callee name of one call.
type CallSite<'t> = Node<'t>;

/// Generic extraction from a `tags.scm` query: `@definition.<kind>` (with a
/// child `@name`) yields symbols with full node spans; `@reference.call` /
/// `@reference.send` (with `@name` = callee) yield call sites. Bare `@name` /
/// `@reference.<other>` / `@doc` captures are ignored, so navigation-only tags
/// don't pollute the symbol graph — except `@reference.class` on a `new X()`
/// expression, which is a call by another name.
fn collect_from_tags<'t>(
    content: &str,
    src: &[u8],
    root: Node<'t>,
    query: &Query,
) -> (Vec<Definition<'t>>, Vec<CallSite<'t>>) {
    let names = query.capture_names();
    let mut cursor = QueryCursor::new();
    let mut defs = Vec::new();
    let mut sites = Vec::new();

    let mut it = cursor.matches(query, root, src);
    while let Some(m) = it.next() {
        let mut name: Option<Node> = None;
        let mut def: Option<(&str, Node)> = None;
        let mut is_call = false;

        for cap in m.captures {
            let cn = names[cap.index as usize];
            if cn == "name" {
                name = Some(cap.node);
            } else if let Some(kind) = cn.strip_prefix("definition.") {
                def = Some((kind, cap.node));
            } else if cn == "reference.call" || cn == "reference.send" {
                is_call = true;
            } else if cn == "reference.class" {
                is_call = matches!(cap.node.kind(), "new_expression" | "object_creation_expression");
            }
        }

        match (name, def) {
            (Some(name), Some((kind, node))) => {
                // `{ run: () => … }` and `exports.run = function …` define
                // something that is reached through an object.
                let member = matches!(node.kind(), "pair" | "assignment_expression");
                defs.push(Definition {
                    name: content[name.byte_range()].to_string(),
                    kind: if member { "method" } else { kind }.to_string(),
                    node,
                });
            }
            (Some(name), None) if is_call => {
                // `new ns.Type()` — the callee is the last member.
                sites.push(name.child_by_field_name("property").unwrap_or(name));
            }
            _ => {}
        }
    }

    (defs, sites)
}

// ─── Extraction (language-agnostic) ──────────────────────────────────────────

fn collect_definitions<'t>(content: &str, src: &[u8], root: Node<'t>, query: &Query) -> Vec<Definition<'t>> {
    let names = query.capture_names();
    let mut cursor = QueryCursor::new();
    let mut out = Vec::new();

    let mut it = cursor.matches(query, root, src);
    while let Some(m) = it.next() {
        let mut name: Option<String> = None;
        let mut def: Option<(&str, Node)> = None;

        for cap in m.captures {
            let cap_name = names[cap.index as usize];
            if cap_name == "name" {
                name = Some(content[cap.node.byte_range()].to_string());
            } else {
                def = Some((cap_name, cap.node));
            }
        }

        if let (Some(name), Some((kind, node))) = (name, def) {
            out.push(Definition { name, kind: kind.to_string(), node });
        }
    }

    out
}

fn collect_call_sites<'t>(src: &[u8], root: Node<'t>, query: &Query) -> Vec<CallSite<'t>> {
    let names = query.capture_names();
    let mut cursor = QueryCursor::new();
    let mut out = Vec::new();

    let mut it = cursor.matches(query, root, src);
    while let Some(m) = it.next() {
        out.extend(m.captures.iter().filter(|c| names[c.index as usize] == "callee").map(|c| c.node));
    }

    out
}

/// In QML the file is itself a component; see [`TreeSitterParser::parse`].
fn file_level_symbol(path: &str, content: &str, kind: &str) -> Symbol {
    let stem = Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or(path);
    Symbol {
        id: format!("{path}::{stem}"),
        path: path.to_string(),
        name: stem.to_string(),
        kind: kind.to_string(),
        start_line: 1,
        end_line: content.lines().count().max(1),
        container: String::new(),
    }
}

type Ids = Vec<(std::ops::Range<usize>, String)>;

/// Give every definition an id built from the symbols it is nested in, so two
/// classes of one file can each have a `get`. When a scope defines a name more
/// than once, the definition the name ends up meaning — the outermost, then
/// the last (after its `@overload`s) — keeps the plain id and the others get
/// their line as an extra segment.
fn name_symbols(path: &str, mut defs: Vec<Definition>) -> (Vec<Symbol>, Ids) {
    defs.sort_by_key(|d| (d.node.start_byte(), std::cmp::Reverse(d.node.end_byte())));
    defs.dedup_by(|b, a| a.node.start_byte() == b.node.start_byte() && a.name == b.name);

    // Innermost enclosing definition of each definition.
    let mut parents: Vec<Option<usize>> = Vec::with_capacity(defs.len());
    let mut stack: Vec<usize> = Vec::new();
    for (i, d) in defs.iter().enumerate() {
        while stack.last().is_some_and(|&o| defs[o].node.end_byte() <= d.node.start_byte()) {
            stack.pop();
        }
        parents.push(stack.last().copied());
        stack.push(i);
    }

    // All `impl X` blocks are one scope: their methods share a prefix.
    let mut blocks: HashMap<(Option<usize>, &str), usize> = HashMap::new();
    let mut scope_of: Vec<Option<usize>> = Vec::with_capacity(defs.len());
    for i in 0..defs.len() {
        let scope = parents[i].map(|p| match defs[p].kind.as_str() {
            "impl" => *blocks.entry((scope_of[p], defs[p].name.as_str())).or_insert(p),
            _ => p,
        });
        scope_of.push(scope);
    }

    let depth = |i: usize| std::iter::successors(defs[i].node.parent(), |n| n.parent()).count();
    let mut principal: HashMap<(Option<usize>, &str), usize> = HashMap::new();
    for (i, d) in defs.iter().enumerate() {
        principal.entry((scope_of[i], d.name.as_str()))
            .and_modify(|best| {
                // An `impl` block is not what the name stands for.
                let rank = |i: usize| (defs[i].kind == "impl", depth(i));
                if rank(i) <= rank(*best) { *best = i }
            })
            .or_insert(i);
    }

    let is_class = |i: usize| matches!(
        defs[i].kind.as_str(), "class" | "struct" | "impl" | "trait" | "interface" | "object");
    // What the ids of the members start with.
    let mut prefixes: Vec<String> = Vec::with_capacity(defs.len());
    let mut symbols = Vec::with_capacity(defs.len());
    let mut ids = Ids::with_capacity(defs.len());
    for (i, d) in defs.iter().enumerate() {
        let prefix = parents[i].map_or(path, |p| prefixes[p].as_str());
        let start = d.node.start_position().row + 1;
        let plain = format!("{prefix}::{}", d.name);
        let id = if principal[&(scope_of[i], d.name.as_str())] == i {
            plain.clone()
        } else {
            format!("{prefix}::L{start}::{}", d.name)
        };
        symbols.push(Symbol {
            id: id.clone(),
            path: path.to_string(),
            name: d.name.clone(),
            kind: d.kind.clone(),
            start_line: start,
            end_line: (d.node.end_position().row + 1).max(start),
            container: parents[i].filter(|&p| is_class(p)).map(|p| prefixes[p].clone()).unwrap_or_default(),
        });
        // The methods of every `impl X` block belong to `X`.
        prefixes.push(if d.kind == "impl" { plain } else { id.clone() });
        ids.push((d.node.byte_range(), id));
    }

    (symbols, ids)
}

/// Turn call sites into edges from the innermost enclosing symbol. A call at
/// file level, or inside callbacks no symbol encloses, belongs to the file.
fn link_calls(
    path: &str,
    content: &str,
    sites: &[CallSite],
    ids: &Ids,
    symbols: &[Symbol],
    has_file_symbol: bool,
    facts: Option<&super::scope::ScopeFacts>,
) -> Vec<CallRef> {
    let file_id = match symbols.first() {
        Some(s) if has_file_symbol => s.id.clone(),
        _ => format!("{path}::{FILE_SCOPE}"),
    };
    let mut out = Vec::new();
    for site in sites {
        let at = site.start_byte();
        // `ids` is sorted by start: the last range that contains it is innermost.
        let end = ids.partition_point(|(r, _)| r.start <= at);
        let caller_id = ids[..end].iter().rev().find(|(r, _)| at < r.end).map_or(&file_id, |(_, id)| id).clone();

        let mut callee = content[site.byte_range()].to_string();
        let target = match facts {
            Some(f) => f.targets.get(&at).cloned().unwrap_or_else(|| super::scope::UNKNOWN.into()),
            None => String::new(),
        };
        // `import { a as b }; b()` calls `a`.
        if let Some(real) = super::scope::callee_of(&target) {
            callee = real.to_string();
        }
        out.push(CallRef { caller_id, callee_name: callee, call_line: site.start_position().row + 1, target });
    }
    out
}

/// Last id segment of calls made outside any symbol.
pub const FILE_SCOPE: &str = "<module>";

fn collect_imports(
    path: &str,
    content: &str,
    src: &[u8],
    root: Node,
    uses: Option<&Uses>,
) -> Vec<Import> {
    let Some(uses) = uses else { return Vec::new() };
    let names = uses.query.capture_names();
    let mut cursor = QueryCursor::new();
    let mut out = Vec::new();

    let mut it = cursor.matches(&uses.query, root, src);
    while let Some(m) = it.next() {
        for cap in m.captures {
            match uses.style {
                ImportStyle::RustUse => {
                    let text = &content[cap.node.byte_range()];
                    for (from_module, symbol_name) in expand_rust_use(text) {
                        out.push(Import {
                            importer: path.to_string(),
                            from_module,
                            symbol_name,
                        });
                    }
                }
                ImportStyle::ModulePath => {
                    if names[cap.index as usize] != "module" {
                        continue;
                    }
                    let module = strip_quotes(&content[cap.node.byte_range()]).to_string();
                    if module.is_empty() {
                        continue;
                    }
                    let symbol_name = path_leaf(&module);
                    out.push(Import {
                        importer: path.to_string(),
                        from_module: module,
                        symbol_name,
                    });
                }
            }
        }
    }

    out
}

/// Strip surrounding string/include delimiters from a captured module token.
fn strip_quotes(s: &str) -> &str {
    s.trim()
        .trim_matches(|c: char| c == '"' || c == '\'' || c == '`' || c == '<' || c == '>')
}

/// Last path segment of a module reference, splitting on `/`, `.` or `\`.
/// `java.util.List` → `List`, `./utils/fs` → `fs`, `react` → `react`.
fn path_leaf(module: &str) -> String {
    let trimmed = module.trim_end_matches(';').trim();
    trimmed
        .rsplit(|c| c == '/' || c == '.' || c == '\\')
        .find(|s| !s.is_empty())
        .unwrap_or(trimmed)
        .to_string()
}

// ─── Semantic diff details (Rust) ────────────────────────────────────────────

/// Extract per-symbol details (signature + body) for Rust. Returns `None` if
/// tree-sitter fails to parse. Used by the semantic-diff tool.
pub fn rust_details(content: &str) -> Option<Vec<SymbolDetail>> {
    let spec = lang_spec("rust")?;
    let Extractor::Bespoke { symbols, .. } = &spec.extractor else { return None };
    let mut parser = TsParser::new();
    parser.set_language(&spec.language).ok()?;
    let tree = parser.parse(content, None)?;
    let root = tree.root_node();
    let src = content.as_bytes();
    let names = symbols.capture_names();

    let mut cursor = QueryCursor::new();
    let mut out = Vec::new();
    let mut it = cursor.matches(symbols, root, src);
    while let Some(m) = it.next() {
        let mut name: Option<String> = None;
        let mut kind: Option<&str> = None;
        let mut node: Option<Node> = None;
        for cap in m.captures {
            let cn = names[cap.index as usize];
            if cn == "name" {
                name = Some(content[cap.node.byte_range()].to_string());
            } else {
                kind = Some(cn);
                node = Some(cap.node);
            }
        }
        if let (Some(name), Some(kind), Some(node)) = (name, kind, node) {
            let full = content[node.byte_range()].to_string();
            let signature = if kind == "function" {
                match node.child_by_field_name("body") {
                    Some(body) => normalize_ws(&content[node.start_byte()..body.start_byte()]),
                    None => normalize_ws(first_line(&full)),
                }
            } else {
                normalize_ws(first_line(&full))
            };
            out.push(SymbolDetail {
                name,
                kind: kind.to_string(),
                signature,
                body: full,
                start_line: node.start_position().row + 1,
            });
        }
    }
    Some(out)
}

fn first_line(s: &str) -> &str {
    s.split('\n').next().unwrap_or(s)
}

/// Collapse all runs of whitespace (incl. newlines) into single spaces so that
/// multi-line signatures compare cleanly.
fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Expand the text of a `use` declaration into (from_module, symbol_name) pairs.
/// Handles `use a::b::c;`, `use a::b::{c, d};`, `use a::b::*;`, `use a::b as d;`.
fn expand_rust_use(decl: &str) -> Vec<(String, String)> {
    let body = decl
        .trim()
        .trim_start_matches("use")
        .trim()
        .trim_end_matches(';')
        .trim();

    // Brace group: prefix::{a, b::c, self}
    if let Some(open) = body.find('{') {
        let prefix = body[..open].trim_end_matches(':').trim_end_matches(':').trim();
        let inner = &body[open + 1..body.rfind('}').unwrap_or(body.len())];
        return inner
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|item| {
                let module = if prefix.is_empty() {
                    item.to_string()
                } else if item == "self" {
                    prefix.to_string()
                } else {
                    format!("{prefix}::{item}")
                };
                let last = leaf(&module);
                (module, last)
            })
            .collect();
    }

    // `as` alias → the bound name is the alias
    if let Some(idx) = body.find(" as ") {
        let module = body[..idx].trim().to_string();
        let alias = body[idx + 4..].trim().to_string();
        return vec![(module, alias)];
    }

    let module = body.to_string();
    let name = if module.ends_with('*') { "*".to_string() } else { leaf(&module) };
    if module.is_empty() {
        vec![]
    } else {
        vec![(module, name)]
    }
}

fn leaf(module: &str) -> String {
    module
        .trim_end_matches("::*")
        .rsplit("::")
        .next()
        .unwrap_or("*")
        .to_string()
}

// ─── Per-language queries ────────────────────────────────────────────────────

// Queries live as `.scm` files under `queries/<lang>/` and are embedded at
// build time, so the binary stays self-contained. Languages not listed here
// (python, javascript, go, java, c, cpp, csharp, ruby, php) extract symbols and
// calls from the grammar's own bundled `TAGS_QUERY`; only their import query is
// shipped by ragpilot. Any slot can be overridden at runtime — see
// [`TreeSitterParser::with_query_overrides`].

const RUST_SYM: &str = include_str!("../../queries/rust/symbols.scm");
const RUST_CALL: &str = include_str!("../../queries/rust/calls.scm");
const RUST_USE: &str = include_str!("../../queries/rust/imports.scm");

// TypeScript: the grammar's bundled tags.scm is signature/`.d.ts`-oriented and
// misses ordinary `class`/`function`/`method` declarations, so ragpilot ships
// its own tags query (the "override when upstream tags is insufficient" case).
const TS_TAGS: &str = include_str!("../../queries/typescript/tags.scm");

const PY_USE: &str = include_str!("../../queries/python/imports.scm");
const JS_USE: &str = include_str!("../../queries/javascript/imports.scm");
const TS_USE: &str = include_str!("../../queries/typescript/imports.scm");
const GO_USE: &str = include_str!("../../queries/go/imports.scm");
const JAVA_USE: &str = include_str!("../../queries/java/imports.scm");
const C_USE: &str = include_str!("../../queries/c/imports.scm");
const CPP_USE: &str = include_str!("../../queries/cpp/imports.scm");
const CS_USE: &str = include_str!("../../queries/csharp/imports.scm");
const PHP_USE: &str = include_str!("../../queries/php/imports.scm");
const LUA_USE: &str = include_str!("../../queries/lua/imports.scm");
const GD_TAGS: &str = include_str!("../../queries/gdscript/tags.scm");
const GD_USE: &str = include_str!("../../queries/gdscript/imports.scm");
const GDSHADER_TAGS: &str = include_str!("../../queries/gdshader/tags.scm");
const GDSHADER_USE: &str = include_str!("../../queries/gdshader/imports.scm");
const QML_TAGS: &str = include_str!("../../queries/qml/tags.scm");
const QML_USE: &str = include_str!("../../queries/qml/imports.scm");

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(src: &str) -> ParsedFile {
        TreeSitterParser::new().parse("src/x.rs", src, "rust")
    }

    fn parse_lang(src: &str, language: &str) -> ParsedFile {
        TreeSitterParser::new().parse("src/x", src, language)
    }

    fn has(p: &ParsedFile, name: &str, kind: &str) -> bool {
        p.symbols.iter().any(|s| s.name == name && s.kind == kind)
    }

    #[test]
    fn extracts_symbols_with_exact_spans() {
        let p = parse("pub fn alpha() {\n    let x = 1;\n}\n\nstruct Bar {\n    n: u32,\n}\n");
        let alpha = p.symbols.iter().find(|s| s.name == "alpha").unwrap();
        assert_eq!(alpha.kind, "function");
        assert_eq!(alpha.start_line, 1);
        assert_eq!(alpha.end_line, 3); // real closing brace, not a +60 guess
        let bar = p.symbols.iter().find(|s| s.name == "Bar").unwrap();
        assert_eq!(bar.kind, "struct");
        assert_eq!(bar.start_line, 5);
        assert_eq!(bar.end_line, 7);
    }

    #[test]
    fn extracts_method_in_impl_as_caller() {
        let src = "struct S;\nimpl S {\n    fn run(&self) {\n        helper();\n    }\n}\nfn helper() {}\n";
        let p = parse(src);
        // the call to helper() is attributed to run (the method), not the impl
        let call = p.calls.iter().find(|c| c.callee_name == "helper").unwrap();
        assert_eq!(call.caller_id, "src/x.rs::S::run");
        assert_eq!(call.call_line, 4);
    }

    #[test]
    fn expands_use_braces_and_alias() {
        let p = parse("use a::b::{c, d};\nuse x::y as z;\nuse foo::bar::*;\n");
        let pairs: Vec<(String, String)> = p.imports.iter()
            .map(|i| (i.from_module.clone(), i.symbol_name.clone()))
            .collect();
        assert!(pairs.contains(&("a::b::c".into(), "c".into())));
        assert!(pairs.contains(&("a::b::d".into(), "d".into())));
        assert!(pairs.contains(&("x::y".into(), "z".into())));
        assert!(pairs.iter().any(|(m, n)| m == "foo::bar::*" && n == "*"));
    }

    #[test]
    fn parses_python() {
        let p = parse_lang("import os\nfrom a.b import c\n\nclass Foo:\n    def bar(self):\n        helper()\n", "python");
        assert!(has(&p, "Foo", "class"));
        assert!(has(&p, "bar", "function"));
        assert!(p.calls.iter().any(|c| c.callee_name == "helper" && c.caller_id == "src/x::Foo::bar"));
        assert!(p.imports.iter().any(|i| i.from_module == "os"));
        assert!(p.imports.iter().any(|i| i.from_module == "a.b"));
    }

    #[test]
    fn parses_javascript() {
        let p = parse_lang("import x from \"react\";\nclass Foo {}\nfunction bar() { baz(); }\n", "javascript");
        assert!(has(&p, "Foo", "class"));
        assert!(has(&p, "bar", "function"));
        assert!(p.calls.iter().any(|c| c.callee_name == "baz"));
        assert!(p.imports.iter().any(|i| i.from_module == "react"));
    }

    #[test]
    fn parses_typescript() {
        let p = parse_lang("interface I { x: number }\nclass C {}\nfunction f(): void {}\n", "typescript");
        assert!(has(&p, "I", "interface"));
        assert!(has(&p, "C", "class"));
        assert!(has(&p, "f", "function"));
    }

    #[test]
    fn parses_go() {
        let p = parse_lang("package main\nimport \"fmt\"\nfunc Foo() { fmt.Println() }\ntype Bar struct{}\n", "go");
        assert!(has(&p, "Foo", "function"));
        assert!(has(&p, "Bar", "type"));
        assert!(p.imports.iter().any(|i| i.from_module == "fmt"));
    }

    #[test]
    fn parses_java() {
        let p = parse_lang("import java.util.List;\nclass Foo { void bar() { baz(); } }\n", "java");
        assert!(has(&p, "Foo", "class"));
        assert!(has(&p, "bar", "method"));
        assert!(p.calls.iter().any(|c| c.callee_name == "baz"));
        assert!(p.imports.iter().any(|i| i.from_module == "java.util.List"));
    }

    #[test]
    fn parses_c() {
        let p = parse_lang("#include <stdio.h>\nstruct Pt { int x; };\nint main() { return 0; }\n", "c");
        assert!(has(&p, "main", "function"));
        // C's tags.scm tags structs as `class` (standard tags taxonomy).
        assert!(has(&p, "Pt", "class"));
    }

    #[test]
    fn parses_cpp() {
        let p = parse_lang("class Foo {};\nint bar() { return 0; }\n", "cpp");
        assert!(has(&p, "Foo", "class"));
        assert!(has(&p, "bar", "function"));
    }

    #[test]
    fn parses_csharp() {
        let p = parse_lang("class Foo { void Bar() {} }\n", "csharp");
        assert!(has(&p, "Foo", "class"));
        assert!(has(&p, "Bar", "method"));
    }

    #[test]
    fn parses_ruby() {
        let p = parse_lang("class Foo\n  def bar\n    baz\n  end\nend\n", "ruby");
        assert!(has(&p, "Foo", "class"));
        assert!(has(&p, "bar", "method"));
    }

    #[test]
    fn parses_php() {
        let p = parse_lang("<?php\nclass Foo {\n  function bar() {}\n}\n", "php");
        assert!(has(&p, "Foo", "class"));
        // PHP's tags.scm tags methods as `function` (standard tags taxonomy).
        assert!(has(&p, "bar", "function"));
    }

    #[test]
    fn parses_lua() {
        let src = "local M = {}\n\
                   local util = require(\"core.util\")\n\
                   local json = require 'json'\n\
                   function M.setup(opts)\n  util.merge(opts)\nend\n\
                   function M:render()\n  self:draw()\nend\n\
                   local function helper() end\n\
                   local handler = function() helper() end\n\
                   return M\n";
        let p = parse_lang(src, "lua");

        assert!(has(&p, "setup", "function"), "got {:?}", p.symbols);
        assert!(has(&p, "render", "method"));
        assert!(has(&p, "helper", "function"));
        assert!(has(&p, "handler", "function"));

        // Both call forms, dotted path kept whole, leaf is the last segment.
        let modules: Vec<_> = p.imports.iter().map(|i| (i.from_module.as_str(), i.symbol_name.as_str())).collect();
        assert!(modules.contains(&("core.util", "util")), "got {modules:?}");
        assert!(modules.contains(&("json", "json")));

        // Calls feed the call graph: helper() is referenced from handler.
        assert!(p.calls.iter().any(|c| c.callee_name == "helper"), "got {:?}", p.calls);
    }

    #[test]
    fn parses_gdscript() {
        let src = "extends \"res://actors/base_actor.gd\"\n\
                   class_name Player\n\
                   const Bullet = preload(\"res://weapons/bullet.gd\")\n\
                   signal died(reason)\n\
                   enum State { IDLE, RUN }\n\
                   func _ready():\n\tshoot()\n\
                   func shoot():\n\tvar b = Bullet.new()\n\tadd_child(b)\n\
                   \tvar cfg = ConfigFile.new()\n\tcfg.load(\"user://settings.cfg\")\n\
                   \tvar s = load(\"res://scenes/hit.tscn\")\n\
                   class Inner:\n\tfunc tick():\n\t\tpass\n";
        let p = parse_lang(src, "gdscript");

        for (name, kind) in [("Player", "class"), ("Bullet", "constant"), ("died", "signal"),
                             ("State", "enum"), ("_ready", "function"), ("shoot", "function"),
                             ("Inner", "class"), ("tick", "function")] {
            assert!(has(&p, name, kind), "missing {kind} {name}: {:?}", p.symbols);
        }

        let modules: Vec<&str> = p.imports.iter().map(|i| i.from_module.as_str()).collect();
        assert!(modules.contains(&"res://actors/base_actor.gd"), "got {modules:?}");
        assert!(modules.contains(&"res://weapons/bullet.gd"));
        assert!(modules.contains(&"res://scenes/hit.tscn"));
        // user:// is runtime data, not a dependency between project files.
        assert!(!modules.iter().any(|m| m.starts_with("user://")), "got {modules:?}");

        let callees: Vec<&str> = p.calls.iter().map(|c| c.callee_name.as_str()).collect();
        assert!(callees.contains(&"shoot"), "got {callees:?}");
        assert!(callees.contains(&"add_child"));
        assert!(callees.contains(&"new"), "method call on an object");
    }

    #[test]
    fn parses_gdshader() {
        let src = "shader_type canvas_item;\n\
                   #include \"res://shaders/common.gdshaderinc\"\n\
                   struct Light { vec3 color; };\n\
                   vec3 tint(vec3 c) { return c * 0.5; }\n\
                   void fragment() { COLOR.rgb = tint(COLOR.rgb); }\n";
        let p = parse_lang(src, "gdshader");

        assert!(has(&p, "tint", "function"), "got {:?}", p.symbols);
        assert!(has(&p, "fragment", "function"));
        assert!(has(&p, "Light", "struct"));
        assert!(p.imports.iter().any(|i| i.from_module == "res://shaders/common.gdshaderinc"),
            "got {:?}", p.imports);
        assert!(p.calls.iter().any(|c| c.callee_name == "tint"), "got {:?}", p.calls);
    }

    #[test]
    fn parses_qml() {
        let src = "pragma Singleton\n\
                   import QtQuick\n\
                   import qs.services\n\
                   import \"../components\" as C\n\
                   Item {\n\
                   \x20   id: root\n\
                   \x20   property real volume: Audio.volume\n\
                   \x20   signal muted(bool on)\n\
                   \x20   component Badge: Rectangle { }\n\
                   \x20   function toggle() {\n\
                   \x20       Audio.setMuted(!Audio.muted)\n\
                   \x20       refresh()\n\
                   \x20   }\n\
                   \x20   StyledSlider {\n\
                   \x20       id: slider\n\
                   \x20   }\n\
                   }\n";
        let p = TreeSitterParser::new().parse("modules/VolumePanel.qml", src, "qml");

        for (name, kind) in [("VolumePanel", "component"), ("root", "object"), ("slider", "object"),
                             ("volume", "property"), ("muted", "signal"), ("Badge", "component"),
                             ("toggle", "function")] {
            assert!(has(&p, name, kind), "missing {kind} {name}: {:?}", p.symbols);
        }
        // The file-level component spans the whole file.
        let file = p.symbols.iter().find(|s| s.name == "VolumePanel").unwrap();
        assert_eq!((file.start_line, file.end_line), (1, 17));

        let modules: Vec<&str> = p.imports.iter().map(|i| i.from_module.as_str()).collect();
        for m in ["QtQuick", "qs.services", "../components"] {
            assert!(modules.contains(&m), "missing import {m}: {modules:?}");
        }

        let edges: Vec<(&str, &str)> = p.calls.iter()
            .map(|c| (c.caller_id.rsplit("::").next().unwrap(), c.callee_name.as_str())).collect();
        // A singleton reached from a function, and from a property binding
        // that only the file-level symbol encloses.
        assert!(edges.contains(&("toggle", "Audio")), "got {edges:?}");
        assert!(edges.contains(&("toggle", "refresh")));
        assert!(edges.contains(&("volume", "Audio")) || edges.contains(&("VolumePanel", "Audio")), "got {edges:?}");
        // Instantiating a component is a use of it; ids are not.
        assert!(edges.iter().any(|(_, c)| *c == "StyledSlider"), "got {edges:?}");
        assert!(!edges.iter().any(|(_, c)| *c == "root" || *c == "slider"));
    }

    /// Running out of stack would abort the process, so it has to be avoided.
    #[test]
    fn deeply_nested_files_are_survived() {
        let nested = |open: &str, close: &str| format!("{}1{}", open.repeat(20_000), close.repeat(20_000));
        parse_lang(&format!("x = {}", nested("(", ")")), "python");
        parse_lang(&format!("let x = {};", nested("[", "]")), "typescript");
        parse_lang(&format!("fn f() {{ let x = {}; }}", nested("(", ")")), "rust");
        parse_lang(&format!("fn f() {{ v!({}); }}", nested("(", ")")), "rust");
        parse_lang(&format!("<template>{}</template>", "<p>".repeat(20_000)), "vue");
    }

    #[test]
    fn unfinished_macros_do_not_panic() {
        let parser = TreeSitterParser::new();
        for src in ["foo!( }", "foo!(é }", "foo!(", "fn f() { foo!(é", "fn f() { foo![é } }", "foo!{é"] {
            parser.parse_file("test.rs", src, "rust");
        }
    }

    #[test]
    fn long_paths_and_chains_take_linear_effort() {
        let start = std::time::Instant::now();
        parse(&format!("fn f() {{ T::{}z(); }}", "a::".repeat(200)));
        parse(&format!("fn f() {{ x{}; }}", ".map(|a| a.b())".repeat(200)));
        parse(&format!("fn f() {{ {}x{}; }}", "Some(".repeat(200), ")".repeat(200)));
        assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
    }

    #[test]
    fn query_override_from_dir_takes_effect() {
        use std::fs;
        let base = std::env::temp_dir().join(format!("ragpilot_qover_{}", std::process::id()));
        let pydir = base.join("python");
        fs::create_dir_all(&pydir).unwrap();
        // Override: tag function definitions with a custom kind the built-in
        // query never produces, so a match proves the override was used.
        fs::write(
            pydir.join("tags.scm"),
            "(function_definition name: (identifier) @name) @definition.routine\n",
        )
        .unwrap();

        let parser = TreeSitterParser::with_query_overrides(&base);
        let p = parser.parse("a.py", "def foo():\n    pass\n", "python");
        assert!(
            p.symbols.iter().any(|s| s.name == "foo" && s.kind == "routine"),
            "override query should tag foo as 'routine', got {:?}", p.symbols
        );

        // A language with no override directory still uses the built-in query.
        let q = parser.parse("a.rb", "class Foo\nend\n", "ruby");
        assert!(q.symbols.iter().any(|s| s.name == "Foo" && s.kind == "class"));

        fs::remove_dir_all(&base).ok();
    }
}
