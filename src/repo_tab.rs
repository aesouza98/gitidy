use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::thread;

use ratatui::crossterm::event::{KeyCode, KeyEvent};

use crate::app::{Action, Button, Msg, Notice};
use crate::branch::{self, Gh};
use crate::fmt::human_size;
use crate::git;
use crate::github;
use crate::parallel_map;
use crate::repo::{self, Origin, Repo, RepoGh, RepoRef};
use crate::scan;

// workers for GitHub calls
const GH_WORKERS: usize = 8;
// workers for dir sizes
const SIZE_WORKERS: usize = 4;
// error lines shown in the pop-up
const ERROR_LINES: usize = 10;

// sort order of the repo list
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoSort {
    Updated,
    Size,
    Name,
    Status,
}

// active layer of the repo tab
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoMode {
    List,
    Confirm(Button),
    Bulk(Button),
    Error(String),
}

// state of the Repos tab
pub struct RepoTab {
    pub rows: Vec<Repo>,
    pub selected: usize,
    pub sort: RepoSort,
    pub safe_only: bool,
    pub marked: Vec<PathBuf>,
    pub mode: RepoMode,
    pub notice: Option<Notice>,
    pub started: bool,
    pub generation: u64,
    pub scanning: bool,
    pub gh_done: usize,
    pub gh_total: usize,
    pub deleting: Vec<PathBuf>,
    pub delete_total: usize,
    pub delete_ok: usize,
    pub delete_freed: u64,
    pub delete_errors: Vec<String>,
    pub home: Option<PathBuf>,
}

impl RepoSort {
    // next key in the cycle
    pub fn next(self) -> Self {
        match self {
            RepoSort::Updated => RepoSort::Size,
            RepoSort::Size => RepoSort::Name,
            RepoSort::Name => RepoSort::Status,
            RepoSort::Status => RepoSort::Updated,
        }
    }
}

// sort rows, ties by path
pub fn sort_repos(rows: &mut [Repo], key: RepoSort) {
    rows.sort_by(|a, b| {
        let order = match key {
            RepoSort::Updated => a
                .updated
                .is_none()
                .cmp(&b.updated.is_none())
                .then_with(|| a.updated.cmp(&b.updated)),
            RepoSort::Size => a
                .size
                .is_none()
                .cmp(&b.size.is_none())
                .then_with(|| b.size.cmp(&a.size)),
            RepoSort::Name => a.name.cmp(&b.name),
            RepoSort::Status => (!a.safe())
                .cmp(&!b.safe())
                .then_with(|| a.name.cmp(&b.name)),
        };
        order.then_with(|| a.path.cmp(&b.path))
    });
}

// plural word for a count
fn plural(count: usize) -> &'static str {
    if count == 1 { "repo" } else { "repos" }
}

impl RepoTab {
    pub fn new(home: Option<PathBuf>) -> Self {
        RepoTab {
            rows: Vec::new(),
            selected: 0,
            sort: RepoSort::Updated,
            safe_only: false,
            marked: Vec::new(),
            mode: RepoMode::List,
            notice: None,
            started: false,
            generation: 0,
            scanning: false,
            gh_done: 0,
            gh_total: 0,
            deleting: Vec::new(),
            delete_total: 0,
            delete_ok: 0,
            delete_freed: 0,
            delete_errors: Vec::new(),
            home,
        }
    }

    // first open starts the scan
    pub fn switch_in(&mut self) -> Option<Action> {
        if self.started {
            return None;
        }
        self.started = true;
        Some(Action::ScanRepos)
    }

    // new scan generation
    pub fn start_scan(&mut self) -> u64 {
        self.generation += 1;
        self.scanning = true;
        self.gh_done = 0;
        self.gh_total = 0;
        self.generation
    }

    // row indices shown with the filter
    pub fn visible(&self) -> Vec<usize> {
        (0..self.rows.len())
            .filter(|&i| !self.safe_only || self.rows[i].safe())
            .collect()
    }

