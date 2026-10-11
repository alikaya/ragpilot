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

/// Where a session is: its project scope, and the branch it is on when that
/// branch is not the project's main line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Where {
    pub scope: Scope,
    /// `None` on the main line (or outside git): records go to the project.
    pub branch: Option<String>,
    /// The project folder, for asking git about other branches.
    pub root: Option<PathBuf>,
}

impl Where {
    pub fn for_dir(dir: &Path) -> Where {
        let scope = Scope::for_dir(dir);
        let root = git(dir, &["rev-parse", "--show-toplevel"]).map(PathBuf::from);
        let branch = match &scope {
            Scope::Project(_) => feature_branch(dir),
            Scope::Global => None,
        };
        Where { scope, branch, root }
    }

    pub fn global() -> Where {
        Where { scope: Scope::Global, branch: None, root: None }
    }

    /// Where this session keeps a branch's own rules.
    pub fn branch_dir(&self, branch: &str) -> PathBuf {
        self.scope.dir().join("branches").join(branch_slug(branch))
    }
}

/// Names treated as a project's main line besides the remote's default.
const MAIN_LINES: &[&str] = &["main", "master", "develop", "dev", "trunk"];

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git").arg("-C").arg(dir).args(args)
        .stderr(std::process::Stdio::null()).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !text.is_empty()).then_some(text)
}

