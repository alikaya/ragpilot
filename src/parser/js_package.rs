//! Which source file an import of a package by its name means, from the
//! package's own `package.json`.
//!
//! The manifest often names built files (`./dist/index.js`) that are not in the
//! index. Each entry therefore keeps every file it may stand for, best guess
//! first; the resolver takes the first one the project has.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Package {
    pub name: String,
    /// Folder of the manifest, with a trailing `/`; empty for the root.
    dir: String,
    /// `(subpath, files)`, as in `exports`: `.`, `./utils`, `./locales/*`.
    entries: Vec<(String, Vec<String>)>,
    /// Without `exports`, every file of the package can be imported.
    open: bool,
}

const DECLARATIONS: [&str; 3] = [".d.ts", ".d.mts", ".d.cts"];
const CODE: [&str; 9] = [".js", ".mjs", ".cjs", ".jsx", ".ts", ".mts", ".cts", ".tsx", ".vue"];
/// Folders builds write to; what is below them usually mirrors `src/`.
const OUTPUT: [&str; 9] = ["dist", "lib", "build", "out", "output", "esm", "cjs", "es", "types"];

/// Limits on what a manifest may say; real ones stay far below. A pattern puts
/// the import into every `*` of every file, so their product has to be small.
const MAX_PATH: usize = 1024;
const MAX_STARS: usize = 4;
const MAX_FILES: usize = 32;

fn is_sane(path: &str) -> bool {
    path.len() <= MAX_PATH && path.matches('*').count() <= MAX_STARS
}

impl Package {
    /// `path` is the manifest's path in the project. `None` without a name.
    pub fn read(path: &str, manifest: &str) -> Option<Self> {
        let json: Value = serde_json::from_str(manifest).ok()?;
        let name = json.get("name")?.as_str().filter(|n| !n.is_empty() && n.len() <= MAX_PATH)?.to_string();
        let dir = path.strip_suffix("package.json")?.to_string();

        let mut entries = Vec::new();
        let exports = json.get("exports").filter(|e| !e.is_null());
        match exports {
            Some(Value::Object(map)) if map.keys().any(|k| k.starts_with('.')) => {
                for (subpath, target) in map {
                    entries.push((subpath.clone(), target));
                }
            }
            Some(target) => entries.push((".".to_string(), target)),
            None => {}
        }
        let mut entries: Vec<(String, Vec<String>)> = entries.into_iter()
            .map(|(subpath, target)| {
                let mut files = Vec::new();
                leaves(target, &mut files);
                files.retain(|f| is_sane(f));
                files.truncate(MAX_FILES);
                (subpath, files)
            })
            // `"./internal/*": null` hides files.
            .filter(|(subpath, files)| is_sane(subpath) && !files.is_empty())
            .collect();
        if exports.is_none() {
            let main = ["source", "module", "main", "types", "typings"].iter()
                .filter_map(|k| json.get(*k)?.as_str().filter(|f| is_sane(f)).map(String::from)).collect();
            entries.push((".".to_string(), main));
        }
        for (subpath, files) in &mut entries {
            *files = sources(subpath, files);
        }
        Some(Self { name, dir, entries, open: exports.is_none() })
    }

    /// The files `module`, an import that starts with this package's name, may
    /// stand for: project paths, best guess first, some without an extension.
    pub fn files(&self, module: &str) -> Vec<String> {
        let Some(rest) = module.strip_prefix(&self.name).filter(|_| module.len() <= MAX_PATH) else { return Vec::new() };
        let subpath = format!(".{rest}");
        let in_dir = |file: &str| format!("{}{file}", self.dir);
        if let Some((_, files)) = self.entries.iter().find(|(key, _)| *key == subpath) {
            return files.iter().map(|f| in_dir(f)).collect();
        }
        // As in Node, the pattern with the longest prefix wins.
        let pattern = self.entries.iter()
            .filter_map(|(key, files)| {
                let (before, after) = key.split_once('*')?;
                let part = subpath.strip_prefix(before)?.strip_suffix(after)?;
                Some((before.len(), part, files))
            })
            .max_by_key(|(len, ..)| *len);
        if let Some((_, part, files)) = pattern {
            return files.iter().map(|f| in_dir(&f.replace('*', part))).collect();
        }
        match rest.strip_prefix('/') {
            Some(file) if self.open => vec![in_dir(file), in_dir(&format!("src/{file}"))],
            _ => Vec::new(),
        }
    }
}

/// The name of the package `module` belongs to: `@scope/x` of `@scope/x/y`.
pub fn package_name(module: &str) -> &str {
    let names = if module.starts_with('@') { 2 } else { 1 };
    module.match_indices('/').nth(names - 1).map_or(module, |(at, _)| &module[..at])
}

