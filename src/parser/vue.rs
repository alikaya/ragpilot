//! Vue single-file components, read as TypeScript.
//!
//! [`as_script`] turns a component into a script of the same length, so every
//! byte offset and line number stays what it was: `<script>` blocks are kept as
//! they are, template expressions become statements, and the rest becomes blank.
//!
//! | in the template                | in the script                       |
//! |--------------------------------|-------------------------------------|
//! | `<li>` … `</li>`               | `{` … `}`                           |
//! | `{{ name(x) }}`, `:a="f(x)"`   | `(name(x))`, `(f(x))`               |
//! | `@click="a(); b()"`            | `{a(); b()}`                        |
//! | `@click="save"`                | `new save` — called, if not by us   |
//! | `v-for="(x, i) in items"`      | `let [x, i ]= items`                |
//! | `#item="{ row }"`              | `let { row }`                       |
//!
//! An element is a block because `v-for` and slots declare names for it.

use super::scope::{ScopeFacts, OPEN, UNKNOWN};
use super::{CallRef, ParsedFile, Symbol};

/// The script a component amounts to, and the components its template uses.
pub struct Script {
    pub text: String,
    /// `(byte offset, tag name)` of every tag that may be a component.
    pub components: Vec<(usize, String)>,
    /// `<script setup>`: what it declares is visible in the template.
    pub setup: bool,
}

/// Elements that have no closing tag.
const VOID: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track", "wbr",
];

/// What Vue itself provides, and tags that only look like components.
const BUILT_IN: &[&str] = &["component", "slot", "template", "Transition", "TransitionGroup", "KeepAlive", "Suspense", "Teleport"];

struct Tag<'a> {
    name: &'a str,
    /// `(name, range of the value)`; the value is inside quotes.
    attributes: Vec<(&'a str, usize, std::ops::Range<usize>)>,
    closing: bool,
    self_closing: bool,
    /// Offset just past the `>`.
    end: usize,
}

pub fn as_script(src: &str) -> Script {
    let mut s = Reader {
        src,
        out: src.bytes().map(|b| if b == b'\n' { b } else { b' ' }).collect(),
        components: Vec::new(),
        setup: false,
        unfinished: 0,
    };
    s.file();
    Script {
        // Blanks replace whole characters and kept ranges end between two, so
        // this does not fail; a component without a script is the safe answer.
        text: String::from_utf8(s.out).unwrap_or_else(|_| " ".repeat(src.len())),
        components: s.components,
        setup: s.setup,
    }
}

struct Reader<'a> {
    src: &'a str,
    out: Vec<u8>,
    components: Vec<(usize, String)>,
    setup: bool,
    /// Tags without an end seen so far.
    unfinished: usize,
}

impl<'a> Reader<'a> {
    fn file(&mut self) {
        let mut at = 0;
        while let Some(open) = self.next_tag(at, self.src.len()) {
            let Some(tag) = self.tag(open) else {
                if self.give_up() { return }
                at = open + 1;
                continue;
            };
            at = tag.end;
            if tag.closing || tag.self_closing {
                continue;
            }
            let attribute = |name: &str| tag.attributes.iter().find(|a| a.0 == name).map(|a| &self.src[a.2.clone()]);
            if tag.name == "template" && attribute("lang").is_none_or(|l| l == "html") {
                at = self.template(tag.end);
                continue;
            }
            let end = self.src[at..].find(&format!("</{}", tag.name)).map_or(self.src.len(), |i| at + i);
            if tag.name == "script" {
                self.setup |= attribute("setup").is_some();
                self.keep(at..end);
                if end < self.src.len() { self.put(end, b";") }
            }
            at = end;
        }
    }

    /// Read markup up to the end of the block it is in.
    fn template(&mut self, mut at: usize) -> usize {
        let mut open: Vec<&str> = vec!["template"];
        loop {
            let tag_at = self.next_tag(at, self.src.len());
            self.interpolations(at..tag_at.unwrap_or(self.src.len()));
            let Some(start) = tag_at else {
                return self.src.len();
            };
            let Some(tag) = self.tag(start) else {
                if self.give_up() { return self.src.len() }
                at = start + 1;
                continue;
            };
            at = tag.end;
            if tag.closing {
                let Some(depth) = open.iter().rposition(|n| *n == tag.name) else { continue };
                // Elements left open inside this one end with it. There is
                // room for their braces: `</` and `>` alone take three.
                let left = open.len() - depth;
                open.truncate(depth);
                if depth == 0 {
                    self.put(start, "}".repeat((left - 1).min(tag.end - start)).as_bytes());
                    return at;
                }
                self.put(start, "}".repeat(left.min(tag.end - start)).as_bytes());
                continue;
            }
            self.put(start, b"{");
            let is_component = tag.name.contains(|c: char| c == '-' || c.is_ascii_uppercase());
            if is_component && !BUILT_IN.contains(&tag.name) {
                self.components.push((start + 1, tag.name.to_string()));
            }
            for (name, start, value) in &tag.attributes {
                self.attribute(name, *start, value.clone());
            }
            if tag.self_closing || VOID.contains(&tag.name) {
                self.put(tag.end - 1, b"}");
            } else {
                self.put(tag.end - 1, b";");
                open.push(tag.name);
            }
        }
    }

