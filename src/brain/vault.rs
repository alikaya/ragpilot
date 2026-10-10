//! Reading and writing the vault's markdown.
//!
//! Every write here is an **append**. Nothing in this module edits or deletes
//! an existing line — that guarantee is what lets the compiler (and the agent)
//! be wrong without losing anything.

use anyhow::{Context, Result};
use std::path::PathBuf;

use super::scope::{self, BranchState, Scope, Where};
use super::{daily_dir, dir, persona_path};
use crate::tokens;

/// Subsection headings written by every flush, so `brain_load` can find them
/// again without guessing. The flush template guarantees the structure; the
/// loader never has to infer it.
pub const DECISIONS_HEADING: &str = "### Decisions";
pub const OPEN_THREADS_HEADING: &str = "### Open threads";

/// How far back `brain_load` looks for decisions.
const RECENT_DAYS: usize = 7;
/// Share of the load budget the persona may take before it is trimmed.
const PERSONA_BUDGET_SHARE: f64 = 0.2;
/// Most of the budget rules may take. They are instructions, not background —
/// trimming them away is how the same correction gets made twice — so they
/// come before threads and decisions, which still keep at least the share
/// persona and rules leave between them.
const RULES_BUDGET_SHARE: f64 = 0.6;

/// Corrections the user has given, kept until they are edited out by hand.
/// These are the global ones; a project keeps its own under `projects/<id>/`.
pub fn rules_path() -> PathBuf { dir().join("rules.md") }
/// Work that is open across days, rather than only in the last session.
pub fn threads_path() -> PathBuf { dir().join("threads.md") }

pub fn rules_path_for(scope: &Scope) -> PathBuf { scope.dir().join("rules.md") }
pub fn threads_path_for(scope: &Scope) -> PathBuf { scope.dir().join("threads.md") }

/// Run a vault write under an exclusive lock.
///
/// Every Claude and Codex session runs its own MCP server, and hooks, the
/// compiler and the dashboard are processes of their own: there is no single
/// writer unless the code makes one. Read-modify-write sequences such as
/// `update_threads` would otherwise let one session overwrite another's
/// change. The lock is released when the file handle drops — on return, on
/// error, and when a process dies holding it.
pub(crate) fn locked<T>(write: impl FnOnce() -> Result<T>) -> Result<T> {
    std::fs::create_dir_all(dir())?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir().join(".lock"))
        .context("Cannot open the brain lock")?;
    lock.lock().context("Cannot take the brain lock")?;
    write()
}

const ACTIVE_HEADING: &str = "## Active";
const CLOSED_HEADING: &str = "## Closed";

/// Starting content for the two files `brain init` creates.
pub fn rules_template(today: &str) -> String {
    format!(
        "---\ntitle: Rules\nupdated: {today}\n---\n\n\
         # Rules\n\n\
         Corrections you were given, and the reason behind each one. Every session\n\
         starts with this file, so a correction only has to be made once.\n\n\
         Add one with `brain_note` and `kind: \"rule\"`. Edit or delete freely — this\n\
         file is yours; the compiler never rewrites it.\n"
    )
}

pub fn branch_rules_template(branch: &str, base: Option<&str>, today: &str) -> String {
    let base = base.map(|b| format!("base: {b}\n")).unwrap_or_default();
    format!(
        "---\ntitle: Branch rules\nbranch: {branch}\n{base}updated: {today}\n---\n\n\
         # Rules for branch `{branch}`\n\n\
         Loaded only while this branch is checked out. When it is merged or\n\
         deleted, the next session asks whether they should hold for the whole\n\
         project or be dropped.\n"
    )
}

/// A header field of a branch-rules file (`branch`, `base`).
fn header_field(text: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}: ");
    text.lines().take(8).find_map(|l| l.strip_prefix(prefix.as_str())).map(|b| b.trim().to_string())
}

/// Rule entries of a rules file: the `- **rule…**` line and the lines under it.
pub fn rule_entries(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        if line.trim_start().starts_with("- **rule") {
            out.push(line.trim_end().to_string());
            inside = true;
        } else if inside && line.starts_with("  ") && !line.trim().is_empty() {
            let last = out.last_mut().unwrap();
            last.push('\n');
            last.push_str(line.trim_end());
        } else {
            inside = false;
        }
    }
    out
}

fn is_always(entry: &str) -> bool {
    entry.trim_start().starts_with("- **rule (always):**")
}

/// A session's rules in load order: every always-rule first — branch, then
/// project, then global — and the topic rules after them in the same order.
/// When the budget cuts, it cuts topic rules, and the most general first.
fn rules_for(at: &Where) -> String {
    let mut files: Vec<PathBuf> = Vec::new();
    if let Some(b) = &at.branch {
        files.push(at.branch_dir(b).join("rules.md"));
    }
    if at.scope != Scope::Global {
        files.push(rules_path_for(&at.scope));
    }
    files.push(rules_path());
    let entries: Vec<String> = files.iter()
        .flat_map(|f| rule_entries(&std::fs::read_to_string(f).unwrap_or_default()))
        .collect();
    let (always, topic): (Vec<_>, Vec<_>) = entries.into_iter().partition(|e| is_always(e));
    always.into_iter().chain(topic).collect::<Vec<_>>().join("\n")
}

