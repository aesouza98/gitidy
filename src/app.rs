use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::thread;

use ratatui::crossterm::event::{KeyCode, KeyEvent};

use crate::branch::{Branch, BranchRef, Gh};
use crate::branch_tab::{BranchMode, BranchTab, is_ctrl_c};
use crate::fmt::human_size;
use crate::git;
use crate::model::BranchInfo;
use crate::model::{State, Worktree};
use crate::repo::{Repo, RepoGh, RepoRef};
use crate::repo_tab::{RepoMode, RepoTab};

// background results
pub enum Msg {
    Scanned {
        generation: u64,
        rows: Vec<Worktree>,
    },
    Size {
        generation: u64,
        path: PathBuf,
        bytes: u64,
    },
    Removed {
        path: PathBuf,
        result: Result<(), String>,
    },
    Fetched {
        failed: usize,
        total: usize,
    },
    BranchesScanned {
        generation: u64,
        rows: Vec<Branch>,
        repo_count: usize,
    },
    GitHub {
        generation: u64,
        repo: PathBuf,
        results: Vec<(String, Gh)>,
    },
    WorktreeInfo {
        generation: u64,
        items: Vec<(PathBuf, BranchInfo)>,
    },
    GcDone {
        repo: PathBuf,
        result: Result<(), String>,
    },
    BranchDeleted {
        repo: PathBuf,
        name: String,
        result: Result<(), String>,
    },
    ReposScanned {
        generation: u64,
        rows: Vec<Repo>,
    },
    RepoGitHub {
        generation: u64,
        repo: PathBuf,
        meta: RepoGh,
        results: Vec<(String, Gh)>,
    },
    RepoSize {
        generation: u64,
        path: PathBuf,
        bytes: u64,
    },
    RepoDeleted {
        path: PathBuf,
        result: Result<(), String>,
    },
}

// work requested by a key
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Quit,
    Refresh,
    Fetch,
    Delete { path: PathBuf, force: bool },
    ScanBranches,
    DeleteBranches { items: Vec<BranchRef> },
    DeleteMany { paths: Vec<PathBuf> },
    Gc { repos: Vec<PathBuf> },
    ScanRepos,
    DeleteRepos { items: Vec<RepoRef>, force: bool },
}

// list sort order
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Updated,
    Size,
    Repo,
    Name,
    Status,
}

// confirm pop-up button
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Cancel,
    Delete,
}

// active screen layer
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    List,
    Confirm(Button),
    Bulk(CleanButton),
    Error(String),
}

// bulk worktree pop-up button
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanButton {
    Cancel,
    Remove,
}

// top-level tab
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Worktrees,
    Branches,
    Repos,
}

// footer message
pub struct Notice {
    pub text: String,
    pub ok: bool,
}

// all TUI state
pub struct App {
    pub rows: Vec<Worktree>,
    pub selected: usize,
    pub sort: SortKey,
    pub mode: Mode,
    pub notice: Option<Notice>,
    pub generation: u64,
    pub scanning: bool,
    pub fetching: Option<usize>,
    pub deleting: Vec<PathBuf>,
    pub tick: u64,
    pub home: Option<PathBuf>,
    pub quit_pending: bool,
    pub bulk_total: usize,
    pub bulk_ok: usize,
    pub bulk_freed: u64,
    pub bulk_errors: Vec<String>,
    pub tab: Tab,
    pub branches: BranchTab,
    pub repos: RepoTab,
}

impl SortKey {
    // next key in the cycle
    pub fn next(self) -> Self {
        match self {
            SortKey::Updated => SortKey::Size,
            SortKey::Size => SortKey::Repo,
            SortKey::Repo => SortKey::Name,
            SortKey::Name => SortKey::Status,
            SortKey::Status => SortKey::Updated,
        }
    }

    // newest or largest first
    pub fn descending(self) -> bool {
        matches!(self, SortKey::Updated | SortKey::Size)
    }
}