    /// A tag that does not end was read to the end of the file. Doing so for
    /// every `<` of a large broken file would take minutes.
    fn give_up(&mut self) -> bool {
        self.unfinished += 1;
        self.unfinished > 50
    }

    fn interpolations(&mut self, text: std::ops::Range<usize>) {
        let mut at = text.start;
        while let Some(i) = self.src[at..text.end].find("{{") {
            let start = at + i + 2;
            let Some(len) = self.src[start..text.end].find("}}") else { return };
            if !self.src[start..start + len].trim().is_empty() {
                self.put(start - 2, b";(");
                self.keep(start..start + len);
                self.put(start + len, b");");
            }
            at = start + len + 2;
        }
    }

    fn attribute(&mut self, name: &str, start: usize, value: std::ops::Range<usize>) {
        let src = self.src;
        let text = &src[value.clone()];
        if text.trim().is_empty() || !name.starts_with([':', '@', '#', 'v']) {
            return;
        }
        // End the statement the attribute before this one became.
        if start > 0 && matches!(self.src.as_bytes()[start - 1], b' ' | b'\t') {
            self.put(start - 1, b";");
        }
        let before = |n: usize| value.start - n;
        if name == "v-for" {
            let Some((names, separator)) = for_names(text) else { return };
            self.put(before(6), b"let [");
            let names = value.start + names.start..value.start + names.end;
            self.keep(names);
            self.put(value.start + separator, b"]=");
            self.keep(value.start + separator + 2..value.end);
            self.put(value.end, b";");
        } else if name.starts_with('#') || name.starts_with("v-slot") {
            self.put(before(4), b"let ");
            self.keep(value.clone());
            self.put(value.end, b";");
        } else if name.starts_with('@') || name.starts_with("v-on:") {
            let path = text.trim();
            let is_path = path.split('.').all(|p| {
                !p.is_empty() && !p.starts_with(|c: char| c.is_ascii_digit())
                    && p.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '$')
            });
            self.put(before(4), if is_path { b"new " } else { b"   {" });
            self.keep(value.clone());
            self.put(value.end, if is_path { b";" } else { b"}" });
        } else if name.starts_with([':', 'v']) && (name.starts_with(':') || name.starts_with("v-")) {
            self.put(before(2), b";(");
            self.keep(value.clone());
            self.put(value.end, b")");
        }
    }

    fn put(&mut self, at: usize, bytes: &[u8]) {
        self.out[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn keep(&mut self, range: std::ops::Range<usize>) {
        self.out[range.clone()].copy_from_slice(&self.src.as_bytes()[range]);
    }

    /// Offset of the next `<` that opens or closes an element.
    fn next_tag(&self, mut at: usize, end: usize) -> Option<usize> {
        loop {
            at += self.src[at..end].find('<')?;
            let rest = &self.src[at..];
            if rest.starts_with("<!--") {
                at += rest.find("-->")? + 3;
            } else if rest[1..].trim_start_matches('/').starts_with(|c: char| c.is_ascii_alphabetic()) {
                return Some(at);
            } else {
                at += 1;
            }
        }
    }

    fn tag(&self, start: usize) -> Option<Tag<'a>> {
        let src = self.src;
        let bytes = src.as_bytes();
        let space = |i: usize| bytes.get(i).is_some_and(|b| b.is_ascii_whitespace());
        let until = |from: usize, stop: &[char]| src[from..].find(|c: char| c.is_whitespace() || stop.contains(&c)).map(|i| from + i);

        let closing = bytes.get(start + 1) == Some(&b'/');
        let name_at = start + 1 + usize::from(closing);
        let mut at = until(name_at, &['>', '/'])?;
        let name = &src[name_at..at];
        let mut attributes = Vec::new();
        loop {
            while space(at) { at += 1 }
            match *bytes.get(at)? {
                b'>' => return Some(Tag { name, attributes, closing, self_closing: bytes[at - 1] == b'/', end: at + 1 }),
                b'/' => { at += 1; continue }
                _ => {}
            }
            // `=` may not start a name, but must not stop the reader either.
            let from = at;
            at = until(at + src[at..].chars().next()?.len_utf8(), &['>', '/', '='])?;
            // `#item.name/x` and `v-bind:a/b` do not occur; `/` ends a name.
            let attribute = &src[from..at];
            let mut equals = at;
            while space(equals) { equals += 1 }
            if bytes.get(equals) != Some(&b'=') {
                attributes.push((attribute, from, at..at));
                continue;
            }
            at = equals + 1;
            while space(at) { at += 1 }
            let quote = *bytes.get(at)?;
            if quote == b'"' || quote == b'\'' {
                let value = at + 1;
                at = value + src[value..].find(quote as char)?;
                attributes.push((attribute, from, value..at));
                at += 1;
            } else {
                at = until(at, &['>'])?;
                attributes.push((attribute, from, at..at));
            }
        }
    }
}