    // selected visible row
    pub fn selected_row(&self) -> Option<&Repo> {
        let index = *self.visible().get(self.selected)?;
        self.rows.get(index)
    }

    // rows that can be deleted safely
    pub fn safe_rows(&self) -> impl Iterator<Item = &Repo> {
        self.rows.iter().filter(|r| r.safe())
    }

    // true when the row is marked
    fn is_marked(&self, path: &PathBuf) -> bool {
        self.marked.contains(path)
    }

    // key pressed in the repo tab
    pub fn on_key(&mut self, key: KeyEvent) -> Option<Action> {
        match self.mode.clone() {
            RepoMode::Error(_) => {
                self.mode = RepoMode::List;
                None
            }
            RepoMode::Confirm(button) => self.confirm_key(key, button),
            RepoMode::Bulk(button) => self.bulk_key(key, button),
            RepoMode::List => self.list_key(key),
        }
    }

    // keys in the list
    fn list_key(&mut self, key: KeyEvent) -> Option<Action> {
        let len = self.visible().len();
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Some(Action::Quit),
            KeyCode::Char('j') | KeyCode::Down => self.move_by(1, len),
            KeyCode::Char('k') | KeyCode::Up => self.move_by(-1, len),
            KeyCode::PageDown => self.move_by(10, len),
            KeyCode::PageUp => self.move_by(-10, len),
            KeyCode::Char('g') | KeyCode::Home => self.selected = 0,
            KeyCode::Char('G') | KeyCode::End => self.selected = len.saturating_sub(1),
            KeyCode::Char('s') => {
                let keep = self.selected_path();
                self.sort = self.sort.next();
                self.resort(keep);
            }
            KeyCode::Char('a') => {
                let keep = self.selected_path();
                self.safe_only = !self.safe_only;
                self.reselect(keep);
            }
            KeyCode::Char('r') => return Some(Action::ScanRepos),
            KeyCode::Char('f') => return Some(Action::Fetch),
            KeyCode::Char(' ') => {
                if let Some(path) = self.selected_path() {
                    self.toggle_mark(path);
                }
                self.move_by(1, len);
            }
            KeyCode::Enter => self.open_single(),
            KeyCode::Char('D') => self.open_bulk(),
            _ => {}
        }
        None
    }

    // add or remove a mark
    fn toggle_mark(&mut self, path: PathBuf) {
        if self.is_marked(&path) {
            self.marked.retain(|p| p != &path);
        } else {
            self.marked.push(path);
        }
    }

    // open the single pop-up, or explain why not
    fn open_single(&mut self) {
        let Some(row) = self.selected_row() else {
            return;
        };
        if row.worktrees > 0 {
            let text = format!(
                "Has {} linked worktrees. Remove them in the Worktrees tab first.",
                row.worktrees
            );
            self.notice = Some(Notice { text, ok: false });
            return;
        }
        if self.deleting.contains(&row.path) {
            return;
        }
        self.mode = RepoMode::Confirm(Button::Cancel);
    }

    // open the bulk pop-up, or explain why not
    fn open_bulk(&mut self) {
        if self.marked.is_empty() {
            self.notice = Some(Notice {
                text: "No repo marked. Mark with space.".to_string(),
                ok: false,
            });
        } else {
            self.mode = RepoMode::Bulk(Button::Cancel);
        }
    }

    // keys in the single pop-up
    fn confirm_key(&mut self, key: KeyEvent, button: Button) -> Option<Action> {
        let Some(row) = self.selected_row() else {
            self.mode = RepoMode::List;
            return None;
        };
        let safe = row.safe();
        let item = row.repo_ref();
        match key.code {
            KeyCode::Esc | KeyCode::Char('n') => self.mode = RepoMode::List,
            KeyCode::Left
            | KeyCode::Right
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Char('h')
            | KeyCode::Char('l') => {
                let other = match button {
                    Button::Cancel => Button::Delete,
                    Button::Delete => Button::Cancel,
                };
                self.mode = RepoMode::Confirm(other);
            }
            KeyCode::Enter => match button {
                Button::Cancel => self.mode = RepoMode::List,
                Button::Delete if safe => return self.request_delete(vec![item], false),
                Button::Delete => {}
            },
            KeyCode::Char('y') if safe => return self.request_delete(vec![item], false),
            KeyCode::Char('Y') if !safe => return self.request_delete(vec![item], true),
            _ => {}
        }
        None
    }

    // keys in the bulk pop-up
    fn bulk_key(&mut self, key: KeyEvent, button: Button) -> Option<Action> {
        match key.code {
            KeyCode::Esc | KeyCode::Char('n') => self.mode = RepoMode::List,
            KeyCode::Left
            | KeyCode::Right
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Char('h')
            | KeyCode::Char('l') => {
                let other = match button {
                    Button::Cancel => Button::Delete,
                    Button::Delete => Button::Cancel,
                };
                self.mode = RepoMode::Bulk(other);
            }
            KeyCode::Enter => match button {
                Button::Cancel => self.mode = RepoMode::List,
                Button::Delete => return self.request_bulk(),
            },
            KeyCode::Char('A') => return self.request_bulk(),
            _ => {}
        }
        None
    }

    // delete the marked rows that are safe, never forced
    fn request_bulk(&mut self) -> Option<Action> {
        let items: Vec<RepoRef> = self
            .rows
            .iter()
            .filter(|r| self.is_marked(&r.path) && r.safe() && !self.deleting.contains(&r.path))
            .map(Repo::repo_ref)
            .collect();
        if items.is_empty() {
            self.mode = RepoMode::List;
            self.notice = Some(Notice {
                text: "No marked repo is safe to delete.".to_string(),
                ok: false,
            });
            return None;
        }
        self.request_delete(items, false)
    }

    // close pop-up and mark rows as deleting
    fn request_delete(&mut self, items: Vec<RepoRef>, force: bool) -> Option<Action> {
        self.mode = RepoMode::List;
        let items: Vec<RepoRef> = items
            .into_iter()
            .filter(|i| !self.deleting.contains(&i.path))
            .collect();
        if items.is_empty() {
            return None;
        }
        for item in &items {
            self.deleting.push(item.path.clone());
        }
        self.delete_total += items.len();
        Some(Action::DeleteRepos { items, force })
    }

    // apply a background result
    pub fn on_message(&mut self, msg: Msg) -> Option<Action> {
        match msg {
            Msg::ReposScanned {
                generation,
                mut rows,
            } => {
                if generation != self.generation {
                    return None;
                }
                let keep = self.selected_path();
                for row in &mut rows {
                    row.size = self
                        .rows
                        .iter()
                        .find(|r| r.path == row.path)
                        .and_then(|old| old.size);
                }
                self.rows = rows;
                self.scanning = false;
                self.gh_total = self
                    .rows
                    .iter()
                    .filter(|r| matches!(r.origin, Origin::GitHub { .. }))
                    .count();
                self.gh_done = 0;
                self.marked
                    .retain(|p| self.rows.iter().any(|r| &r.path == p));
                self.resort(keep);
            }
            Msg::RepoGitHub {
                generation,
                repo,
                meta,
                results,
            } => {
                if generation != self.generation {
                    return None;
                }
                let keep = self.selected_path();
                apply_github(&mut self.rows, &repo, meta, &results);
                self.gh_done += 1;
                self.resort(keep);
            }
            Msg::RepoSize {
                generation,
                path,
                bytes,
            } => {
                if generation != self.generation {
                    return None;
                }
                let keep = self.selected_path();
                if let Some(row) = self.rows.iter_mut().find(|r| r.path == path) {
                    row.size = Some(bytes);
                }
                self.resort(keep);
            }
            Msg::RepoDeleted { path, result } => {
                self.deleting.retain(|p| p != &path);
                match result {
                    Ok(()) => {
                        let keep = self.selected_path();
                        if let Some(i) = self.rows.iter().position(|r| r.path == path) {
                            let row = self.rows.remove(i);
                            self.delete_freed += row.size.unwrap_or(0);
                        }
                        self.marked.retain(|p| p != &path);
                        self.delete_ok += 1;
                        self.resort(keep);
                    }
                    Err(err) => {
                        let name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| path.display().to_string());
                        self.delete_errors.push(format!("{name}: {err}"));
                    }
                }
                if self.deleting.is_empty() {
                    self.finish_delete();
                }
            }
            _ => {}
        }
        None
    }

    // notice and one error pop-up after deletes
    fn finish_delete(&mut self) {
        let ok = self.delete_ok;
        let failed = self.delete_errors.len();
        let freed = human_size(self.delete_freed);
        let mut text = format!("Deleted {ok} {} ({freed} freed)", plural(ok));
        if failed > 0 {
            text.push_str(&format!(", {failed} failed"));
            let mut lines: Vec<String> = self
                .delete_errors
                .iter()
                .take(ERROR_LINES)
                .cloned()
                .collect();
            if failed > ERROR_LINES {
                lines.push(format!("...and {} more", failed - ERROR_LINES));
            }
            self.mode = RepoMode::Error(lines.join("\n"));
        }
        self.notice = Some(Notice {
            text,
            ok: failed == 0,
        });
        self.delete_total = 0;
        self.delete_ok = 0;
        self.delete_freed = 0;
        self.delete_errors.clear();
    }

    // busy text, None when idle
    pub fn busy_text(&self) -> Option<String> {
        if self.scanning {
            return Some("Scanning repos...".to_string());
        }
        if !self.deleting.is_empty() {
            let done = self.delete_total - self.deleting.len();
            return Some(format!("Deleting {done}/{} repos...", self.delete_total));
        }
        if self.gh_done < self.gh_total {
            return Some(format!(
                "GitHub {}/{} repos...",
                self.gh_done, self.gh_total
            ));
        }
        None
    }

    // move selection, clamped
    fn move_by(&mut self, delta: isize, len: usize) {
        if len == 0 {
            self.selected = 0;
            return;
        }
        let last = (len - 1) as isize;
        self.selected = (self.selected as isize + delta).clamp(0, last) as usize;
    }

    // path of the selected visible row
    fn selected_path(&self) -> Option<PathBuf> {
        self.selected_row().map(|r| r.path.clone())
    }

    // sort rows and keep the selection
    fn resort(&mut self, keep: Option<PathBuf>) {
        sort_repos(&mut self.rows, self.sort);
        self.reselect(keep);
    }

    // select the path, else clamp
    fn reselect(&mut self, keep: Option<PathBuf>) {
        let visible = self.visible();
        let last = visible.len().saturating_sub(1);
        self.selected = keep
            .and_then(|path| visible.iter().position(|&i| self.rows[i].path == path))
            .unwrap_or(self.selected.min(last));
    }
}