/// Rules of branches that are merged or gone, waiting for someone to decide
/// whether they hold for the whole project. Other active branches' rules are
/// not shown at all.
pub fn pending_branch_rules(at: &Where) -> Vec<(String, BranchState, Vec<String>)> {
    let (Scope::Project(_), Some(root)) = (&at.scope, &at.root) else { return Vec::new() };
    let Ok(dirs) = std::fs::read_dir(at.scope.dir().join("branches")) else { return Vec::new() };
    let mut out = Vec::new();
    for d in dirs.flatten() {
        let text = std::fs::read_to_string(d.path().join("rules.md")).unwrap_or_default();
        let Some(branch) = header_field(&text, "branch") else { continue };
        if at.branch.as_deref() == Some(branch.as_str()) {
            continue;
        }
        let state = scope::branch_state(root, &branch, header_field(&text, "base").as_deref());
        let entries = rule_entries(&text);
        if state != BranchState::Active && !entries.is_empty() {
            out.push((branch, state, entries));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn render_pending(pending: &[(String, BranchState, Vec<String>)]) -> String {
    let mut out = String::new();
    for (branch, state, entries) in pending {
        let how = if *state == BranchState::Merged { "merged" } else { "deleted" };
        out.push_str(&format!("- `{branch}` ({how}) — {} rule(s):\n", entries.len()));
        for e in entries {
            let first = e.lines().next().unwrap_or("").trim_start_matches("- ");
            out.push_str(&format!("  - {}\n", first.chars().take(140).collect::<String>()));
        }
    }
    out.push_str("\nAsk the user, per branch, whether these hold for the whole project. Then, in the project folder: \
                  `ragpilot brain branch-rules <branch> --promote` (keep, project-wide) or `--drop`.");
    out
}

/// Settle a merged or deleted branch's rules: move them to the project, or
/// drop them. Either way the branch file is archived, not deleted.
pub fn settle_branch_rules(at: &Where, branch: &str, promote: bool) -> Result<usize> {
    locked(|| {
        let file = at.branch_dir(branch).join("rules.md");
        let text = std::fs::read_to_string(&file)
            .with_context(|| format!("No rules recorded for branch '{branch}' in this project"))?;
        let entries = rule_entries(&text);
        if promote {
            let path = rules_path_for(&at.scope);
            std::fs::create_dir_all(at.scope.dir())?;
            let mut project = std::fs::read_to_string(&path).unwrap_or_else(|_| rules_template(&today()));
            for e in &entries {
                if !project.contains(e.lines().next().unwrap_or("")) {
                    project = format!("{}\n\n{e}\n", project.trim_end());
                }
            }
            std::fs::write(&path, project)?;
        }
        let archive = dir().join("archive").join("branch-rules");
        std::fs::create_dir_all(&archive)?;
        let id = match &at.scope { Scope::Project(id) => id.as_str(), Scope::Global => "global" };
        let kept = if promote { "promoted" } else { "dropped" };
        std::fs::rename(&file, archive.join(format!("{id}-{}-{kept}-{}.md", scope::branch_slug(branch), today())))?;
        let _ = std::fs::remove_dir(at.branch_dir(branch));
        Ok(entries.len())
    })
}

pub fn threads_template(today: &str) -> String {
    format!(
        "---\ntitle: Threads\nupdated: {today}\n---\n\n\
         # Threads\n\n\
         Work that is still open, carried across sessions until it is closed.\n\
         `brain_flush` adds and closes items here.\n\n\
         {ACTIVE_HEADING}\n\n{CLOSED_HEADING}\n"
    )
}

pub fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

fn now_hhmm() -> String {
    chrono::Local::now().format("%H:%M").to_string()
}

pub fn daily_path(date: &str) -> PathBuf {
    daily_dir().join(format!("{date}.md"))
}

/// Append to today's daily, creating it with its date heading if needed.
fn append_today(body: &str) -> Result<PathBuf> {
    locked(|| append_today_unlocked(body))
}

fn append_today_unlocked(body: &str) -> Result<PathBuf> {
    use std::io::Write;

    let date = today();
    let path = daily_path(&date);
    std::fs::create_dir_all(daily_dir())?;

    let fresh = !path.exists();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("Cannot open {}", path.display()))?;

    if fresh {
        writeln!(file, "# {date}\n")?;
    }
    write!(file, "{body}")?;
    Ok(path)
}

/// One timestamped line. `kind` is free-form but conventionally one of
/// `note`, `decision`, `task`, `receipt`.
pub fn append_note(kind: &str, text: &str, scope: &Scope) -> Result<PathBuf> {
    let line = text.trim().replace('\n', " ");
    append_today(&format!("- {} [{kind}] {line} {}\n", now_hhmm(), scope.tag()))
}

/// Record a correction as a standing rule. Appended, never rewritten, and
/// skipped when the same rule is already there — an agent told the same thing
/// twice should not produce two rules.
/// Where a new rule goes. `Auto` is the default: the session's branch when it
/// is on one, else its project — so a correction given on a feature branch
/// stays there until someone decides it holds for the whole project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleTarget { Auto, Branch, Project, Global }

pub fn append_rule(rule: &str, reason: Option<&str>, at: &Where, target: RuleTarget, always: bool) -> Result<PathBuf> {
    locked(|| append_rule_unlocked(rule, reason, at, target, always))
}

fn append_rule_unlocked(rule: &str, reason: Option<&str>, at: &Where, target: RuleTarget, always: bool) -> Result<PathBuf> {
    let branch = match target {
        RuleTarget::Auto | RuleTarget::Branch => at.branch.as_deref(),
        _ => None,
    };
    let (path, fresh) = match (target, branch, &at.scope) {
        (RuleTarget::Global, _, _) | (_, None, Scope::Global) => (rules_path(), rules_template(&today())),
        (_, Some(b), _) => {
            std::fs::create_dir_all(at.branch_dir(b))?;
            let base = at.root.as_deref().and_then(|r| scope::fork_point(r, b));
            (at.branch_dir(b).join("rules.md"), branch_rules_template(b, base.as_deref(), &today()))
        }
        (_, None, scope) => {
            std::fs::create_dir_all(scope.dir())?;
            (rules_path_for(scope), rules_template(&today()))
        }
    };
    let mut text = std::fs::read_to_string(&path).unwrap_or(fresh);

    let rule = rule.trim().replace('\n', " ");
    if text.contains(&rule) {
        return Ok(path);
    }
    let label = if always { "rule (always)" } else { "rule" };
    let entry = match reason.map(str::trim).filter(|r| !r.is_empty()) {
        Some(why) => format!("\n- **{label}:** {rule}\n  **why:** {}\n", why.replace('\n', " ")),
        None => format!("\n- **{label}:** {rule}\n"),
    };
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&entry);
    std::fs::write(&path, text).with_context(|| format!("Cannot write {}", path.display()))?;
    Ok(path)
}

// ── threads ────────────────────────────────────────────────────────────────

/// Open new threads and close finished ones.
///
/// Open work survives until it is closed, rather than only until the next
/// session writes a different list — a thread nobody mentioned for three days
/// is exactly the one worth being reminded of.
pub fn update_threads(open: &[String], closed: &[String], scope: &Scope) -> Result<PathBuf> {
    locked(|| update_threads_unlocked(open, closed, scope))
}

fn update_threads_unlocked(open: &[String], closed: &[String], scope: &Scope) -> Result<PathBuf> {
    let path = threads_path_for(scope);
    std::fs::create_dir_all(scope.dir())?;
    let text = std::fs::read_to_string(&path).unwrap_or_else(|_| threads_template(&today()));
    let (mut active, mut done) = split_threads(&text);
    let today = today();

    for item in closed {
        let item = strip_opened(item);
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        // Closing something matches loosely: the agent rarely quotes its own
        // earlier wording exactly.
        let hit = active.iter().position(|a| similar(a, item));
        let line = match hit {
            Some(i) => active.remove(i),
            None => item.to_string(),
        };
        let line = strip_opened(&line);
        if !done.iter().any(|d| similar(d, &line)) {
            done.push(format!("{line} (closed {today})"));
        }
    }

    for item in open {
        // Strip before comparing *and* before stamping, so a thread that came
        // back through the loop is recognised rather than stamped twice.
        let item = strip_opened(item);
        let item = item.trim();
        if item.is_empty() || active.iter().any(|a| similar(a, item)) {
            continue;
        }
        active.push(format!("{item} (opened {today})"));
    }

    let out = format!(
        "---\ntitle: Threads\nupdated: {today}\n---\n\n# Threads\n\n\
         Work that is still open, carried across sessions until it is closed.\n\
         `brain_flush` adds and closes items here.\n\n\
         {ACTIVE_HEADING}\n\n{}\n\n{CLOSED_HEADING}\n\n{}\n",
        render_threads(&active),
        render_threads(&done),
    );
    std::fs::write(&path, out).with_context(|| format!("Cannot write {}", path.display()))?;
    Ok(path)
}

fn render_threads(items: &[String]) -> String {
    if items.is_empty() {
        "—".to_string()
    } else {
        items.iter().map(|i| format!("- {i}")).collect::<Vec<_>>().join("\n")
    }
}

fn split_threads(text: &str) -> (Vec<String>, Vec<String>) {
    let body = |heading: &str| -> Vec<String> {
        last_section_body(text, heading)
            .map(|b| {
                b.lines()
                    .map(|l| l.trim())
                    .filter(|l| l.starts_with("- ") && *l != "- —")
                    .map(|l| l.trim_start_matches("- ").trim().to_string())
                    .collect()
            })
            .unwrap_or_default()
    };
    (body(ACTIVE_HEADING), body(CLOSED_HEADING))
}

/// Drop any `(opened …)` / `(closed …)` stamp, wherever it sits.
///
/// The stamp leaks back in: `session-start` prints threads with it, that lands
/// in the transcript, and `session-end` summarises it straight back — so an
/// incoming item may already carry one, sometimes several, and may have
/// punctuation after it. Anything that keeps a stamp in the text is a thread
/// that will never match its own earlier self again.
fn strip_opened(line: &str) -> String {
    let mut out = line.to_string();
    loop {
        let Some(start) = ["(opened ", "(closed "]
            .iter()
            .filter_map(|marker| out.rfind(marker))
            .max()
        else {
            break;
        };
        let Some(rel_end) = out[start..].find(')') else { break };
        out.replace_range(start..start + rel_end + 1, "");
        out = out.trim().trim_end_matches(['.', ',', ';']).trim().to_string();
    }
    out.trim().to_string()
}

/// Loose match: same text ignoring case, punctuation and the trailing stamp.
fn similar(a: &str, b: &str) -> bool {
    let norm = |s: &str| -> String {
        strip_opened(s)
            .to_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric() || c.is_whitespace())
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let (a, b) = (norm(a), norm(b));
    !a.is_empty() && (a == b || a.contains(&b) || b.contains(&a))
}

/// Open threads recorded in the dailies but not yet in `threads.md`.
///
/// An upgraded vault has months of open work living only in its last session
/// block. Creating an empty `threads.md` beside it would drop all of it, since
/// the loader prefers the standing list once it has anything in it.
pub fn threads_from_dailies() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (_, text) in recent_dailies(RECENT_DAYS) {
        // Only what is visible globally: seeding must not hand one project's
        // threads, or untagged legacy ones, to every session.
        let text = scope::visible_part(&text, &Scope::Global);
        for body in section_bodies(&text, OPEN_THREADS_HEADING) {
            for line in body.lines() {
                let line = line.trim();
                if !line.starts_with("- ") || line == "- —" {
                    continue;
                }
                let item = line.trim_start_matches("- ").trim().to_string();
                if !out.iter().any(|existing| similar(existing, &item)) {
                    out.push(item);
                }
            }
        }
    }
    out
}

