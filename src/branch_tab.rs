use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::thread;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::app::{Action, Button, Msg, Notice};
use crate::branch::{self, Branch, BranchRef, BranchState, Gh, apply_gh};
use crate::github;
use crate::parallel_map;
use crate::scan;

// workers for GitHub calls
const GH_WORKERS: usize = 8;
// workers for deletes
const DELETE_WORKERS: usize = 16;
// workers for gc
const GC_WORKERS: usize = 2;
// error lines shown in the pop-up
const ERROR_LINES: usize = 10;

// selection identity of a row
pub type Key = (PathBuf, String);

// sort order of the branch list
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchSort {
    RepoName,
    Status,
    Updated,
    Name,
}

// bulk pop-up button
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkButton {
    Cancel,
    Merged,
    All,
}

// active layer of the branch tab
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchMode {
    List,
    Confirm(Button),
    Bulk(BulkButton),
    Error(String),
}

// state of the Branches tab
pub struct BranchTab {
    pub rows: Vec<Branch>,
    pub selected: usize,
    pub sort: BranchSort,
    pub safe_only: bool,
    pub mode: BranchMode,
    pub notice: Option<Notice>,
    pub started: bool,
    pub generation: u64,
    pub scanning: bool,
    pub gh_done: usize,
    pub gh_total: usize,
    pub deleting: Vec<Key>,
    pub delete_total: usize,
    pub delete_ok: usize,
    pub delete_errors: Vec<String>,
    pub gc_candidates: Vec<PathBuf>,
    pub gc_total: usize,
    pub gc_done: usize,
    pub gc_failed: usize,
    pub summary: Option<(usize, usize)>,
    pub home: Option<PathBuf>,
}

impl BranchSort {
    // next key in the cycle
    pub fn next(self) -> Self {
        match self {
            BranchSort::RepoName => BranchSort::Status,
            BranchSort::Status => BranchSort::Updated,
            BranchSort::Updated => BranchSort::Name,
            BranchSort::Name => BranchSort::RepoName,
        }
    }
}

impl BulkButton {
    // next button in the row
    fn next(self) -> Self {
        match self {
            BulkButton::Cancel => BulkButton::Merged,
            BulkButton::Merged => BulkButton::All,
            BulkButton::All => BulkButton::Cancel,
        }
    }
}

// order of states, safe rows first
fn rank(state: BranchState) -> u8 {
    match state {
        BranchState::Merged => 0,
        BranchState::Squashed => 1,
        BranchState::PrMerged => 2,
        BranchState::Pushed => 3,
        BranchState::Unpushed => 4,
        BranchState::RemoteGone => 5,
        BranchState::LocalOnly => 6,
    }
}

// sort rows, ties by repo path
pub fn sort_branches(rows: &mut [Branch], key: BranchSort) {
    rows.sort_by(|a, b| {
        let order = match key {
            BranchSort::RepoName => a
                .repo_name
                .cmp(&b.repo_name)
                .then_with(|| a.name.cmp(&b.name)),
            BranchSort::Status => (!a.safe())
                .cmp(&!b.safe())
                .then_with(|| rank(a.state).cmp(&rank(b.state)))
                .then_with(|| a.repo_name.cmp(&b.repo_name))
                .then_with(|| a.name.cmp(&b.name)),
            BranchSort::Updated => b.updated.cmp(&a.updated).then_with(|| a.name.cmp(&b.name)),
            BranchSort::Name => a
                .name
                .cmp(&b.name)
                .then_with(|| a.repo_name.cmp(&b.repo_name)),
        };
        order.then_with(|| a.repo_path.cmp(&b.repo_path))
    });
}

// selection key of a row
fn key_of(branch: &Branch) -> Key {
    (branch.repo_path.clone(), branch.name.clone())
}

// base label, repo name of a path
fn repo_label(repo: &Path) -> String {
    repo.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

// plural word for a count
fn plural(count: usize) -> &'static str {
    if count == 1 { "branch" } else { "branches" }
}

impl BranchTab {
    pub fn new(home: Option<PathBuf>) -> Self {
        BranchTab {
            rows: Vec::new(),
            selected: 0,
            sort: BranchSort::RepoName,
            safe_only: false,
            mode: BranchMode::List,
            notice: None,
            started: false,
            generation: 0,
            scanning: false,
            gh_done: 0,
            gh_total: 0,
            deleting: Vec::new(),
            delete_total: 0,
            delete_ok: 0,
            delete_errors: Vec::new(),
            gc_candidates: Vec::new(),
            gc_total: 0,
            gc_done: 0,
            gc_failed: 0,
            summary: None,
            home,
        }
    }