// local scan, then GitHub facts and sizes
pub fn spawn_repo_scan(
    tx: Sender<Msg>,
    generation: u64,
    roots: Vec<PathBuf>,
    depth: usize,
    github: bool,
) {
    thread::spawn(move || {
        let paths = scan::discover(&roots, depth);
        let rows = repo::load_repos(&paths);
        let _ = tx.send(Msg::ReposScanned {
            generation,
            rows: rows.clone(),
        });
        let jobs: Vec<Repo> = rows
            .into_iter()
            .filter(|r| matches!(r.origin, Origin::GitHub { .. }))
            .collect();
        thread::scope(|s| {
            let gh_tx = tx.clone();
            s.spawn(move || {
                parallel_map(jobs, GH_WORKERS, |repo| {
                    if let Some(msg) = github_msg(generation, &repo, github) {
                        let _ = gh_tx.send(msg);
                    }
                });
            });
            let size_tx = tx.clone();
            s.spawn(move || {
                parallel_map(paths, SIZE_WORKERS, |path| {
                    let bytes = git::dir_size(&path);
                    let _ = size_tx.send(Msg::RepoSize {
                        generation,
                        path,
                        bytes,
                    });
                });
            });
        });
    });
}

// GitHub message of one repo, None when it has no GitHub origin
pub fn github_msg(generation: u64, repo: &Repo, github: bool) -> Option<Msg> {
    let Origin::GitHub { owner, name, .. } = &repo.origin else {
        return None;
    };
    let meta = if github {
        github::repo_meta(owner, name)
    } else {
        RepoGh::Unavailable
    };
    let mut results: Vec<(String, Gh)> = match meta {
        RepoGh::Known { .. } => github::enrich_repo(&repo.path, &repo.branches),
        _ => repo
            .branches
            .iter()
            .map(|b| (b.name.clone(), Gh::Unavailable))
            .collect(),
    };
    if matches!(meta, RepoGh::Known { .. }) {
        prove_elsewhere(repo, &meta, &mut results);
    }
    Some(Msg::RepoGitHub {
        generation,
        repo: repo.path.clone(),
        meta,
        results,
    })
}