/// Every file a conditional export names, whatever the condition.
fn leaves(target: &Value, out: &mut Vec<String>) {
    match target {
        Value::String(file) => out.push(file.clone()),
        Value::Array(all) => all.iter().for_each(|t| leaves(t, out)),
        Value::Object(all) => all.values().for_each(|t| leaves(t, out)),
        _ => {}
    }
}

fn sources(subpath: &str, files: &[String]) -> Vec<String> {
    let files: Vec<&str> = files.iter().map(|f| f.trim_start_matches("./")).collect();
    let is_declaration = |f: &&str| DECLARATIONS.iter().any(|e| f.ends_with(e));
    // The file itself, if it is source.
    let mut all: Vec<String> = files.iter().filter(|f| !is_declaration(f)).map(|f| f.to_string()).collect();
    // What it was built from: `dist/esm/a.mjs` is `src/a` or `a`.
    for file in &files {
        let Some(stem) = DECLARATIONS.iter().chain(&CODE).find_map(|e| file.strip_suffix(e)) else { continue };
        let mut inner = stem;
        while let Some((first, rest)) = inner.split_once('/') {
            if !OUTPUT.contains(&first) { break }
            inner = rest;
        }
        all.extend([format!("src/{inner}"), inner.to_string()]);
    }
    // Bundles are named freely; the subpath usually follows the source.
    let name = subpath.strip_prefix("./").unwrap_or("index");
    all.extend([format!("src/{name}"), name.to_string()]);
    all.extend(files.iter().filter(|f| is_declaration(f)).map(|f| f.to_string()));

    let mut seen = std::collections::HashSet::new();
    all.retain(|f| seen.insert(f.clone()));
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first(manifest: &str, module: &str) -> Vec<String> {
        Package::read("packages/x/package.json", manifest).unwrap().files(module)
    }

    #[test]
    fn source_conditions_come_before_built_files() {
        let files = first(
            r#"{"name": "zod", "exports": {"./v4": {"@zod/source": "./src/v4/index.ts", "types": "./v4/index.d.cts", "import": "./v4/index.js"},
                "./v4/locales/*": {"@zod/source": "./src/v4/locales/*"}}}"#, "zod/v4");
        assert!(files.iter().position(|f| f == "packages/x/src/v4/index.ts") < files.iter().position(|f| f == "packages/x/v4/index.d.cts"));
    }

    #[test]
    fn built_files_lead_back_to_the_source() {
        let m = r#"{"name": "@a/b", "exports": {".": "./dist/index.mjs", "./cookie": {"types": "./dist/types/helper/cookie.d.ts"},
            "./utils/*": "./dist/utils/*.js", "./utils/private/*": null}}"#;
        assert!(first(m, "@a/b").contains(&"packages/x/src/index".into()));
        assert!(first(m, "@a/b/cookie").contains(&"packages/x/src/helper/cookie".into()));
        assert!(first(m, "@a/b/utils/url").contains(&"packages/x/src/utils/url".into()));
        assert!(first(m, "@a/b/other").is_empty());
    }

    #[test]
    fn without_exports_any_file_can_be_imported() {
        let m = r#"{"name": "x", "main": "lib/main.js"}"#;
        assert!(first(m, "x").contains(&"packages/x/src/main".into()));
        assert_eq!(first(m, "x/util"), ["packages/x/util", "packages/x/src/util"]);
        assert!(Package::read("package.json", r#"{"private": true}"#).is_none());
        assert!(Package::read("package.json", "{").is_none());
    }

    #[test]
    fn a_pattern_cannot_blow_up() {
        let stars = "*".repeat(400_000);
        let many = vec!["\"./a/*.js\""; 10_000].join(",");
        let m = format!(r#"{{"name": "x", "exports": {{"./s/*": "./{stars}", "./m/*": [{many}], "./ok/*": "./*/*.ts"}}}}"#);
        let long = "y".repeat(400_000);
        let size = |module: &str| first(&m, module).iter().map(String::len).sum::<usize>();
        assert_eq!(size("x/s/y"), 0);
        assert_eq!(size(&format!("x/m/{long}")), 0);
        assert!(size(&format!("x/m/{}", &long[..900])) < 200_000);
        assert!(first(&m, "x/ok/b").contains(&"packages/x/b/b.ts".into()));
    }

    #[test]
    fn names_end_where_the_subpath_begins() {
        assert_eq!(package_name("zod/v4/core"), "zod");
        assert_eq!(package_name("@a/b/c/d"), "@a/b");
        assert_eq!(package_name("@a/b"), "@a/b");
        assert_eq!(package_name("react"), "react");
    }
}