    // first open starts the scan
    pub fn switch_in(&mut self) -> Option<Action> {
        if self.started {
            return None;
        }
        self.started = true;
        Some(Action::ScanBranches)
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
    pub fn selected_row(&self) -> Option<&Branch> {
        let index = *self.visible().get(self.selected)?;
        self.rows.get(index)
    }

    // rows that can be deleted safely
    pub fn safe_rows(&self) -> impl Iterator<Item = &Branch> {
        self.rows.iter().filter(|b| b.safe())
    }

    // refs of safe rows, merged group only when asked
    fn bulk_items(&self, merged_only: bool) -> Vec<BranchRef> {
        self.safe_rows()
            .filter(|b| !merged_only || b.merged_group())
            .map(Branch::branch_ref)
            .collect()
    }

    // key pressed in the branch tab
    pub fn on_key(&mut self, key: KeyEvent) -> Option<Action> {
        match self.mode.clone() {
            BranchMode::Error(_) => {
                self.mode = BranchMode::List;
                None
            }
            BranchMode::Confirm(button) => self.confirm_key(key, button),
            BranchMode::Bulk(button) => self.bulk_key(key, button),
            BranchMode::List => self.list_key(key),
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
                let keep = self.selected_key();
                self.sort = self.sort.next();
                self.resort(keep);
            }
            KeyCode::Char('a') => {
                let keep = self.selected_key();
                self.safe_only = !self.safe_only;
                self.reselect(keep);
            }
            KeyCode::Char('r') => return Some(Action::ScanBranches),
            KeyCode::Char('f') => return Some(Action::Fetch),
            KeyCode::Enter => self.open_single(),
            KeyCode::Char('D') => {
                if self.safe_rows().next().is_none() {
                    self.notice = Some(Notice {
                        text: "No safe branch to delete.".to_string(),
                        ok: false,
                    });
                } else {
                    self.mode = BranchMode::Bulk(BulkButton::Cancel);
                }
            }
            _ => {}
        }
        None
    }

    // open the single pop-up, or explain why not
    fn open_single(&mut self) {
        let Some(row) = self.selected_row() else {
            return;
        };
        if let Some(path) = row.checked_out.clone() {
            let text = if path != row.repo_path {
                format!(
                    "Checked out at {}. Remove the worktree first.",
                    path.display()
                )
            } else if row.base.is_none() {
                "No default branch to switch to.".to_string()
            } else if row.checkout_dirty {
                "The checkout has uncommitted changes. Commit or stash first.".to_string()
            } else {
                String::new()
            };
            if !text.is_empty() {
                self.notice = Some(Notice { text, ok: false });
                return;
            }
        }
        if self.deleting.contains(&key_of(row)) {
            return;
        }
        self.mode = BranchMode::Confirm(Button::Cancel);
    }