/// `(item, index) in items`: the range of the names, and where `in` is.
fn for_names(text: &str) -> Option<(std::ops::Range<usize>, usize)> {
    let separator = text.match_indices(char::is_whitespace).map(|(i, w)| i + w.len())
        .find(|&i| (text[i..].starts_with("in") || text[i..].starts_with("of"))
            && text[i + 2..].starts_with(char::is_whitespace))?;
    let names = text[..separator].trim_end();
    let start = names.len() - names.trim_start().len();
    Some(match names.trim_start().strip_prefix('(').and_then(|n| n.strip_suffix(')')) {
        Some(inner) => (start + 1..start + 1 + inner.len(), separator),
        None => (start..names.len(), separator),
    })
}

/// Complete what was read from [`Script::text`]: the component is the default
/// export, its tags are calls of other components, and in an options component
/// `this.save()` and the template's `save()` are its own `save`.
pub fn finish(script: &Script, src: &str, parsed: &mut ParsedFile) {
    let Some(component) = parsed.symbols.first().filter(|s| s.kind == "component").cloned() else { return };
    let facts = &mut parsed.facts;
    facts.bindings.retain(|(name, _)| name != "default");
    facts.bindings.push(("default".into(), format!("@{}", component.name)));

    if !script.setup {
        let prefix = format!("{}::", parsed.path);
        let lines: Vec<&str> = src.lines().collect();
        for call in parsed.calls.iter_mut().filter(|c| c.target == OPEN || c.target == UNKNOWN) {
            let line = lines.get(call.call_line - 1).copied().unwrap_or("");
            if call.target == UNKNOWN && !line.contains(&format!("this.{}", call.callee_name)) {
                continue;
            }
            let mut own = parsed.symbols.iter().filter(|s: &&Symbol| s.name == call.callee_name && s.kind != "component");
            if let (Some(s), None) = (own.next(), own.next()) {
                call.target = format!("@{}", s.id.strip_prefix(&prefix).unwrap_or(&s.id));
            }
        }
    }

    let mut line = 1;
    let mut counted = 0;
    for (at, tag) in &script.components {
        line += src[counted..*at].matches('\n').count();
        counted = *at;
        let (name, target) = component_target(tag, &parsed.facts);
        parsed.calls.push(CallRef { caller_id: component.id.clone(), callee_name: name, call_line: line, target });
    }
}