// delete repos one after the other
pub fn spawn_repo_delete(
    tx: Sender<Msg>,
    items: Vec<RepoRef>,
    force: bool,
    home: Option<PathBuf>,
    log: Option<PathBuf>,
) {
    thread::spawn(move || {
        for item in items {
            let path = item.path.clone();
            let result = repo::delete_repo(&item, force, home.as_deref(), log.as_deref());
            let _ = tx.send(Msg::RepoDeleted { path, result });
        }
    });
}

// set the GitHub facts of one repo and its branches
pub fn apply_github(rows: &mut [Repo], repo: &Path, meta: RepoGh, results: &[(String, Gh)]) {
    let Some(row) = rows.iter_mut().find(|r| r.path == repo) else {
        return;
    };
    row.gh = meta;
    for (name, gh) in results {
        if let Some(branch) = row.branches.iter_mut().find(|b| &b.name == name) {
            branch::set_gh(branch, gh.clone());
        }
    }
}

// GitHub facts of every GitHub repo, in a pool
pub fn enrich_repos(rows: &mut [Repo], github: bool) {
    let jobs: Vec<Repo> = rows
        .iter()
        .filter(|r| matches!(r.origin, Origin::GitHub { .. }))
        .cloned()
        .collect();
    let found = parallel_map(jobs, GH_WORKERS, |repo| github_msg(0, &repo, github));
    for msg in found.into_iter().flatten() {
        if let Msg::RepoGitHub {
            repo,
            meta,
            results,
            ..
        } = msg
        {
            apply_github(rows, &repo, meta, &results);
        }
    }
}