// sort rows, ties by path
pub fn sort_rows(rows: &mut [Worktree], key: SortKey) {
    rows.sort_by(|a, b| {
        let order = match key {
            SortKey::Updated => b.updated.cmp(&a.updated),
            SortKey::Size => b.size.cmp(&a.size),
            SortKey::Repo => a.repo_name.cmp(&b.repo_name),
            SortKey::Name => a.name().cmp(&b.name()),
            SortKey::Status => status_rank(a.state).cmp(&status_rank(b.state)),
        };
        order.then_with(|| a.path.cmp(&b.path))
    });
}

// order of status values
fn status_rank(state: State) -> u8 {
    match state {
        State::Merged => 0,
        State::Squashed => 1,
        State::New => 2,
        State::RemoteGone => 3,
        State::Ahead => 4,
        State::NoBase => 5,
        State::Broken => 6,
        State::Missing => 7,
    }
}

// other button
fn toggle(button: Button) -> Button {
    match button {
        Button::Cancel => Button::Delete,
        Button::Delete => Button::Cancel,
    }
}

impl App {
    pub fn new(rows: Vec<Worktree>, home: Option<PathBuf>) -> Self {
        let mut app = App {
            branches: BranchTab::new(home.clone()),
            repos: RepoTab::new(home.clone()),
            tab: Tab::Worktrees,
            rows,
            selected: 0,
            sort: SortKey::Updated,
            mode: Mode::List,
            notice: None,
            generation: 0,
            scanning: false,
            fetching: None,
            deleting: Vec::new(),
            tick: 0,
            home,
            quit_pending: false,
            bulk_total: 0,
            bulk_ok: 0,
            bulk_freed: 0,
            bulk_errors: Vec::new(),
        };
        app.resort(None);
        app
    }

    // selected row
    pub fn selected_row(&self) -> Option<&Worktree> {
        self.rows.get(self.selected)
    }

    // row with the path
    pub fn find(&self, path: &Path) -> Option<&Worktree> {
        self.rows.iter().find(|r| r.path.as_path() == path)
    }

    // start a scan, returns its generation
    pub fn start_refresh(&mut self) -> u64 {
        self.generation += 1;
        self.scanning = true;
        self.generation
    }

    // start a fetch, returns the repos
    pub fn start_fetch(&mut self) -> Vec<PathBuf> {
        let mut repos: Vec<PathBuf> = match self.tab {
            Tab::Worktrees => self.rows.iter().map(|r| r.repo_path.clone()).collect(),
            Tab::Branches => self
                .branches
                .rows
                .iter()
                .map(|b| b.repo_path.clone())
                .collect(),
            Tab::Repos => self.repos.rows.iter().map(|r| r.path.clone()).collect(),
        };
        repos.sort();
        repos.dedup();
        self.fetching = Some(repos.len());
        repos
    }

    // message routed to the owning tab
    pub fn on_message(&mut self, msg: Msg) -> Option<Action> {
        // a deleted repo leaves the other tabs too
        if let Msg::RepoDeleted {
            path,
            result: Ok(()),
        } = &msg
        {
            self.branches.drop_repo(path);
            let keep = self.selected_path();
            self.rows.retain(|r| &r.repo_path != path);
            self.resort(keep);
        }
        match msg {
            Msg::BranchesScanned { .. }
            | Msg::GitHub { .. }
            | Msg::BranchDeleted { .. }
            | Msg::GcDone { .. } => self.branches.on_message(msg),
            Msg::ReposScanned { .. }
            | Msg::RepoGitHub { .. }
            | Msg::RepoSize { .. }
            | Msg::RepoDeleted { .. } => self.repos.on_message(msg),
            other => self.worktree_message(other),
        }
    }

    // footer notice of the active tab
    pub fn set_notice(&mut self, text: String, ok: bool) {
        let notice = Some(Notice { text, ok });
        match self.tab {
            Tab::Worktrees => self.notice = notice,
            Tab::Branches => self.branches.notice = notice,
            Tab::Repos => self.repos.notice = notice,
        }
    }