/// Active threads of one scope, as the loader wants them.
pub fn active_threads(scope: &Scope) -> Vec<String> {
    std::fs::read_to_string(threads_path_for(scope))
        .map(|t| split_threads(&t).0)
        .unwrap_or_default()
}

/// A session block. The headings are always written — an empty section is a
/// dash, never a missing heading — because `brain_load` reads them back.
pub fn append_flush(summary: &str, decisions: &[String], open_threads: &[String], scope: &Scope) -> Result<PathBuf> {
    let block = format!(
        "\n## Session {} {}\n\n{}\n\n{DECISIONS_HEADING}\n\n{}\n\n{OPEN_THREADS_HEADING}\n\n{}\n",
        now_hhmm(),
        scope.tag(),
        summary.trim(),
        bullets(decisions),
        bullets(open_threads),
    );
    append_today(&block)
}

fn bullets(items: &[String]) -> String {
    let listed: Vec<String> = items
        .iter()
        .map(|i| i.trim())
        .filter(|i| !i.is_empty())
        .map(|i| format!("- {i}"))
        .collect();
    if listed.is_empty() { "—".to_string() } else { listed.join("\n") }
}

// ── The opening package ────────────────────────────────────────────────────

/// The session-opening context: who the agent is, what was left half-done, and
/// what was recently decided.
///
/// The result is **never** larger than `max_tokens`. Sections are added in
/// priority order and the one that does not fit is trimmed, not dropped
/// silently — a truncated section says so.
pub fn load_package(max_tokens: usize, at: &Where) -> Result<String> {
    let scope = &at.scope;
    let persona = std::fs::read_to_string(persona_path()).unwrap_or_default();
    let rules = rules_for(at);
    let pending = pending_branch_rules(at);
    let pending = if pending.is_empty() { String::new() } else { render_pending(&pending) };
    // Only this scope's part of each day: another project's sessions and
    // notes, and untagged ones from before scopes existed, are left out.
    let dailies: Vec<(String, String)> = recent_dailies(RECENT_DAYS)
        .into_iter()
        .map(|(date, text)| (date, scope::visible_part(&text, scope)))
        .collect();

    // Threads first from the standing list; a vault that predates it falls back
    // to the last session's block so nothing is lost on upgrade.
    // Newest first. `update_threads` appends, so the file runs oldest to
    // newest — and when the list outgrows the budget, whatever comes first is
    // what the session sees.
    let mut items: Vec<String> = Vec::new();
    if *scope != Scope::Global {
        items.extend(active_threads(scope).into_iter().rev());
    }
    items.extend(active_threads(&Scope::Global).into_iter().rev());
    let threads = match items {
        items if !items.is_empty() => Some((
            "still open, newest first".to_string(),
            items.iter().map(|i| format!("- {i}")).collect::<Vec<_>>().join("\n"),
        )),
        _ => latest_section(&dailies, OPEN_THREADS_HEADING).map(|(d, b)| (format!("from {d}"), b)),
    };

    Ok(assemble(&persona, &rules, &pending, threads.as_ref(), &recent_decisions(&dailies), max_tokens))
}

