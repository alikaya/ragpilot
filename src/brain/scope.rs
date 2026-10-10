//! Which project a brain record belongs to.
//!
//! A session working in one project must not see another project's rules,
//! open threads or decisions: what is true of xrm24 is noise — or worse, a
//! wrong instruction — in a Godot game. Every record therefore carries a
//! scope, and every read is filtered by the scope of the session asking.
//!
//! Records written before scopes existed carry no tag. They belong to no
//! session until they are assigned, rather than to every session as before.

use std::path::{Path, PathBuf};

use crate::paths::Registry;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// A registered project, by id.
    Project(String),
    /// Outside any registered project. Records written here are visible to
    /// every session; the default for a project session is its own scope.
    Global,
}

impl Scope {
    /// The project `dir` is in: the nearest registered ancestor, so a session
    /// opened in `app/src` belongs to `app`, and one opened in
    /// `Portal/THPayment` belongs to THPayment, not to Portal. Anywhere else,
    /// or with no readable registry, the scope is global.
    pub fn for_dir(dir: &Path) -> Scope {
        match Registry::load() {
            Ok(registry) => Self::for_dir_in(&registry, dir),
            Err(_) => Scope::Global,
        }
    }

    pub fn for_dir_in(registry: &Registry, dir: &Path) -> Scope {
        let start = crate::paths::canonical(dir).unwrap_or_else(|_| dir.to_path_buf());
        start
            .ancestors()
            .find_map(|a| registry.lookup(a))
            .map(|e| Scope::Project(e.id.clone()))
            .unwrap_or(Scope::Global)
    }

    /// The scope of the process asking: its working directory.
    pub fn current() -> Scope {
        std::env::current_dir().map(|d| Self::for_dir(&d)).unwrap_or(Scope::Global)
    }

    /// Marker written at the end of a log line or a session heading.
    pub fn tag(&self) -> String {
        match self {
            Scope::Project(id) => format!("‹p:{id}›"),
            Scope::Global => "‹global›".to_string(),
        }
    }

    /// Whether a record carrying `tag` is visible to this scope. Untagged
    /// records — everything written before scopes existed — are not.
    pub fn sees(&self, tag: Option<&str>) -> bool {
        match (self, tag) {
            (_, Some("‹global›")) => true,
            (Scope::Project(id), Some(t)) => t == format!("‹p:{id}›"),
            _ => false,
        }
    }

    /// Where this scope keeps its own rules and threads.
    pub fn dir(&self) -> PathBuf {
        match self {
            Scope::Project(id) => super::dir().join("projects").join(id),
            Scope::Global => super::dir(),
        }
    }
}

/// The scope tag at the end of `line`, if it has one.
pub fn tag_of(line: &str) -> Option<&str> {
    let line = line.trim_end();
    let start = line.rfind('‹')?;
    let tag = &line[start..];
    (tag.ends_with('›') && (tag.starts_with("‹p:") || tag == "‹global›")).then_some(tag)
}

/// `line` without its scope tag.
pub fn untagged(line: &str) -> &str {
    match tag_of(line) {
        Some(tag) => line.trim_end().strip_suffix(tag).unwrap_or(line).trim_end(),
        None => line,
    }
}

/// The part of a daily log visible to `scope`.
///
/// A daily is append-only and shared, so a note written by one project can
/// land after another project's session block. Each note line therefore
/// decides for itself by its own tag; any other line belongs to the session
/// block above it, which decides by the tag on its heading.
pub fn visible_part(text: &str, scope: &Scope) -> String {
    let mut out = Vec::new();
    let mut block_visible = true; // the `# date` title and anything before a block
    for line in text.lines() {
        if line.starts_with("## ") {
            block_visible = scope.sees(tag_of(line));
            if block_visible {
                out.push(line);
            }
        } else if is_note(line) {
            if scope.sees(tag_of(line)) {
                out.push(line);
            }
        } else if block_visible {
            out.push(line);
        }
    }
    out.join("\n")
}