// mark branches whose tip is on another GitHub branch
fn prove_elsewhere(repo: &Repo, meta: &RepoGh, results: &mut [(String, Gh)]) {
    let Origin::GitHub { owner, name, .. } = &repo.origin else {
        return;
    };
    let mut rows = vec![repo.clone()];
    apply_github(&mut rows, &repo.path, meta.clone(), results);
    let open: Vec<(String, String)> = rows[0]
        .problem_branches()
        .iter()
        .filter(|b| matches!(b.gh, Gh::Known(_)) && b.local.unpushed == 0)
        .map(|b| (b.name.clone(), b.tip.clone()))
        .collect();
    if open.is_empty() {
        return;
    }
    let proven = github::verify_elsewhere(&repo.path, owner, name, &open);
    for (branch, gh) in results.iter_mut() {
        if !proven.contains(&*branch) {
            continue;
        }
        if let Gh::Known(facts) = gh {
            facts.other_branch_has_tip = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use ratatui::crossterm::event::KeyModifiers;

    use super::*;
    use crate::repo::Origin;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    // GitHub repo, clean when safe, dirty otherwise
    fn repo(name: &str, safe: bool) -> Repo {
        Repo {
            path: PathBuf::from(format!("/c/Git/{name}")),
            name: name.to_string(),
            origin: Origin::GitHub {
                owner: "o".to_string(),
                name: name.to_string(),
                url: format!("git@github.com:o/{name}.git"),
            },
            head: Some("main".to_string()),
            head_sha: "abc1234".to_string(),
            head_time: None,
            updated: Some(SystemTime::now()),
            size: Some(1024),
            dirty: usize::from(!safe),
            ignored: Vec::new(),
            stashes: 0,
            worktrees: 0,
            detached_unpushed: 0,
            branches: Vec::new(),
            gh: RepoGh::Known { archived: false },
            scan_failed: false,
        }
    }

    // repo tab with rows and started
    fn tab_with(rows: Vec<Repo>) -> RepoTab {
        let mut tab = RepoTab::new(None);
        tab.rows = rows;
        tab.started = true;
        tab
    }

    // path of a sample repo
    fn path(name: &str) -> PathBuf {
        PathBuf::from(format!("/c/Git/{name}"))
    }

    #[test]
    fn updated_sort_is_oldest_first_with_unknown_last() {
        let now = SystemTime::now();
        let mut old = repo("old", true);
        old.updated = Some(now - Duration::from_secs(100));
        let mut new = repo("new", true);
        new.updated = Some(now);
        let mut none = repo("none", true);
        none.updated = None;
        let mut rows = vec![none, new, old];
        sort_repos(&mut rows, RepoSort::Updated);
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["old", "new", "none"]);
    }

    #[test]
    fn size_sort_is_largest_first_with_unknown_last() {
        let mut small = repo("small", true);
        small.size = Some(1);
        let mut big = repo("big", true);
        big.size = Some(5);
        let mut unknown = repo("unknown", true);
        unknown.size = None;
        let mut rows = vec![small, unknown, big];
        sort_repos(&mut rows, RepoSort::Size);
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["big", "small", "unknown"]);
    }

    #[test]
    fn status_sort_puts_safe_first() {
        let mut rows = vec![repo("a", false), repo("b", true)];
        sort_repos(&mut rows, RepoSort::Status);
        assert_eq!(rows[0].name, "b");
    }

    #[test]
    fn enter_on_row_with_worktrees_sets_notice() {
        let mut r = repo("w", true);
        r.worktrees = 2;
        let mut tab = tab_with(vec![r]);
        tab.on_key(key(KeyCode::Enter));
        assert_eq!(tab.mode, RepoMode::List);
        let text = tab.notice.as_ref().map(|n| n.text.as_str()).unwrap_or("");
        assert!(text.starts_with("Has 2 linked worktrees"), "{text}");
    }

    #[test]
    fn single_delete_safe_row_uses_y_only() {
        let mut tab = tab_with(vec![repo("safe", true)]);
        tab.on_key(key(KeyCode::Enter));
        assert_eq!(tab.mode, RepoMode::Confirm(Button::Cancel));
        assert_eq!(tab.on_key(key(KeyCode::Char('Y'))), None);
        let item = tab.rows[0].repo_ref();
        let action = tab.on_key(key(KeyCode::Char('y')));
        assert_eq!(
            action,
            Some(Action::DeleteRepos {
                items: vec![item],
                force: false
            })
        );
    }

    #[test]
    fn single_delete_unsafe_row_uses_capital_y_only() {
        let mut tab = tab_with(vec![repo("dirty", false)]);
        tab.on_key(key(KeyCode::Enter));
        assert_eq!(tab.on_key(key(KeyCode::Char('y'))), None);
        let item = tab.rows[0].repo_ref();
        let action = tab.on_key(key(KeyCode::Char('Y')));
        assert_eq!(
            action,
            Some(Action::DeleteRepos {
                items: vec![item],
                force: true
            })
        );
    }

    #[test]
    fn enter_on_focused_delete_does_not_force() {
        let mut tab = tab_with(vec![repo("dirty", false)]);
        tab.on_key(key(KeyCode::Enter));
        tab.on_key(key(KeyCode::Tab));
        assert_eq!(tab.mode, RepoMode::Confirm(Button::Delete));
        assert_eq!(tab.on_key(key(KeyCode::Enter)), None);
        assert_eq!(tab.mode, RepoMode::Confirm(Button::Delete));
    }

    #[test]
    fn space_marks_and_moves_down() {
        let mut tab = tab_with(vec![repo("a", true), repo("b", true)]);
        tab.on_key(key(KeyCode::Char(' ')));
        assert_eq!(tab.marked, vec![path("a")]);
        assert_eq!(tab.selected, 1);
        tab.selected = 0;
        tab.on_key(key(KeyCode::Char(' ')));
        assert!(tab.marked.is_empty());
    }

    #[test]
    fn bulk_without_marks_sets_notice() {
        let mut tab = tab_with(vec![repo("a", true)]);
        assert_eq!(tab.on_key(key(KeyCode::Char('D'))), None);
        assert_eq!(tab.mode, RepoMode::List);
        let text = tab.notice.as_ref().map(|n| n.text.as_str()).unwrap_or("");
        assert_eq!(text, "No repo marked. Mark with space.");
    }

    #[test]
    fn bulk_deletes_only_safe_marked_rows() {
        let mut tab = tab_with(vec![repo("safe", true), repo("dirty", false)]);
        tab.marked = vec![path("safe"), path("dirty")];
        tab.on_key(key(KeyCode::Char('D')));
        assert_eq!(tab.mode, RepoMode::Bulk(Button::Cancel));
        let item = tab.rows[0].repo_ref();
        let action = tab.on_key(key(KeyCode::Char('A')));
        assert_eq!(
            action,
            Some(Action::DeleteRepos {
                items: vec![item],
                force: false
            })
        );
    }

    #[test]
    fn bulk_with_only_unsafe_marks_refuses() {
        let mut tab = tab_with(vec![repo("dirty", false)]);
        tab.marked = vec![path("dirty")];
        tab.on_key(key(KeyCode::Char('D')));
        assert_eq!(tab.on_key(key(KeyCode::Char('A'))), None);
        assert_eq!(tab.mode, RepoMode::List);
        let text = tab.notice.as_ref().map(|n| n.text.as_str()).unwrap_or("");
        assert_eq!(text, "No marked repo is safe to delete.");
    }

    #[test]
    fn deleted_ok_removes_row_and_mark() {
        let mut tab = tab_with(vec![repo("a", true), repo("b", true)]);
        tab.marked = vec![path("a")];
        tab.deleting = vec![path("a")];
        tab.delete_total = 1;
        tab.on_message(Msg::RepoDeleted {
            path: path("a"),
            result: Ok(()),
        });
        assert_eq!(tab.rows.len(), 1);
        assert!(tab.marked.is_empty());
        let text = tab.notice.as_ref().map(|n| n.text.as_str()).unwrap_or("");
        assert!(text.starts_with("Deleted 1 repo"), "{text}");
    }

    #[test]
    fn deleted_err_opens_error_popup() {
        let mut tab = tab_with(vec![repo("a", true)]);
        tab.deleting = vec![path("a")];
        tab.delete_total = 1;
        tab.on_message(Msg::RepoDeleted {
            path: path("a"),
            result: Err("boom".to_string()),
        });
        match &tab.mode {
            RepoMode::Error(text) => assert!(text.contains("a: boom"), "{text}"),
            other => panic!("not an error: {other:?}"),
        }
    }
}
