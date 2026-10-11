//! The task queue: open work, per scope, with ids and a status.
//!
//! It replaces the free-text thread list. Threads were matched by loose text
//! similarity — "kilitli 1" matched "kilitli 10" and a new item was silently
//! dropped — and could only be closed by quoting them. A task has an id
//! (`T-0042`) it is closed by, and a status another session can see:
//!
//! ```markdown
//! - [ ] T-0043 add move_tab_1..9 to config.toml (opened 2026-10-10)
//! - [~] T-0042 test Shift+Alt+1..9 by hand (opened 2026-10-10; taken by pid4711)
//! - [?] T-0031 send v0.1.13 to the AUR (opened 2026-10-10; done? 2026-10-11: pushed in session)
//! - [x] T-0019 reinstall with install.sh (closed 2026-10-09)
//! ```
//!
//! `[?]` is the session-end summariser saying a task looks finished. It is a
//! proposal, never a close: the next session in that project asks first.
//!
//! The file stays markdown — readable and editable by hand, like the rest of
//! the vault. Every write goes through the vault lock.

use anyhow::{Context, Result};
use std::path::PathBuf;

use super::scope::Scope;
use super::vault;

const OPEN_HEADING: &str = "## Open";
const CLOSED_HEADING: &str = "## Closed";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Waiting,
    InProgress,
    /// The summariser thinks it is done; waiting for the user to confirm.
    Proposed,
    Closed,
}

/// A waiting task untouched this long is asked about: still valid?
pub const STALE_DAYS: i64 = 30;

impl Status {
    fn mark(self) -> char {
        match self { Status::Waiting => ' ', Status::InProgress => '~', Status::Proposed => '?', Status::Closed => 'x' }
    }
    fn from_mark(c: char) -> Option<Status> {
        match c { ' ' => Some(Status::Waiting), '~' => Some(Status::InProgress), '?' => Some(Status::Proposed), 'x' | 'X' => Some(Status::Closed), _ => None }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: u32,
    pub status: Status,
    pub text: String,
    /// `opened 2026-10-10`, `opened …; taken by pid4711`, `closed 2026-10-11`.
    pub stamp: String,
}

impl Task {
    pub fn label(&self) -> String { format!("T-{:04}", self.id) }

    fn render(&self) -> String {
        format!("- [{}] {} {} ({})", self.status.mark(), self.label(), self.text, self.stamp)
    }