/// The pure core of [`load_package`]: everything it needs is passed in, so the
/// budget guarantee can be tested without a vault on disk.
fn assemble(
    persona: &str,
    rules: &str,
    pending: &str,
    threads: Option<&(String, String)>,
    decisions: &[String],
    max_tokens: usize,
) -> String {
    let mut out = String::new();
    let mut spent = 0usize;

    // One token is held back for the trailing newline the result always ends
    // with, so the total stays inside `max_tokens` and not one over it.
    let max_tokens = max_tokens.saturating_sub(1);
    let persona_budget = (max_tokens as f64 * PERSONA_BUDGET_SHARE) as usize;
    {
        let section = fit(persona.trim(), persona_budget.saturating_sub(spent));
        if !section.is_empty() {
            spent += tokens::estimate(&section);
            out.push_str(&section);
            out.push_str("\n\n");
        }
    }

    // Rules come before anything situational: they are how the agent is asked
    // to behave, not background it may skim.
    {
        let body = rules_entries(rules);
        if !body.is_empty() {
            let header = "## Rules\n\n".to_string();
            let budget = ((max_tokens as f64 * RULES_BUDGET_SHARE) as usize)
                .min(max_tokens.saturating_sub(spent + tokens::estimate(&header)));
            let body = fit_entries(&body, budget, "rules");
            if !body.is_empty() {
                spent += tokens::estimate(&header) + tokens::estimate(&body);
                out.push_str(&header);
                out.push_str(&body);
                out.push_str("\n\n");
            }
        }
    }

    // Decisions waiting on the user come before background: a merged branch's
    // rules are otherwise invisible until someone settles them.
    if !pending.is_empty() {
        let header = "## Branch rules awaiting a decision\n\n".to_string();
        let budget = max_tokens.saturating_sub(spent + tokens::estimate(&header)) / 2;
        let body = fit(pending, budget);
        if !body.is_empty() {
            spent += tokens::estimate(&header) + tokens::estimate(&body);
            out.push_str(&header);
            out.push_str(&body);
            out.push_str("\n\n");
        }
    }

    if let Some((source, threads)) = threads {
        let header = format!("## Open threads ({source})\n\n");
        let left = max_tokens.saturating_sub(spent + tokens::estimate(&header));
        // Threads used to take everything left, and a long list pushed recent
        // decisions out of the package entirely. When there are decisions to
        // carry, threads get half; whatever they do not use goes on below.
        let budget = if decisions.is_empty() { left } else { left / 2 };
        let body = fit_items(threads, budget, "older open threads");
        if !body.is_empty() {
            spent += tokens::estimate(&header) + tokens::estimate(&body);
            out.push_str(&header);
            out.push_str(&body);
            out.push_str("\n\n");
        }
    }

    if !decisions.is_empty() {
        let header = "## Recent decisions\n\n".to_string();
        let budget = max_tokens.saturating_sub(spent + tokens::estimate(&header));
        let body = fit_items(&decisions.join("\n"), budget, "older decisions");
        if !body.is_empty() {
            out.push_str(&header);
            out.push_str(&body);
            out.push('\n');
        }
    }

    if out.trim().is_empty() {
        // Say which kind of nothing this is: a fresh brain and a budget too
        // small to hold anything are very different problems.
        let note = if persona.trim().is_empty() && decisions.is_empty() && threads.is_none() {
            "The brain is empty — nothing recorded yet."
        } else {
            "The token budget was too small to include anything from the brain."
        };
        return fit(note, max_tokens);
    }
    out.trim_end().to_string() + "\n"
}