/// `<user-list>` may be `UserList` or `userList`.
fn component_target(tag: &str, facts: &ScopeFacts) -> (String, String) {
    let mut pascal = String::new();
    for part in tag.split('-') {
        let mut chars = part.chars();
        pascal.extend(chars.next().map(|c| c.to_ascii_uppercase()));
        pascal.push_str(chars.as_str());
    }
    let camel = pascal[..1].to_ascii_lowercase() + &pascal[1..];
    // `<Form.Item>` is a member of what `Form` is.
    for name in [tag, &pascal, &camel] {
        let (head, member) = name.split_once('.').map_or((name, None), |(h, m)| (h, Some(m)));
        let known = facts.bindings.iter().chain(&facts.types).find(|(n, _)| n == head);
        if let Some((_, target)) = known {
            return match member {
                Some(m) => (m.rsplit('.').next().unwrap_or(m).to_string(), super::scope::member(Some(target.clone()), m).unwrap_or_else(|| UNKNOWN.into())),
                None => (super::scope::callee_of(target).unwrap_or(head).to_string(), target.clone()),
            };
        }
    }
    // Registered globally, or imported by a build plugin.
    (pascal, OPEN.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{Parser, TreeSitterParser};

    fn calls(src: &str) -> Vec<(String, usize, String)> {
        let parsed = TreeSitterParser::new().parse("src/Page.vue", src, "vue");
        parsed.calls.into_iter().map(|c| (c.callee_name, c.call_line, c.target)).collect()
    }

    fn call(name: &str, line: usize, target: &str) -> (String, usize, String) {
        (name.into(), line, target.into())
    }

    #[test]
    fn the_script_keeps_length_and_lines() {
        let src = "<template>\n  <p title=\"ş\">{{ ğ(a) }}</p>\n</template>\n<script setup>\nconst ğ = x => x\n</script>\n";
        let script = as_script(src);
        assert_eq!(script.text.len(), src.len());
        assert_eq!(script.text.lines().count(), src.lines().count());
        assert_eq!(script.text.find("const ğ"), src.find("const ğ"));
    }

    #[test]
    fn template_expressions_are_calls() {
        let src = "<script setup lang=\"ts\">\nimport { total as sum } from './math'\nfunction save() {}\nfunction go() {}\n</script>\n\
            <template>\n  <!-- save() -->\n  <form @submit.prevent=\"save\" :class=\"{ on: sum(1) > 2 }\">\n    \
            <br>\n    <input v-if=\"a < b\" @input=\"go(); save()\" />\n    {{ sum(2) }} {{ sum(3) }}\n  </form>\n</template>\n\
            <style>\n.a { color: save(); }\n</style>\n";
        assert_eq!(calls(src), [
            call("save", 8, "@save"), call("total", 8, "m:./math|total"),
            call("go", 10, "@go"), call("save", 10, "@save"),
            call("total", 11, "m:./math|total"), call("total", 11, "m:./math|total"),
        ]);
    }

    #[test]
    fn names_declared_by_the_template_hide_the_scripts() {
        let src = "<template>\n  <ul>\n    <li v-for=\"(row, i) in list()\" :key=\"row()\">{{ row() }}</li>\n    \
            <li>{{ row() }}</li>\n    <List v-slot=\"{ row }\"><b>{{ row() }}</b></List>\n  </ul>\n</template>\n\
            <script setup>\nconst row = () => 1\nconst list = () => []\n</script>\n";
        let own: Vec<usize> = calls(src).into_iter().filter(|c| c.2 == "@row").map(|c| c.1).collect();
        assert_eq!(own, [4]);
        assert!(calls(src).contains(&call("list", 3, "@list")));
    }

    #[test]
    fn tags_are_calls_of_the_components_they_name() {
        let src = "<script setup>\nimport UserCard from './UserCard.vue'\nimport { Form } from './form'\n\
            const Chart = defineAsyncComponent(() => import('./Chart.vue'))\n</script>\n\
            <template>\n  <div>\n    <user-card /><UserCard></UserCard>\n    <Chart/>\n    <Form.Item/>\n    <AutoImported/>\n  </div>\n</template>\n";
        let found: Vec<_> = calls(src).into_iter().filter(|c| c.1 > 5).collect();
        assert_eq!(found, [
            call("UserCard", 8, "m:./UserCard.vue|default"), call("UserCard", 8, "m:./UserCard.vue|default"),
            call("Chart", 9, "m:./Chart.vue|default"), call("Item", 10, "m:./form|Form.Item"),
            call("AutoImported", 11, OPEN),
        ]);
    }

    #[test]
    fn an_options_component_calls_its_own_methods() {
        let src = "<template>\n  <a @click=\"load()\">x</a>\n</template>\n<script>\nexport default {\n  methods: {\n    \
            load() { this.draw(); other.draw() },\n    draw() {},\n  },\n}\n</script>\n";
        let found = calls(src);
        assert!(found.iter().any(|c| c.0 == "load" && c.1 == 2 && c.2.starts_with('@')), "{found:?}");
        assert!(found.iter().any(|c| c.0 == "draw" && c.2.starts_with('@')), "{found:?}");
    }

    #[test]
    fn a_large_broken_file_is_given_up_on() {
        let start = std::time::Instant::now();
        as_script(&format!("<template>{}", "<a ".repeat(300_000)));
        as_script(&"<a x=\" ".repeat(100_001));
        assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
    }

    #[test]
    fn broken_markup_does_not_break_the_script() {
        for src in ["<template><div", "<template>{{ a", "<template></b></template>", "<template><p :a=\"", "<", "<script setup",
            "<script setup>const a = 1", "<script>", "<template><p #=\"é\" :=\"é\"@=\"é\">",
            "<template><li><li><li></template><script setup>const a = () => b()</script>"] {
            assert_eq!(as_script(src).text.len(), src.len());
        }
        assert_eq!(calls("<template><li><li></template>\n<script setup>\nfunction b() {}\nb()\n</script>"), [call("b", 4, "@b")]);
    }
}