    fn parse(line: &str) -> Option<Task> {
        let rest = line.trim().strip_prefix("- [")?;
        let mut chars = rest.chars();
        let status = Status::from_mark(chars.next()?)?;
        let rest = chars.as_str().strip_prefix("] T-")?;
        let (num, rest) = rest.split_once(' ')?;
        let id = num.parse().ok()?;
        let rest = rest.trim_end();
        let (text, stamp) = match rest.rfind(" (") {
            Some(i) if rest.ends_with(')') => (&rest[..i], &rest[i + 2..rest.len() - 1]),
            _ => (rest, ""),
        };
        Some(Task { id, status, text: text.trim().to_string(), stamp: stamp.to_string() })
    }
}

pub fn path_for(scope: &Scope) -> PathBuf { scope.dir().join("tasks.md") }

fn template(today: &str) -> String {
    format!(
        "---\ntitle: Tasks\nupdated: {today}\n---\n\n# Tasks\n\n\
         Open work of this scope, carried across sessions until it is closed.\n\
         Close by id: `brain_task` with `action: \"close\"`, or `brain_flush`'s\n\
         `closed_threads`. `[~]` means a session has taken it.\n\n"
    )
}

fn parse_file(text: &str) -> Vec<Task> {
    text.lines().filter_map(Task::parse).collect()
}

fn render_file(tasks: &[Task]) -> String {
    let today = vault::today();
    let open: Vec<String> = tasks.iter().filter(|t| t.status != Status::Closed).map(Task::render).collect();
    let closed: Vec<String> = tasks.iter().filter(|t| t.status == Status::Closed).map(Task::render).collect();
    let list = |v: &[String]| if v.is_empty() { "—".to_string() } else { v.join("\n") };
    format!("{}{OPEN_HEADING}\n\n{}\n\n{CLOSED_HEADING}\n\n{}\n", template(&today), list(&open), list(&closed))
}

/// The tasks of a scope. A scope still on the old `threads.md` is read from
/// it — open threads become waiting tasks, numbered in the order they were
/// opened — and written as `tasks.md` the next time anything changes.
fn load(scope: &Scope) -> Vec<Task> {
    if let Ok(text) = std::fs::read_to_string(path_for(scope)) {
        return parse_file(&text);
    }
    let legacy = std::fs::read_to_string(vault::threads_path_for(scope)).unwrap_or_default();
    from_threads(&legacy)
}

/// Old thread lists as tasks.
fn from_threads(text: &str) -> Vec<Task> {
    let (active, closed) = vault::split_threads(text);
    let mut out = Vec::new();
    for (i, line) in active.iter().enumerate() {
        let (text, stamp) = split_stamp(line);
        out.push(Task { id: i as u32 + 1, status: Status::Waiting, text, stamp: stamp.unwrap_or_else(|| format!("opened {}", vault::today())) });
    }
    let base = out.len() as u32;
    for (i, line) in closed.iter().enumerate() {
        let (text, stamp) = split_stamp(line);
        out.push(Task { id: base + i as u32 + 1, status: Status::Closed, text, stamp: stamp.unwrap_or_default() });
    }
    out
}

fn split_stamp(line: &str) -> (String, Option<String>) {
    let line = line.trim();
    match line.rfind(" (") {
        Some(i) if line.ends_with(')') => (line[..i].trim().to_string(), Some(line[i + 2..line.len() - 1].to_string())),
        _ => (line.to_string(), None),
    }
}

fn save(scope: &Scope, tasks: &[Task]) -> Result<PathBuf> {
    std::fs::create_dir_all(scope.dir())?;
    let path = path_for(scope);
    std::fs::write(&path, render_file(tasks)).with_context(|| format!("Cannot write {}", path.display()))?;
    Ok(path)
}

/// Same task, as far as matching goes: equal after case and punctuation are
/// ignored. Deliberately not "one contains the other" — that is what dropped
/// "kilitli 1" for already having "kilitli 10".
fn same(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.to_lowercase().chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ");
    let (a, b) = (norm(a), norm(b));
    !a.is_empty() && a == b
}

/// `T-0042`, `t-42`, or text starting with one.
fn id_in(text: &str) -> Option<u32> {
    let t = text.trim();
    let rest = t.strip_prefix("T-").or_else(|| t.strip_prefix("t-"))?;
    rest.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().ok()
}

/// What `apply` did, so the caller can tell the agent the ids it now has.
#[derive(Debug, Default)]
pub struct Applied {
    pub opened: Vec<Task>,
    pub closed: Vec<Task>,
    /// Close requests that matched no open task.
    pub unmatched: Vec<String>,
}

/// Open new tasks and close finished ones, as `brain_flush` hands them over.
/// A close request names a task by id, or by its exact text.
pub fn apply(scope: &Scope, open: &[String], close: &[String]) -> Result<(PathBuf, Applied)> {
    vault::locked(|| {
        let mut tasks = load(scope);
        let mut done = Applied::default();
        let today = vault::today();

        for req in close {
            let req = vault::strip_opened(req);
            if req.trim().is_empty() {
                continue;
            }
            let hit = tasks.iter_mut().find(|t| t.status != Status::Closed
                && (id_in(&req) == Some(t.id) || same(&t.text, &req)));
            match hit {
                Some(t) => {
                    t.status = Status::Closed;
                    t.stamp = format!("closed {today}");
                    done.closed.push(t.clone());
                }
                None => done.unmatched.push(req),
            }
        }

        let mut next = tasks.iter().map(|t| t.id).max().unwrap_or(0) + 1;
        for text in open {
            let text = vault::strip_opened(text);
            let text = text.trim();
            if text.is_empty() || tasks.iter().any(|t| t.status != Status::Closed && same(&t.text, text)) {
                continue;
            }
            let task = Task { id: next, status: Status::Waiting, text: text.to_string(), stamp: format!("opened {today}") };
            next += 1;
            done.opened.push(task.clone());
            tasks.push(task);
        }
        Ok((save(scope, &tasks)?, done))
    })
}

/// Change one task's status. `who` names the session taking it.
pub fn set(scope: &Scope, id: u32, status: Status, who: &str) -> Result<Task> {
    vault::locked(|| {
        let mut tasks = load(scope);
        let today = vault::today();
        let task = tasks.iter_mut().find(|t| t.id == id)
            .ok_or_else(|| anyhow::anyhow!("No task T-{id:04} in this project"))?;
        let opened = task.stamp.split(';').next().unwrap_or("").trim().to_string();
        let opened = if opened.starts_with("opened") { opened } else { format!("opened {today}") };
        task.status = status;
        task.stamp = match status {
            Status::Waiting => opened,
            Status::InProgress => format!("{opened}; taken by {who}"),
            Status::Proposed => format!("{opened}; done? {today}"),
            Status::Closed => format!("closed {today}"),
        };
        let out = task.clone();
        save(scope, &tasks)?;
        Ok(out)
    })
}

/// Open tasks of a scope, as the session-opening package lists them: taken
/// ones first, then waiting ones newest first.
pub fn open_lines(scope: &Scope) -> Vec<String> {
    in_load_order(load(scope)).iter().map(|t| {
        let mark = match t.status { Status::InProgress => "[~] ", Status::Proposed => "[?] ", _ => "" };
        format!("{mark}{} {} ({})", t.label(), t.text, t.stamp)
    }).collect()
}

/// Open tasks, taken ones first, then the rest newest by id — not by position:
/// a reopened task moves in the file but is no newer than it was.
fn in_load_order(mut tasks: Vec<Task>) -> Vec<Task> {
    tasks.sort_by_key(|t| std::cmp::Reverse(t.id));
    let (taken, rest): (Vec<Task>, Vec<Task>) = tasks.into_iter()
        .filter(|t| matches!(t.status, Status::Waiting | Status::InProgress))
        .partition(|t| t.status == Status::InProgress);
    taken.into_iter().chain(rest).collect()
}

/// Mark tasks the summariser found finished as proposed, with the reason it
/// gave. Ids that are not open in this scope are ignored — a model naming a
/// task it was not shown proposes nothing.
pub fn propose(scope: &Scope, done: &[(u32, String)]) -> Result<Vec<Task>> {
    if done.is_empty() {
        return Ok(Vec::new());
    }
    vault::locked(|| {
        let mut tasks = load(scope);
        let today = vault::today();
        let mut out = Vec::new();
        for (id, why) in done {
            let Some(t) = tasks.iter_mut().find(|t| t.id == *id && matches!(t.status, Status::Waiting | Status::InProgress)) else { continue };
            let opened = t.stamp.split(';').next().unwrap_or("").trim().to_string();
            // Parentheses would end the stamp early when the line is read back.
            let why: String = why.chars().map(|c| match c { '(' => '[', ')' => ']', c => c }).take(160).collect();
            t.status = Status::Proposed;
            t.stamp = if why.trim().is_empty() { format!("{opened}; done? {today}") } else { format!("{opened}; done? {today}: {}", why.trim()) };
            out.push(t.clone());
        }
        if !out.is_empty() {
            save(scope, &tasks)?;
        }
        Ok(out)
    })
}

/// The open tasks handed to the summariser, so it can say which it finished.
pub fn for_summary(scope: &Scope) -> Vec<String> {
    in_load_order(load(scope)).iter().map(|t| format!("{} {}", t.label(), t.text)).collect()
}

/// What the next session should ask the user about: tasks proposed as done,
/// and waiting ones untouched for `STALE_DAYS`, oldest first.
pub fn awaiting(scope: &Scope) -> (Vec<Task>, Vec<Task>) {
    let tasks = load(scope);
    let proposed = tasks.iter().filter(|t| t.status == Status::Proposed).cloned().collect();
    let today = chrono::Local::now().date_naive();
    let mut stale: Vec<Task> = tasks.into_iter().filter(|t| {
        t.status == Status::Waiting
            && opened_on(&t.stamp).is_some_and(|d| (today - d).num_days() >= STALE_DAYS)
    }).collect();
    stale.sort_by_key(|t| t.id);
    (proposed, stale)
}

fn opened_on(stamp: &str) -> Option<chrono::NaiveDate> {
    let date = stamp.strip_prefix("opened ")?.get(..10)?;
    chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()
}

/// Every task of a scope, for `brain_task list`.
pub fn all(scope: &Scope) -> Vec<Task> { load(scope) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_line_round_trips() {
        let t = Task { id: 42, status: Status::InProgress, text: "test Shift+Alt+1..9 (by hand)".into(), stamp: "opened 2026-10-10; taken by pid1".into() };
        assert_eq!(Task::parse(&t.render()), Some(t.clone()));
        assert_eq!(t.render(), "- [~] T-0042 test Shift+Alt+1..9 (by hand) (opened 2026-10-10; taken by pid1)");
    }

    #[test]
    fn matching_is_exact_not_containment() {
        // The bug that dropped writes in the concurrency test.
        assert!(!same("KILITLI-1", "KILITLI-10"));
        assert!(!same("kilitli2 elma meyvesi", "KILITLI-2"));
        assert!(same("Push the branch.", "push the branch"));
    }

    #[test]
    fn ids_are_read_from_a_close_request() {
        assert_eq!(id_in("T-0042"), Some(42));
        assert_eq!(id_in("t-7 done"), Some(7));
        assert_eq!(id_in("push the branch"), None);
    }

    #[test]
    fn taken_tasks_come_first_and_the_rest_newest_by_id() {
        let mk = |id, status| Task { id, status, text: format!("t{id}"), stamp: "opened x".into() };
        // File order as after closing and reopening 5: it sits last.
        let tasks = vec![mk(2, Status::Waiting), mk(4, Status::InProgress), mk(7, Status::Waiting), mk(5, Status::Waiting), mk(1, Status::Closed)];
        let order: Vec<u32> = in_load_order(tasks).iter().map(|t| t.id).collect();
        assert_eq!(order, vec![4, 7, 5, 2]);
    }

    #[test]
    fn a_proposed_task_round_trips_and_leaves_the_open_list() {
        let t = Task { id: 31, status: Status::Proposed, text: "AUR gönderimi".into(), stamp: "opened 2026-10-10; done? 2026-10-11: pushed [master]".into() };
        assert_eq!(Task::parse(&t.render()), Some(t.clone()));
        let w = Task { id: 30, status: Status::Waiting, text: "x".into(), stamp: "opened 2026-10-10".into() };
        let ids: Vec<u32> = in_load_order(vec![t, w]).iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![30], "a proposed task is asked about, not listed as open work");
    }

    #[test]
    fn the_opening_date_is_read_from_the_stamp() {
        assert_eq!(opened_on("opened 2026-08-27"), chrono::NaiveDate::from_ymd_opt(2026, 8, 27));
        assert_eq!(opened_on("opened 2026-08-27; taken by pid1"), chrono::NaiveDate::from_ymd_opt(2026, 8, 27));
        assert_eq!(opened_on("closed 2026-08-27"), None);
    }

    #[test]
    fn old_threads_become_numbered_tasks() {
        let threads = "## Active\n\n- first (opened 2026-08-27)\n- second (opened 2026-09-01)\n\n## Closed\n\n- old (closed 2026-08-30)\n";
        let tasks = from_threads(threads);
        assert_eq!(tasks.len(), 3);
        assert_eq!((tasks[0].id, tasks[0].text.as_str(), tasks[0].stamp.as_str()), (1, "first", "opened 2026-08-27"));
        assert_eq!((tasks[1].id, tasks[1].status), (2, Status::Waiting));
        assert_eq!((tasks[2].id, tasks[2].status, tasks[2].text.as_str()), (3, Status::Closed, "old"));
        // And the file they are written to reads back the same.
        assert_eq!(parse_file(&render_file(&tasks)), tasks);
    }
}