/// Just the rule bullets from `rules.md` — the heading and the how-to prose
/// around them are for a human reading the file, not for the context window.
fn rules_entries(text: &str) -> String {
    let kept: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| l.trim_start().starts_with("- **rule") || l.trim_start().starts_with("**why:**"))
        .collect();
    kept.join("\n")
}

/// Daily files, newest first, at most `count` of them.
fn recent_dailies(count: usize) -> Vec<(String, String)> {
    let Ok(entries) = std::fs::read_dir(daily_dir()) else { return Vec::new() };

    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
        .collect();
    // File names are ISO dates, so lexicographic order is chronological.
    files.sort();
    files.reverse();

    files
        .into_iter()
        .take(count)
        .filter_map(|p| {
            let date = p.file_stem()?.to_string_lossy().to_string();
            let text = std::fs::read_to_string(&p).ok()?;
            Some((date, text))
        })
        .collect()
}

/// The most recent non-empty occurrence of `heading`, with the date it came
/// from. An empty section (the `—` placeholder) is skipped — an agent that
/// closed everything cleanly should not be handed a dash.
fn latest_section(dailies: &[(String, String)], heading: &str) -> Option<(String, String)> {
    for (date, text) in dailies {
        if let Some(body) = last_section_body(text, heading) {
            if !body.trim().is_empty() && body.trim() != "—" {
                return Some((date.clone(), body));
            }
        }
    }
    None
}

/// Bodies of *every* `heading` block in a file. Seeding an upgraded vault has
/// to see all of a day's sessions, not just the last one.
fn section_bodies(text: &str, heading: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = text[from..].find(heading) {
        let start = from + rel + heading.len();
        let rest = &text[start..];
        let end = rest.find("\n#").map(|i| i + 1).unwrap_or(rest.len());
        out.push(rest[..end].trim().to_string());
        from = start + end;
    }
    out
}

/// Body of the *last* `heading` block in a file, up to the next heading.
fn last_section_body(text: &str, heading: &str) -> Option<String> {
    let start = text.rfind(heading)? + heading.len();
    let rest = &text[start..];
    let end = rest
        .find("\n#")
        .map(|i| i + 1)
        .unwrap_or(rest.len());
    Some(rest[..end].trim().to_string())
}

/// Decision lines from the recent dailies, newest first: both `[decision]`
/// notes and the bullets under a flush's `### Decisions`.
fn recent_decisions(dailies: &[(String, String)]) -> Vec<String> {
    let mut out = Vec::new();
    for (date, text) in dailies {
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.contains("[decision]") {
                out.push(format!("- [{date}] {}", strip_bullet(trimmed)));
            }
        }
        if let Some(body) = last_section_body(text, DECISIONS_HEADING) {
            for line in body.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with("- ") && trimmed != "- —" {
                    out.push(format!("- [{date}] {}", strip_bullet(trimmed)));
                }
            }
        }
    }
    out
}