/// The repository's main line: the remote's default branch, else the first of
/// the usual names that exists locally.
pub fn default_branch(dir: &Path) -> Option<String> {
    if let Some(head) = git(dir, &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]) {
        return Some(head.trim_start_matches("origin/").to_string());
    }
    MAIN_LINES.iter()
        .find(|b| git(dir, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{b}")]).is_some())
        .map(|b| b.to_string())
}

/// The branch `dir` is on, when it is not a main line. A detached HEAD has none.
pub fn feature_branch(dir: &Path) -> Option<String> {
    let branch = git(dir, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if branch == "HEAD" || MAIN_LINES.contains(&branch.as_str()) || Some(&branch) == default_branch(dir).as_ref() {
        return None;
    }
    Some(branch)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchState {
    /// Still being worked on.
    Active,
    /// Merged into the main line.
    Merged,
    /// No longer exists locally.
    Gone,
}

/// Where `branch` forked from the main line, recorded with its first rule.
pub fn fork_point(root: &Path, branch: &str) -> Option<String> {
    git(root, &["merge-base", branch, &default_branch(root)?])
}

/// `base` is the fork point recorded when the branch's first rule was written.
/// A branch that has not moved past it has no work of its own yet, and git
/// cannot tell it apart from a merged one — it is still active.
pub fn branch_state(root: &Path, branch: &str, base: Option<&str>) -> BranchState {
    let Some(tip) = git(root, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]) else {
        return BranchState::Gone;
    };
    if base == Some(tip.as_str()) {
        return BranchState::Active;
    }
    let merged = default_branch(root).is_some_and(|main| {
        std::process::Command::new("git").arg("-C").arg(root)
            .args(["merge-base", "--is-ancestor", branch, &main])
            .stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success())
    });
    if merged { BranchState::Merged } else { BranchState::Active }
}

/// A branch name as a single path segment: `feature/x` → `feature_x`. The
/// real name is kept inside the file, so the mapping need not be reversible.
pub fn branch_slug(branch: &str) -> String {
    let slug: String = branch.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect();
    // Never `.` or `..`: the slug is a path segment, and a branch name can
    // arrive from outside git (the dashboard). Git itself forbids both.
    match slug.strip_prefix('.') {
        Some(rest) => format!("_{rest}"),
        None if slug.is_empty() => "_".to_string(),
        None => slug,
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
    text.lines().zip(visible_lines(text, scope)).filter(|(_, v)| *v).map(|(l, _)| l).collect::<Vec<_>>().join("\n")
}

/// Per line of a daily log, whether `scope` may see it — the rule of
/// [`visible_part`], kept line-aligned so a search hit (a line range) can be
/// checked against it.
pub fn visible_lines(text: &str, scope: &Scope) -> Vec<bool> {
    let mut out = Vec::new();
    let mut block_visible = true; // the `# date` title and anything before a block
    for line in text.lines() {
        if line.starts_with("## ") {
            block_visible = scope.sees(tag_of(line));
            out.push(block_visible);
        } else if is_note(line) {
            out.push(scope.sees(tag_of(line)));
        } else {
            out.push(block_visible);
        }
    }
    out
}

/// Whether a session at `at` may see a vault file at all, by its path
/// relative to the vault. Daily logs are decided per line instead.
pub fn sees_path(at: &Where, rel: &str) -> bool {
    let rel = rel.trim_start_matches("./");
    if rel.starts_with("unassigned/") || rel.starts_with("archive/branch-rules/") {
        return false;
    }
    // v1's thread lists: tasks.md replaced them. The search index can still
    // hold the old global list — 400 items from every project — until the
    // brain is re-indexed, and the file name alone does not say it moved.
    if rel == "threads.md" || rel.ends_with("/threads.md") {
        return false;
    }
    let Some(rest) = rel.strip_prefix("projects/") else { return true };
    let (id, inner) = rest.split_once('/').unwrap_or((rest, ""));
    if at.scope != Scope::Project(id.to_string()) {
        return false;
    }
    match inner.strip_prefix("branches/") {
        Some(branch_path) => {
            let slug = branch_path.split('/').next().unwrap_or("");
            at.branch.as_deref().map(branch_slug).as_deref() == Some(slug)
        }
        None => true,
    }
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
    fn a_session_sees_only_its_own_project_files_and_branch() {
        let at = Where { scope: a(), branch: Some("workflow-2816".into()), root: None };
        assert!(sees_path(&at, "knowledge/note.md"));
        assert!(sees_path(&at, "rules.md"));
        assert!(sees_path(&at, "projects/app-11111111/rules.md"));
        assert!(sees_path(&at, "projects/app-11111111/branches/workflow-2816/rules.md"));
        assert!(!sees_path(&at, "projects/app-11111111/branches/other/rules.md"));
        assert!(!sees_path(&at, "projects/other-22222222/rules.md"));
        assert!(!sees_path(&at, "unassigned/threads.md"));
        assert!(!sees_path(&at, "threads.md"), "v1's global list, possibly still in the index");
        assert!(sees_path(&at, "tasks.md"));
        assert!(!sees_path(&at, "archive/branch-rules/x.md"));
        let main = Where { scope: a(), branch: None, root: None };
        assert!(!sees_path(&main, "projects/app-11111111/branches/workflow-2816/rules.md"));
    }

    #[test]
    fn branch_names_become_one_path_segment() {
        assert_eq!(branch_slug("workflow-2816"), "workflow-2816");
        assert_eq!(branch_slug("feature/horoz"), "feature_horoz");
        // Path segments that would climb out of branches/.
        assert_eq!(branch_slug(".."), "_.");
        assert_eq!(branch_slug("."), "_");
        assert_eq!(branch_slug(""), "_");
    }

    #[test]
    fn a_feature_branch_is_told_apart_from_the_main_line_and_tracked_to_its_merge() {
        let repo = std::env::temp_dir().join(format!("ragpilot_branch_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        let g = |args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=master"]).args(args)
            .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().unwrap().success());
        g(&["init", "-q"]);
        g(&["commit", "-q", "--allow-empty", "-m", "base"]);
        assert_eq!(feature_branch(&repo), None, "master is the main line");

        g(&["checkout", "-q", "-b", "workflow-2816"]);
        assert_eq!(feature_branch(&repo), Some("workflow-2816".into()));
        // A rule noted right after branching: no commits of its own yet, which
        // git alone cannot tell apart from merged.
        let base = fork_point(&repo, "workflow-2816");
        assert_eq!(branch_state(&repo, "workflow-2816", base.as_deref()), BranchState::Active);

        g(&["commit", "-q", "--allow-empty", "-m", "work"]);
        assert_eq!(branch_state(&repo, "workflow-2816", base.as_deref()), BranchState::Active);

        g(&["checkout", "-q", "master"]);
        g(&["merge", "-q", "--ff-only", "workflow-2816"]);
        assert_eq!(branch_state(&repo, "workflow-2816", base.as_deref()), BranchState::Merged);
        g(&["branch", "-q", "-d", "workflow-2816"]);
        assert_eq!(branch_state(&repo, "workflow-2816", base.as_deref()), BranchState::Gone);
        std::fs::remove_dir_all(&repo).ok();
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