/// `- HH:MM [kind] …`, as `append_note` writes it.
fn is_note(line: &str) -> bool {
    let b = line.as_bytes();
    line.starts_with("- ")
        && b.len() > 9
        && b[2].is_ascii_digit()
        && b[3].is_ascii_digit()
        && b[4] == b':'
        && b[5].is_ascii_digit()
        && b[6].is_ascii_digit()
        && line[7..].trim_start().starts_with('[')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a() -> Scope { Scope::Project("app-11111111".into()) }
    fn b() -> Scope { Scope::Project("other-22222222".into()) }

    #[test]
    fn a_project_sees_its_own_and_global_records_only() {
        assert!(a().sees(Some("‹p:app-11111111›")));
        assert!(a().sees(Some("‹global›")));
        assert!(!a().sees(Some("‹p:other-22222222›")));
        assert!(!a().sees(None), "untagged legacy records belong to nobody");
        assert!(Scope::Global.sees(Some("‹global›")));
        assert!(!Scope::Global.sees(Some("‹p:app-11111111›")));
    }

    #[test]
    fn tags_are_found_and_removed() {
        let line = "- 14:02 [decision] keep the index ‹p:app-11111111›";
        assert_eq!(tag_of(line), Some("‹p:app-11111111›"));
        assert_eq!(untagged(line), "- 14:02 [decision] keep the index");
        assert_eq!(tag_of("- 14:02 [decision] no tag"), None);
        assert_eq!(untagged("- plain"), "- plain");
    }

    #[test]
    fn a_daily_shows_each_scope_only_its_part() {
        let daily = "# 2026-10-10\n\n\
            - 09:00 [decision] legacy, untagged\n\
            \n## Session 10:00 ‹p:app-11111111›\n\nApp work.\n\n### Decisions\n\n- app decision\n\
            - 10:30 [decision] other's note, after app's block ‹p:other-22222222›\n\
            \n## Session 11:00 ‹p:other-22222222›\n\nOther work.\n\n### Decisions\n\n- other decision\n\
            - 11:30 [decision] global note ‹global›\n";

        let mine = visible_part(daily, &a());
        assert!(mine.contains("App work.") && mine.contains("app decision"));
        assert!(mine.contains("global note"));
        assert!(!mine.contains("Other work") && !mine.contains("other decision"));
        assert!(!mine.contains("other's note"), "a note decides by its own tag, not its position");
        assert!(!mine.contains("legacy"));

        let theirs = visible_part(daily, &b());
        assert!(theirs.contains("other decision") && theirs.contains("other's note"));
        assert!(!theirs.contains("App work"));
    }

    #[test]
    fn the_nearest_registered_ancestor_owns_a_directory() {
        let base = std::env::temp_dir().join(format!("ragpilot_scope_{}", std::process::id()));
        let outer = base.join("Portal");
        let inner = outer.join("THPayment");
        std::fs::create_dir_all(inner.join("src")).unwrap();
        let reg_path = base.join("registry.json");
        let c = |p: &Path| crate::paths::canonical(p).unwrap().to_string_lossy().to_string();
        std::fs::write(&reg_path, format!(
            r#"{{"version":1,"projects":{{"{}":{{"id":"portal-aaaaaaaa","created":"x"}},"{}":{{"id":"thpayment-bbbbbbbb","created":"x"}}}}}}"#,
            c(&outer), c(&inner)
        )).unwrap();
        let reg = Registry::load_from(&reg_path).unwrap();

        assert_eq!(Scope::for_dir_in(&reg, &inner.join("src")), Scope::Project("thpayment-bbbbbbbb".into()));
        assert_eq!(Scope::for_dir_in(&reg, &outer), Scope::Project("portal-aaaaaaaa".into()));
        assert_eq!(Scope::for_dir_in(&reg, &base), Scope::Global);
        std::fs::remove_dir_all(&base).ok();
    }
}