/// Reduce a raw log line to its content: drop the bullet, the `HH:MM` stamp and
/// the `[kind]` marker. The surrounding section already says what these are.
fn strip_bullet(line: &str) -> String {
    let mut rest = scope::untagged(line.trim()).trim_start_matches("- ").trim();

    if let Some((head, tail)) = rest.split_once(' ') {
        let is_time = head.len() == 5
            && head.as_bytes()[2] == b':'
            && head.chars().enumerate().all(|(i, c)| i == 2 || c.is_ascii_digit());
        if is_time {
            rest = tail.trim();
        }
    }
    if let Some(tail) = rest.strip_prefix('[') {
        if let Some((_, after)) = tail.split_once(']') {
            rest = after.trim();
        }
    }
    rest.to_string()
}

/// Trim `text` to `budget` tokens on a line boundary, marking that it was cut.
/// Returns empty when even the marker would not fit.
/// Like [`fit`] for a newest-first list: keeps whole items from the top and
/// says how many were left out, so a cut list does not pass for a complete one.
fn fit_items(text: &str, budget: usize, what: &str) -> String {
    if budget == 0 || tokens::estimate(text) <= budget {
        return fit(text, budget);
    }
    let lines: Vec<&str> = text.lines().collect();
    let mut kept = 0;
    let mut body = String::new();
    for (i, line) in lines.iter().enumerate() {
        let candidate = if body.is_empty() { line.to_string() } else { format!("{body}\n{line}") };
        let note = format!("\n… {} {what} not shown — brain_search finds them", lines.len() - (i + 1));
        if tokens::estimate(&candidate) + tokens::estimate(&note) > budget {
            break;
        }
        body = candidate;
        kept = i + 1;
    }
    if kept == 0 {
        return String::new();
    }
    format!("{body}\n… {} {what} not shown — brain_search finds them", lines.len() - kept)
}

/// Like [`fit_items`] for rules, whose entries span two lines (`rule` and
/// `why`): keeps whole entries, so a rule never loses its reason.
fn fit_entries(text: &str, budget: usize, what: &str) -> String {
    if budget == 0 || tokens::estimate(text) <= budget {
        return fit(text, budget);
    }
    let mut entries: Vec<String> = Vec::new();
    for line in text.lines() {
        match entries.last_mut() {
            Some(last) if !line.trim_start().starts_with("- **rule") => {
                last.push('\n');
                last.push_str(line);
            }
            _ => entries.push(line.to_string()),
        }
    }
    let note = |left: usize| format!("\n… {left} more {what} not shown");
    let mut body = String::new();
    let mut kept = 0;
    for (i, e) in entries.iter().enumerate() {
        let candidate = if body.is_empty() { e.clone() } else { format!("{body}\n{e}") };
        if tokens::estimate(&candidate) + tokens::estimate(&note(entries.len() - i - 1)) > budget {
            break;
        }
        body = candidate;
        kept = i + 1;
    }
    if kept == 0 {
        return String::new();
    }
    format!("{body}{}", note(entries.len() - kept))
}