    // keys in the single pop-up
    fn confirm_key(&mut self, key: KeyEvent, button: Button) -> Option<Action> {
        let Some(row) = self.selected_row() else {
            self.mode = BranchMode::List;
            return None;
        };
        let safe = row.safe();
        let item = row.branch_ref();
        match key.code {
            KeyCode::Esc | KeyCode::Char('n') => self.mode = BranchMode::List,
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
                self.mode = BranchMode::Confirm(other);
            }
            KeyCode::Enter => match button {
                Button::Cancel => self.mode = BranchMode::List,
                Button::Delete => return self.request_delete(vec![item]),
            },
            KeyCode::Char('y') if safe => return self.request_delete(vec![item]),
            KeyCode::Char('Y') if !safe => return self.request_delete(vec![item]),
            _ => {}
        }
        None
    }

    // keys in the bulk pop-up
    fn bulk_key(&mut self, key: KeyEvent, button: BulkButton) -> Option<Action> {
        match key.code {
            KeyCode::Esc | KeyCode::Char('n') => self.mode = BranchMode::List,
            KeyCode::Left
            | KeyCode::Right
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Char('h')
            | KeyCode::Char('l') => self.mode = BranchMode::Bulk(button.next()),
            KeyCode::Enter => match button {
                BulkButton::Cancel => self.mode = BranchMode::List,
                BulkButton::Merged => return self.request_bulk(true),
                BulkButton::All => return self.request_bulk(false),
            },
            KeyCode::Char('M') => return self.request_bulk(true),
            KeyCode::Char('A') => return self.request_bulk(false),
            _ => {}
        }
        None
    }

    // bulk delete of the merged group or all safe rows
    fn request_bulk(&mut self, merged_only: bool) -> Option<Action> {
        let items = self.bulk_items(merged_only);
        if items.is_empty() {
            self.mode = BranchMode::List;
            self.notice = Some(Notice {
                text: "No safe branch to delete.".to_string(),
                ok: false,
            });
            return None;
        }
        self.request_delete(items)
    }

    // close pop-up and mark rows as deleting
    fn request_delete(&mut self, items: Vec<BranchRef>) -> Option<Action> {
        self.mode = BranchMode::List;
        let items: Vec<BranchRef> = items
            .into_iter()
            .filter(|i| !self.deleting.contains(&(i.repo.clone(), i.name.clone())))
            .collect();
        if items.is_empty() {
            return None;
        }
        for item in &items {
            self.deleting.push((item.repo.clone(), item.name.clone()));
        }
        self.delete_total += items.len();
        Some(Action::DeleteBranches { items })
    }

    // apply a background result
    pub fn on_message(&mut self, msg: Msg) -> Option<Action> {
        match msg {
            Msg::BranchesScanned {
                generation,
                rows,
                repo_count,
            } => {
                if generation != self.generation {
                    return None;
                }
                let keep = self.selected_key();
                self.rows = rows;
                self.scanning = false;
                self.gh_total = repo_count;
                self.resort(keep);
            }
            Msg::GitHub {
                generation,
                repo,
                results,
            } => {
                if generation != self.generation {
                    return None;
                }
                let keep = self.selected_key();
                apply_gh(&mut self.rows, &repo, &results);
                self.gh_done += 1;
                self.resort(keep);
            }
            Msg::BranchDeleted { repo, name, result } => {
                let keep = self.selected_key();
                self.deleting.retain(|d| d != &(repo.clone(), name.clone()));
                match result {
                    Ok(()) => {
                        self.delete_ok += 1;
                        if !self.gc_candidates.contains(&repo) {
                            self.gc_candidates.push(repo.clone());
                        }
                        self.rows
                            .retain(|b| !(b.repo_path == repo && b.name == name));
                    }
                    Err(err) => self
                        .delete_errors
                        .push(format!("{}/{name}: {err}", repo_label(&repo))),
                }
                self.resort(keep);
                if self.deleting.is_empty() {
                    return self.finish_delete();
                }
            }
            Msg::GcDone { result, .. } => {
                self.gc_done += 1;
                if result.is_err() {
                    self.gc_failed += 1;
                }
                if self.gc_done >= self.gc_total {
                    self.compose_notice();
                }
            }
            _ => {}
        }
        None
    }

    // gc of the repos with a delete, then the notice
    fn finish_delete(&mut self) -> Option<Action> {
        let mut repos = std::mem::take(&mut self.gc_candidates);
        repos.sort();
        let ok = self.delete_ok;
        let failed = self.delete_errors.len();
        if failed > 0 {
            let mut lines: Vec<String> = self
                .delete_errors
                .iter()
                .take(ERROR_LINES)
                .cloned()
                .collect();
            if failed > ERROR_LINES {
                lines.push(format!("...and {} more", failed - ERROR_LINES));
            }
            self.mode = BranchMode::Error(lines.join("\n"));
        }
        self.delete_total = 0;
        self.delete_ok = 0;
        self.summary = Some((ok, failed));
        if repos.is_empty() {
            self.compose_notice();
            return None;
        }
        self.gc_total += repos.len();
        Some(Action::Gc { repos })
    }

    // notice after deletes and gc
    fn compose_notice(&mut self) {
        let (ok, failed) = self.summary.take().unwrap_or((0, 0));
        let mut text = format!("Deleted {ok} {}", plural(ok));
        if failed > 0 {
            text.push_str(&format!(", {failed} failed"));
        }
        if self.gc_total > 0 {
            let done = self.gc_total - self.gc_failed;
            if self.gc_failed == 0 {
                text.push_str(&format!(", gc done in {done} repos"));
            } else {
                text.push_str(&format!(
                    ", gc done in {done} repos, gc failed in {} repos",
                    self.gc_failed
                ));
            }
        }
        let clean = failed == 0 && self.gc_failed == 0;
        self.notice = Some(Notice { text, ok: clean });
        self.gc_total = 0;
        self.gc_done = 0;
        self.gc_failed = 0;
    }

    // busy text, None when idle
    pub fn busy_text(&self) -> Option<String> {
        if self.scanning {
            return Some("Scanning branches...".to_string());
        }
        if !self.deleting.is_empty() {
            let done = self.delete_total - self.deleting.len();
            return Some(format!("Deleting {done}/{} branches...", self.delete_total));
        }
        if self.gc_done < self.gc_total {
            return Some(format!("gc {}/{} repos...", self.gc_done, self.gc_total));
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

    // selection key of the selected row
    fn selected_key(&self) -> Option<Key> {
        self.selected_row().map(key_of)
    }

    // sort rows and keep the selection
    fn resort(&mut self, keep: Option<Key>) {
        sort_branches(&mut self.rows, self.sort);
        self.reselect(keep);
    }

    // drop the rows of a deleted repo
    pub fn drop_repo(&mut self, repo: &Path) {
        self.rows.retain(|b| b.repo_path.as_path() != repo);
        let last = self.visible().len().saturating_sub(1);
        self.selected = self.selected.min(last);
    }

    // select the key, else clamp
    fn reselect(&mut self, keep: Option<Key>) {
        let visible = self.visible();
        let last = visible.len().saturating_sub(1);
        self.selected = keep
            .and_then(|(repo, name)| {
                visible
                    .iter()
                    .position(|&i| self.rows[i].repo_path == repo && self.rows[i].name == name)
            })
            .unwrap_or(self.selected.min(last));
    }
}

// is ctrl-c pressed
pub fn is_ctrl_c(key: KeyEvent) -> bool {
    key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL)
}