    // apply a worktree background result
    fn worktree_message(&mut self, msg: Msg) -> Option<Action> {
        match msg {
            Msg::Scanned {
                generation,
                mut rows,
            } => {
                if generation != self.generation {
                    return None;
                }
                self.scanning = false;
                for row in &mut rows {
                    row.size = self.find(&row.path).and_then(|old| old.size);
                }
                let keep = self.selected_path();
                self.rows = rows;
                self.resort(keep);
            }
            Msg::Size {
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
            Msg::WorktreeInfo { generation, items } => {
                if generation != self.generation {
                    return None;
                }
                for (path, info) in items {
                    if let Some(row) = self.rows.iter_mut().find(|r| r.path == path) {
                        row.info = info;
                    }
                }
            }
            Msg::Removed { path, result } => {
                self.deleting.retain(|p| p != &path);
                let bulk = self.bulk_total > 0;
                match result {
                    Ok(()) => {
                        let keep = self.selected_path();
                        if let Some(i) = self.rows.iter().position(|r| r.path == path) {
                            let row = self.rows.remove(i);
                            if bulk {
                                self.bulk_ok += 1;
                                self.bulk_freed += row.size.unwrap_or(0);
                            } else {
                                let freed = row
                                    .size
                                    .map(|b| format!(" ({} freed)", human_size(b)))
                                    .unwrap_or_default();
                                self.set_notice(format!("Removed {}{freed}", row.name()), true);
                            }
                        }
                        self.resort(keep);
                    }
                    Err(err) if bulk => {
                        let name = self
                            .find(&path)
                            .map(|r| r.name())
                            .unwrap_or_else(|| path.display().to_string());
                        self.bulk_errors.push(format!("{name}: {err}"));
                    }
                    Err(err) => self.mode = Mode::Error(err),
                }
                if bulk && self.deleting.is_empty() {
                    self.finish_bulk();
                }
            }
            Msg::Fetched { failed, total } => {
                self.fetching = None;
                if failed == 0 {
                    self.set_notice(format!("Fetched {total} repos"), true);
                } else {
                    self.set_notice(format!("Fetch failed for {failed} of {total} repos"), false);
                }
                return Some(Action::Refresh);
            }
            Msg::BranchesScanned { .. }
            | Msg::GitHub { .. }
            | Msg::BranchDeleted { .. }
            | Msg::GcDone { .. }
            | Msg::ReposScanned { .. }
            | Msg::RepoGitHub { .. }
            | Msg::RepoSize { .. }
            | Msg::RepoDeleted { .. } => {}
        }
        None
    }

    // notice and one error pop-up after a bulk remove
    fn finish_bulk(&mut self) {
        let ok = self.bulk_ok;
        let failed = self.bulk_errors.len();
        let freed = human_size(self.bulk_freed);
        let text = if failed == 0 {
            format!("Removed {ok} worktrees ({freed} freed)")
        } else {
            format!("Removed {ok} worktrees ({freed} freed), {failed} failed")
        };
        self.set_notice(text, failed == 0);
        if failed > 0 {
            let mut lines: Vec<String> = self.bulk_errors.iter().take(10).cloned().collect();
            if failed > 10 {
                lines.push(format!("...and {} more", failed - 10));
            }
            self.mode = Mode::Error(lines.join("\n"));
        }
        self.bulk_total = 0;
        self.bulk_ok = 0;
        self.bulk_freed = 0;
        self.bulk_errors.clear();
    }

    // key press routed by tab
    pub fn on_key(&mut self, key: KeyEvent) -> Option<Action> {
        if is_ctrl_c(key) {
            return Some(Action::Quit);
        }
        let target = if self.in_list() {
            self.tab_target(key)
        } else {
            None
        };
        let action = match target {
            Some(tab) => self.switch_tab(tab),
            None => match self.tab {
                Tab::Worktrees => self.worktree_key(key),
                Tab::Branches => self.branches.on_key(key),
                Tab::Repos => self.repos.on_key(key),
            },
        };
        if matches!(action, Some(Action::Fetch)) && self.fetching.is_some() {
            None
        } else {
            action
        }
    }

    // no pop-up open on any tab
    fn in_list(&self) -> bool {
        match self.tab {
            Tab::Worktrees => self.mode == Mode::List,
            Tab::Branches => self.branches.mode == BranchMode::List,
            Tab::Repos => self.repos.mode == RepoMode::List,
        }
    }

    // tab that a key switches to
    fn tab_target(&self, key: KeyEvent) -> Option<Tab> {
        match key.code {
            KeyCode::Tab => Some(match self.tab {
                Tab::Worktrees => Tab::Branches,
                Tab::Branches => Tab::Repos,
                Tab::Repos => Tab::Worktrees,
            }),
            KeyCode::BackTab => Some(match self.tab {
                Tab::Worktrees => Tab::Repos,
                Tab::Branches => Tab::Worktrees,
                Tab::Repos => Tab::Branches,
            }),
            KeyCode::Char('1') => Some(Tab::Worktrees),
            KeyCode::Char('2') => Some(Tab::Branches),
            KeyCode::Char('3') => Some(Tab::Repos),
            _ => None,
        }
    }

    // change tab, first Branches or Repos open starts a scan
    fn switch_tab(&mut self, tab: Tab) -> Option<Action> {
        self.tab = tab;
        match tab {
            Tab::Worktrees => None,
            Tab::Branches => self.branches.switch_in(),
            Tab::Repos => self.repos.switch_in(),
        }
    }

    // keys of the worktree tab
    fn worktree_key(&mut self, key: KeyEvent) -> Option<Action> {
        match self.mode.clone() {
            Mode::Error(_) => {
                self.mode = Mode::List;
                None
            }
            Mode::Confirm(button) => self.confirm_key(key, button),
            Mode::Bulk(button) => self.clean_key(key, button),
            Mode::List => self.list_key(key),
        }
    }

    // keys in the list
    fn list_key(&mut self, key: KeyEvent) -> Option<Action> {
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Some(Action::Quit),
            KeyCode::Char('j') | KeyCode::Down => self.move_by(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_by(-1),
            KeyCode::PageDown => self.move_by(10),
            KeyCode::PageUp => self.move_by(-10),
            KeyCode::Char('g') | KeyCode::Home => self.selected = 0,
            KeyCode::Char('G') | KeyCode::End => self.selected = self.rows.len().saturating_sub(1),
            KeyCode::Enter => {
                let open = self
                    .selected_row()
                    .is_some_and(|r| !self.deleting.contains(&r.path));
                if open {
                    self.mode = Mode::Confirm(Button::Cancel);
                }
            }
            KeyCode::Char('s') => {
                let keep = self.selected_path();
                self.sort = self.sort.next();
                self.resort(keep);
            }
            KeyCode::Char('r') => return Some(Action::Refresh),
            KeyCode::Char('D') => self.open_clean(),
            KeyCode::Char('f') if self.fetching.is_none() => return Some(Action::Fetch),
            _ => {}
        }
        None
    }

    // keys in the confirm pop-up
    fn confirm_key(&mut self, key: KeyEvent, button: Button) -> Option<Action> {
        let Some(row) = self.selected_row() else {
            self.mode = Mode::List;
            return None;
        };
        let force = row.needs_force();
        let path = row.path.clone();
        match key.code {
            KeyCode::Esc | KeyCode::Char('n') => self.mode = Mode::List,
            KeyCode::Left
            | KeyCode::Right
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Char('h')
            | KeyCode::Char('l') => self.mode = Mode::Confirm(toggle(button)),
            KeyCode::Enter => match button {
                Button::Cancel => self.mode = Mode::List,
                Button::Delete => return self.request_delete(path, force),
            },
            KeyCode::Char('y') if !force => return self.request_delete(path, false),
            KeyCode::Char('Y') if force => return self.request_delete(path, true),
            _ => {}
        }
        None
    }

    // close pop-up and start delete
    // open the bulk pop-up, or explain why not
    fn open_clean(&mut self) {
        if self.cleanable_paths().is_empty() {
            self.set_notice("No safe worktree to remove.".to_string(), false);
        } else {
            self.mode = Mode::Bulk(CleanButton::Cancel);
        }
    }

    // paths of rows that are cleanable and not running
    fn cleanable_paths(&self) -> Vec<PathBuf> {
        self.rows
            .iter()
            .filter(|r| r.cleanable() && !self.deleting.contains(&r.path))
            .map(|r| r.path.clone())
            .collect()
    }

    // keys in the bulk pop-up
    fn clean_key(&mut self, key: KeyEvent, button: CleanButton) -> Option<Action> {
        match key.code {
            KeyCode::Esc | KeyCode::Char('n') => self.mode = Mode::List,
            KeyCode::Left
            | KeyCode::Right
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Char('h')
            | KeyCode::Char('l') => {
                let other = match button {
                    CleanButton::Cancel => CleanButton::Remove,
                    CleanButton::Remove => CleanButton::Cancel,
                };
                self.mode = Mode::Bulk(other);
            }
            KeyCode::Enter => match button {
                CleanButton::Cancel => self.mode = Mode::List,
                CleanButton::Remove => {
                    let paths = self.cleanable_paths();
                    return self.request_many(paths);
                }
            },
            KeyCode::Char('A') => {
                let paths = self.cleanable_paths();
                return self.request_many(paths);
            }
            _ => {}
        }
        None
    }

    // close pop-up and start the bulk remove
    fn request_many(&mut self, paths: Vec<PathBuf>) -> Option<Action> {
        self.mode = Mode::List;
        if paths.is_empty() {
            return None;
        }
        self.deleting.extend(paths.iter().cloned());
        self.bulk_total += paths.len();
        Some(Action::DeleteMany { paths })
    }

    fn request_delete(&mut self, path: PathBuf, force: bool) -> Option<Action> {
        self.mode = Mode::List;
        if self.deleting.contains(&path) {
            return None;
        }
        self.deleting.push(path.clone());
        Some(Action::Delete { path, force })
    }

    // true when the loop should end
    pub fn should_exit(&mut self, forced: bool) -> bool {
        if forced || self.idle() {
            return true;
        }
        self.quit_pending = true;
        false
    }

    // no delete running on any tab
    fn idle(&self) -> bool {
        self.deleting.is_empty()
            && self.branches.deleting.is_empty()
            && self.repos.deleting.is_empty()
    }

    // quit requested and no delete left
    pub fn quit_done(&self) -> bool {
        self.quit_pending && self.idle()
    }

    // move selection, clamped
    fn move_by(&mut self, delta: isize) {
        if self.rows.is_empty() {
            self.selected = 0;
            return;
        }
        let last = (self.rows.len() - 1) as isize;
        self.selected = (self.selected as isize + delta).clamp(0, last) as usize;
    }

    // path of the selected row
    fn selected_path(&self) -> Option<PathBuf> {
        self.selected_row().map(|r| r.path.clone())
    }

    // sort and keep the selected path
    fn resort(&mut self, keep: Option<PathBuf>) {
        sort_rows(&mut self.rows, self.sort);
        let last = self.rows.len().saturating_sub(1);
        self.selected = keep
            .and_then(|p| self.rows.iter().position(|r| r.path == p))
            .unwrap_or(self.selected.min(last));
    }
}

// scan and size in a thread
pub fn spawn_refresh(
    tx: Sender<Msg>,
    generation: u64,
    roots: Vec<PathBuf>,
    depth: usize,
    github: bool,
) {
    thread::spawn(move || {
        let rows = crate::load_rows(&roots, depth);
        let paths: Vec<PathBuf> = rows.iter().map(|r| r.path.clone()).collect();
        let info_rows = rows.clone();
        let _ = tx.send(Msg::Scanned { generation, rows });
        thread::scope(|s| {
            let info_tx = tx.clone();
            s.spawn(move || {
                let items = crate::worktree_info(&info_rows, github);
                let _ = info_tx.send(Msg::WorktreeInfo { generation, items });
            });
            for path in paths {
                let tx = tx.clone();
                s.spawn(move || {
                    let bytes = git::dir_size(&path);
                    let _ = tx.send(Msg::Size {
                        generation,
                        path,
                        bytes,
                    });
                });
            }
        });
    });
}

// remove one worktree in a thread
pub fn spawn_remove(tx: Sender<Msg>, row: Worktree, force: bool, containers: git::Containers) {
    thread::spawn(move || {
        let path = row.path.clone();
        let result = git::remove(&row, force, &containers);
        let _ = tx.send(Msg::Removed { path, result });
    });
}

// fetch repos in a thread
pub fn spawn_fetch(tx: Sender<Msg>, repos: Vec<PathBuf>) {
    thread::spawn(move || {
        let (failed, total) = git::fetch_all(&repos);
        let _ = tx.send(Msg::Fetched { failed, total });
    });
}

// remove worktrees one after the other, never forced
pub fn spawn_remove_many(tx: Sender<Msg>, rows: Vec<Worktree>, containers: git::Containers) {
    thread::spawn(move || {
        for row in rows {
            let path = row.path.clone();
            let result = git::remove(&row, false, &containers);
            let _ = tx.send(Msg::Removed { path, result });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::sample_row;
    use ratatui::crossterm::event::KeyModifiers;

    #[test]
    fn quit_without_delete_exits() {
        let mut app = App::new(vec![sample_row("a", 0, None)], None);
        assert!(app.should_exit(false));
    }

    #[test]
    fn quit_waits_for_running_delete() {
        let mut app = App::new(vec![sample_row("a", 0, None)], None);
        app.deleting.push(PathBuf::from("/w/a"));
        assert!(!app.should_exit(false));
        assert!(app.quit_pending);
        assert!(!app.quit_done());
        app.deleting.clear();
        assert!(app.quit_done());
    }

    #[test]
    fn first_branch_tab_open_scans_once() {
        let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        let mut app = App::new(vec![sample_row("a", 0, None)], None);
        assert_eq!(app.on_key(key('2')), Some(Action::ScanBranches));
        assert_eq!(app.on_key(key('1')), None);
        assert_eq!(app.on_key(key('2')), None);
        assert_eq!(app.tab, Tab::Branches);
    }

    #[test]
    fn forced_quit_exits_during_delete() {
        let mut app = App::new(vec![sample_row("a", 0, None)], None);
        app.deleting.push(PathBuf::from("/w/a"));
        assert!(app.should_exit(true));
    }

    // key press without modifiers
    fn key_char(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    // worktree row with a known merged state
    fn clean_row(name: &str) -> Worktree {
        let mut w = sample_row(name, 0, None);
        w.info = BranchInfo::Known {
            state: crate::branch::BranchState::Merged,
            gh: Gh::Unavailable,
            unpushed: 0,
        };
        w
    }

    // worktree row that holds work only here
    fn stuck_row(name: &str) -> Worktree {
        let mut w = sample_row(name, 0, None);
        w.state = State::Ahead;
        w.info = BranchInfo::Known {
            state: crate::branch::BranchState::LocalOnly,
            gh: Gh::Unavailable,
            unpushed: 2,
        };
        w
    }

    #[test]
    fn bulk_remove_takes_only_cleanable_paths() {
        let mut app = App::new(vec![clean_row("a"), stuck_row("b")], None);
        assert_eq!(app.on_key(key_char('D')), None);
        assert_eq!(app.mode, Mode::Bulk(CleanButton::Cancel));
        match app.on_key(key_char('A')) {
            Some(Action::DeleteMany { paths }) => assert_eq!(paths, vec![PathBuf::from("/w/a")]),
            other => panic!("expected DeleteMany, got {other:?}"),
        }
        assert_eq!(app.bulk_total, 1);
    }

    #[test]
    fn default_enter_cancels_bulk() {
        let mut app = App::new(vec![clean_row("a")], None);
        app.on_key(key_char('D'));
        assert_eq!(
            app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            None
        );
        assert_eq!(app.mode, Mode::List);
    }

    #[test]
    fn bulk_without_cleanable_sets_notice() {
        let mut app = App::new(vec![stuck_row("b")], None);
        assert_eq!(app.on_key(key_char('D')), None);
        assert_eq!(app.mode, Mode::List);
        assert_eq!(
            app.notice.as_ref().map(|n| n.text.as_str()),
            Some("No safe worktree to remove.")
        );
    }

    #[test]
    fn bulk_failures_show_one_error_pop_up() {
        let mut app = App::new(vec![clean_row("a"), clean_row("b")], None);
        app.on_key(key_char('D'));
        let Some(Action::DeleteMany { paths }) = app.on_key(key_char('A')) else {
            panic!("expected DeleteMany");
        };
        assert_eq!(paths.len(), 2);
        app.on_message(Msg::Removed {
            path: PathBuf::from("/w/a"),
            result: Err("dirty".to_string()),
        });
        assert_eq!(app.mode, Mode::List);
        app.on_message(Msg::Removed {
            path: PathBuf::from("/w/b"),
            result: Err("locked".to_string()),
        });
        match &app.mode {
            Mode::Error(text) => {
                assert!(text.contains("a: dirty"));
                assert!(text.contains("b: locked"));
            }
            other => panic!("expected one error pop-up, got {other:?}"),
        }
        assert_eq!(
            app.notice.as_ref().map(|n| n.text.as_str()),
            Some("Removed 0 worktrees (0 B freed), 2 failed")
        );
    }

    #[test]
    fn bulk_success_notice_sums_freed_size() {
        let mut app = App::new(vec![clean_row("a")], None);
        app.on_key(key_char('D'));
        app.on_key(key_char('A'));
        app.on_message(Msg::Removed {
            path: PathBuf::from("/w/a"),
            result: Ok(()),
        });
        assert_eq!(
            app.notice.as_ref().map(|n| n.text.as_str()),
            Some("Removed 1 worktrees (2.0 KB freed)")
        );
    }
}

#[cfg(test)]
mod repo_tests {
    use super::*;
    use crate::branch::BranchState;
    use crate::branch::sample_branch;
    use ratatui::crossterm::event::KeyModifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn key_3_opens_repos_and_scans_once() {
        let mut app = App::new(Vec::new(), None);
        assert_eq!(app.on_key(key(KeyCode::Char('3'))), Some(Action::ScanRepos));
        assert_eq!(app.tab, Tab::Repos);
        assert_eq!(app.on_key(key(KeyCode::Char('3'))), None);
    }

    #[test]
    fn tab_cycles_three_tabs_both_ways() {
        let mut app = App::new(Vec::new(), None);
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.tab, Tab::Branches);
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.tab, Tab::Repos);
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.tab, Tab::Worktrees);
        app.on_key(key(KeyCode::BackTab));
        assert_eq!(app.tab, Tab::Repos);
        app.on_key(key(KeyCode::BackTab));
        assert_eq!(app.tab, Tab::Branches);
    }

    #[test]
    fn quit_waits_for_repo_delete() {
        let mut app = App::new(Vec::new(), None);
        app.repos.deleting.push(PathBuf::from("/c/Git/a"));
        assert!(!app.should_exit(false));
        assert!(app.quit_pending);
        assert!(!app.quit_done());
        app.repos.deleting.clear();
        assert!(app.quit_done());
    }

    #[test]
    fn repo_delete_drops_rows_of_other_tabs() {
        let mut app = App::new(Vec::new(), None);
        let mut branch = sample_branch("feat", BranchState::Merged);
        branch.repo_path = PathBuf::from("/c/Git/a");
        app.branches.rows = vec![branch];
        app.on_message(Msg::RepoDeleted {
            path: PathBuf::from("/c/Git/a"),
            result: Ok(()),
        });
        assert!(app.branches.rows.is_empty());
    }
}