fn fit(text: &str, budget: usize) -> String {
    if budget == 0 {
        return String::new();
    }
    if tokens::estimate(text) <= budget {
        return text.to_string();
    }

    const MARKER: &str = "\n… (truncated to fit the budget)";
    let marker_cost = tokens::estimate(MARKER);
    if marker_cost >= budget {
        return String::new();
    }
    let room = budget - marker_cost;

    let mut kept = String::new();
    for line in text.lines() {
        let candidate = if kept.is_empty() {
            line.to_string()
        } else {
            format!("{kept}\n{line}")
        };
        if tokens::estimate(&candidate) > room {
            break;
        }
        kept = candidate;
    }
    if kept.is_empty() {
        return String::new();
    }
    format!("{kept}{MARKER}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAILY: &str = "\
# 2026-08-27

- 09:10 [note] warmed up
- 09:30 [decision] markdown stays the source of truth

## Session 11:00

Wrote the paths module.

### Decisions

- alias the collection instead of re-indexing

### Open threads

- migrate needs a --keep flag
- doctor should check the scheduler
";

    #[test]
    fn last_section_body_stops_at_the_next_heading() {
        let body = last_section_body(DAILY, OPEN_THREADS_HEADING).unwrap();
        assert!(body.contains("--keep"));
        assert!(body.contains("scheduler"));
        assert!(!body.contains("Decisions"));

        let body = last_section_body(DAILY, DECISIONS_HEADING).unwrap();
        assert!(body.contains("alias the collection"));
        assert!(!body.contains("Open threads"), "decisions ran into the next section");
    }

    #[test]
    fn decisions_come_from_both_notes_and_flush_bullets() {
        let dailies = vec![("2026-08-27".to_string(), DAILY.to_string())];
        let found = recent_decisions(&dailies);

        assert_eq!(found.len(), 2);
        assert!(found[0].contains("markdown stays the source of truth"));
        assert!(found[1].contains("alias the collection"));
        assert!(found.iter().all(|d| d.contains("[2026-08-27]")));
    }

    #[test]
    fn an_empty_section_is_skipped_not_surfaced() {
        let empty = "# 2026-08-27\n\n### Open threads\n\n—\n";
        let dailies = vec![("2026-08-27".to_string(), empty.to_string())];
        assert!(latest_section(&dailies, OPEN_THREADS_HEADING).is_none());
    }

    #[test]
    fn latest_section_prefers_the_newest_daily() {
        let dailies = vec![
            ("2026-08-27".to_string(), "### Open threads\n\n- newer\n".to_string()),
            ("2026-08-20".to_string(), "### Open threads\n\n- older\n".to_string()),
        ];
        let (date, body) = latest_section(&dailies, OPEN_THREADS_HEADING).unwrap();
        assert_eq!(date, "2026-08-27");
        assert!(body.contains("newer"));
    }

    #[test]
    fn fit_never_exceeds_its_budget() {
        let long = (0..200).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");

        for budget in [0, 1, 5, 20, 100, 400] {
            let out = fit(&long, budget);
            assert!(
                tokens::estimate(&out) <= budget,
                "budget {budget} exceeded: {} tokens",
                tokens::estimate(&out)
            );
        }
        // Something that already fits is returned untouched.
        assert_eq!(fit("short", 100), "short");
        // A trimmed section says so.
        assert!(fit(&long, 100).contains("truncated"));
    }


    #[test]
    fn strip_bullet_reduces_a_log_line_to_its_content() {
        assert_eq!(strip_bullet("- 09:30 [decision] markdown wins"), "markdown wins");
        assert_eq!(strip_bullet("- alias the collection"), "alias the collection");
        // A bare time-looking word that is not a stamp survives.
        assert_eq!(strip_bullet("- 1:2:3 odd"), "1:2:3 odd");
    }

    #[test]
    fn the_load_package_never_exceeds_its_budget() {
        let persona = (0..80).map(|i| format!("persona line {i}")).collect::<Vec<_>>().join("\n");
        let daily = format!(
            "# 2026-08-27\n\n{}\n\n{OPEN_THREADS_HEADING}\n\n{}\n",
            (0..80).map(|i| format!("- 09:0{} [decision] decision number {i}", i % 10)).collect::<Vec<_>>().join("\n"),
            (0..80).map(|i| format!("- open thread {i}")).collect::<Vec<_>>().join("\n"),
        );
        let dailies = vec![("2026-08-27".to_string(), daily)];

        let threads = ("still open".to_string(), (0..80).map(|i| format!("- open thread {i}")).collect::<Vec<_>>().join("\n"));
        let rules = (0..40)
            .map(|i| format!("- **rule:** rule number {i}\n  **why:** because {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let decisions = recent_decisions(&dailies);

        for budget in [1, 10, 50, 200, 1000, 4000] {
            let out = assemble(&persona, &rules, "", Some(&threads), &decisions, budget);
            assert!(
                tokens::estimate(&out) <= budget,
                "budget {budget} exceeded: {} tokens",
                tokens::estimate(&out)
            );
        }
    }

    #[test]
    fn the_load_package_carries_all_three_sections_when_there_is_room() {
        let dailies = vec![("2026-08-27".to_string(), DAILY.to_string())];
        let threads = latest_section(&dailies, OPEN_THREADS_HEADING)
            .map(|(d, b)| (format!("from {d}"), b))
            .unwrap();
        let rules = "- **rule:** answer first, warm up never\n  **why:** Ali says so";
        let out = assemble(
            "# Pilot\n\ndirect, concise",
            rules,
            "",
            Some(&threads),
            &recent_decisions(&dailies),
            4000,
        );

        assert!(out.contains("Pilot"), "persona missing");
        assert!(out.contains("## Rules"), "rules missing");
        assert!(out.contains("answer first"), "rule text missing");
        assert!(out.contains("Open threads (from 2026-08-27)"), "open threads missing");
        assert!(out.contains("Recent decisions"), "decisions missing");
        assert!(out.contains("--keep"), "thread content missing");
        assert!(out.contains("markdown stays the source of truth"), "decision content missing");
        // The raw log noise is gone.
        assert!(!out.contains("[decision]"), "kind marker leaked into the package");
    }

    #[test]
    fn a_long_thread_list_keeps_the_newest_and_leaves_room_for_decisions() {
        // As load_package passes them: newest first.
        let threads = (
            "still open, newest first".to_string(),
            (0..400).rev().map(|i| format!("- thread opened on day {i}")).collect::<Vec<_>>().join("\n"),
        );
        let decisions: Vec<String> = (0..30).map(|i| format!("- [2026-10-0{}] decision {i}", i % 9 + 1)).collect();
        let out = assemble("# Pilot", "", "", Some(&threads), &decisions, 4000);

        assert!(out.contains("thread opened on day 399"), "the newest thread was dropped");
        assert!(!out.contains("thread opened on day 0\n"), "the oldest thread should be the one cut");
        assert!(out.contains("## Recent decisions"), "threads crowded decisions out");
        assert!(out.contains("decision 0"), "first decision missing");
        assert!(out.contains("older open threads not shown"), "the cut is not reported");
        assert!(tokens::estimate(&out) <= 4000);
    }

    #[test]
    fn rules_that_fit_in_the_budget_all_load_and_leave_room_for_the_rest() {
        // ~30 long rules, like xrm24's after triage: about 3k tokens.
        let rules = (0..30)
            .map(|i| format!("- **rule:** rule number {i} {}\n  **why:** because {i} {}", "x ".repeat(30), "y ".repeat(20)))
            .collect::<Vec<_>>()
            .join("\n");
        let threads = ("still open, newest first".to_string(), "- the newest thread".to_string());
        let decisions = vec!["- [2026-10-11] the latest decision".to_string()];
        let out = assemble("# Pilot", &rules, "", Some(&threads), &decisions, 6000);

        assert_eq!(out.matches("- **rule:**").count(), 30, "a rule was dropped");
        assert_eq!(out.matches("**why:**").count(), 30, "a rule lost its reason");
        assert!(out.contains("the newest thread") && out.contains("the latest decision"));
        assert!(tokens::estimate(&out) <= 6000);

        // When they do not fit, whole rules are cut and the cut is counted.
        let out = assemble("# Pilot", &rules, "", Some(&threads), &decisions, 2000);
        let shown = out.matches("- **rule:**").count();
        assert!(shown < 30 && shown > 0);
        assert_eq!(out.matches("**why:**").count(), shown, "a rule was cut from its reason");
        assert!(out.contains(&format!("{} more rules not shown", 30 - shown)), "the cut is not reported");
    }

    #[test]
    fn an_empty_brain_says_so_instead_of_returning_nothing() {
        let out = assemble("", "", "", None, &[], 1000);
        assert!(out.contains("empty"), "{out}");
    }

    #[test]
    fn bullets_render_an_empty_list_as_a_dash() {
        assert_eq!(bullets(&[]), "—");
        assert_eq!(bullets(&["  ".to_string()]), "—");
        assert_eq!(bullets(&["a".to_string(), "b".to_string()]), "- a\n- b");
    }
}

#[cfg(test)]
mod rules_and_threads_tests {
    use super::*;

    #[test]
    fn only_the_rule_bullets_reach_the_context_window() {
        let file = format!(
            "{}\n- **rule:** answer first\n  **why:** no warm-up paragraphs\n- **rule:** read before writing\n",
            rules_template("2026-08-27")
        );
        let entries = rules_entries(&file);

        assert!(entries.contains("answer first"));
        assert!(entries.contains("no warm-up"));
        assert!(entries.contains("read before writing"));
        // The prose that explains the file to a human is not context.
        assert!(!entries.contains("Corrections you were given"));
        assert!(!entries.contains("# Rules"));
        assert!(!entries.contains("title: Rules"));

        assert_eq!(rules_entries(&rules_template("2026-08-27")), "");
    }

    #[test]
    fn threads_split_into_active_and_closed() {
        let text = format!(
            "# Threads\n\n{ACTIVE_HEADING}\n\n- one (opened 2026-08-01)\n- two\n\n{CLOSED_HEADING}\n\n- three (closed 2026-08-02)\n"
        );
        let (active, closed) = split_threads(&text);
        assert_eq!(active, vec!["one (opened 2026-08-01)", "two"]);
        assert_eq!(closed, vec!["three (closed 2026-08-02)"]);

        // The dash placeholder is not a thread.
        let empty = format!("{ACTIVE_HEADING}\n\n—\n\n{CLOSED_HEADING}\n\n—\n");
        assert_eq!(split_threads(&empty), (vec![], vec![]));
    }

    #[test]
    fn similar_matches_loosely_but_not_wildly() {
        assert!(similar("migrate needs a --keep flag", "Migrate needs a --keep flag."));
        assert!(similar("doctor should check the scheduler (opened 2026-08-01)", "doctor should check the scheduler"));
        // A substring is close enough — the agent rarely quotes itself exactly.
        assert!(similar("finish the migration docs", "migration docs"));
        // Unrelated work is not.
        assert!(!similar("write the release notes", "fix the parser"));
        assert!(!similar("", "anything"));
    }

    #[test]
    fn strip_opened_survives_a_stamp_that_came_back_through_the_loop() {
        assert_eq!(strip_opened("a thing (opened 2026-08-01)"), "a thing");
        assert_eq!(strip_opened("a thing"), "a thing");

        // The shape seen live: session-start printed the stamp, the model
        // summarised it back, and it was stamped a second time.
        assert_eq!(
            strip_opened("a thing (opened 2026-08-27). (opened 2026-08-27)"),
            "a thing"
        );
        assert_eq!(strip_opened("a thing (closed 2026-08-01)"), "a thing");
        // Trailing punctuation after a stamp goes with it.
        assert_eq!(strip_opened("a thing (opened 2026-08-01),"), "a thing");
    }

    #[test]
    fn a_thread_that_comes_back_stamped_is_not_added_twice() {
        let stamped = "migrate needs a --keep flag (opened 2026-08-27)";
        let plain = "migrate needs a --keep flag";
        assert!(similar(stamped, plain));
        assert!(similar(plain, stamped));
        // …and doubly stamped, which is what actually appeared.
        assert!(similar("migrate needs a --keep flag (opened 2026-08-27). (opened 2026-08-27)", plain));
    }
}

#[cfg(test)]
mod seeding_tests {
    use super::*;

    #[test]
    fn seeding_sees_every_session_block_not_just_the_last() {
        let day = format!(
            "# 2026-08-27\n\n## Session 10:00\n\nfirst\n\n{OPEN_THREADS_HEADING}\n\n- alpha\n- beta\n\n\
             ## Session 18:00\n\nsecond\n\n{OPEN_THREADS_HEADING}\n\n- gamma\n"
        );
        let bodies = section_bodies(&day, OPEN_THREADS_HEADING);
        assert_eq!(bodies.len(), 2, "only one block was seen");
        assert!(bodies[0].contains("alpha") && bodies[0].contains("beta"));
        assert!(bodies[1].contains("gamma"));
        // …and a block never runs into the next heading.
        assert!(!bodies[0].contains("gamma"));

        // The loader's own fallback still wants the newest block only.
        let latest = last_section_body(&day, OPEN_THREADS_HEADING).unwrap();
        assert!(latest.contains("gamma") && !latest.contains("alpha"));
    }
}