// local scan, then GitHub per repo
pub fn spawn_branch_scan(
    tx: Sender<Msg>,
    generation: u64,
    roots: Vec<PathBuf>,
    depth: usize,
    github: bool,
) {
    thread::spawn(move || {
        let repos = scan::discover(&roots, depth);
        let rows = branch::load_branches(&repos);
        let _ = tx.send(Msg::BranchesScanned {
            generation,
            rows: rows.clone(),
            repo_count: repos.len(),
        });
        parallel_map(repos, GH_WORKERS, |repo: PathBuf| {
            let items: Vec<Branch> = rows
                .iter()
                .filter(|b| b.repo_path == repo)
                .cloned()
                .collect();
            let results = if github {
                github::enrich_repo(&repo, &items)
            } else {
                items
                    .iter()
                    .map(|b| (b.name.clone(), Gh::Unavailable))
                    .collect()
            };
            let _ = tx.send(Msg::GitHub {
                generation,
                repo,
                results,
            });
        });
    });
}

// delete branches, one repo per worker
pub fn spawn_branch_delete(tx: Sender<Msg>, items: Vec<BranchRef>, log: Option<PathBuf>) {
    thread::spawn(move || {
        let mut groups: std::collections::BTreeMap<PathBuf, Vec<BranchRef>> =
            std::collections::BTreeMap::new();
        for item in items {
            groups.entry(item.repo.clone()).or_default().push(item);
        }
        parallel_map(
            groups.into_iter().collect(),
            DELETE_WORKERS,
            |(repo, list): (PathBuf, Vec<BranchRef>)| {
                for item in list {
                    let result = branch::delete_branch(
                        &repo,
                        &item.name,
                        &item.tip,
                        item.switch_to.as_deref(),
                        log.as_deref(),
                    );
                    let _ = tx.send(Msg::BranchDeleted {
                        repo: repo.clone(),
                        name: item.name,
                        result,
                    });
                }
            },
        );
    });
}

// gc of repos, two at a time
pub fn spawn_gc(tx: Sender<Msg>, repos: Vec<PathBuf>) {
    thread::spawn(move || {
        parallel_map(repos, GC_WORKERS, |repo: PathBuf| {
            let result = branch::gc_repo(&repo);
            let _ = tx.send(Msg::GcDone { repo, result });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_success_returns_gc_of_its_repo() {
        let mut tab = BranchTab::new(None);
        let repo = PathBuf::from("/r/repo");
        tab.deleting = vec![(repo.clone(), "a".to_string())];
        tab.delete_total = 1;
        let action = tab.on_message(Msg::BranchDeleted {
            repo: repo.clone(),
            name: "a".to_string(),
            result: Ok(()),
        });
        assert_eq!(
            action,
            Some(Action::Gc {
                repos: vec![repo.clone()]
            })
        );
        assert_eq!(tab.gc_total, 1);
        tab.on_message(Msg::GcDone {
            repo,
            result: Ok(()),
        });
        assert_eq!(
            tab.notice.as_ref().map(|n| n.text.as_str()),
            Some("Deleted 1 branch, gc done in 1 repos")
        );
    }

    #[test]
    fn all_failed_returns_no_gc() {
        let mut tab = BranchTab::new(None);
        let repo = PathBuf::from("/r/repo");
        tab.deleting = vec![(repo.clone(), "a".to_string())];
        tab.delete_total = 1;
        let action = tab.on_message(Msg::BranchDeleted {
            repo,
            name: "a".to_string(),
            result: Err("refused".to_string()),
        });
        assert_eq!(action, None);
        assert_eq!(tab.gc_total, 0);
        assert!(matches!(tab.mode, BranchMode::Error(_)));
    }
}
