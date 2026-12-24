pub mod app;
pub mod branch;
pub mod branch_tab;
pub mod config;
pub mod fmt;
pub mod git;
pub mod github;
pub mod model;
pub mod repo;
pub mod repo_tab;
pub mod scan;
pub mod ui;
pub mod ui_branches;
pub mod ui_repos;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;
use std::thread;

use branch::Gh;
use model::{BranchInfo, Worktree};

// discover and inspect worktrees
pub fn load_rows(roots: &[PathBuf], depth: usize) -> Vec<Worktree> {
    let repos = scan::discover(roots, depth);
    git::load_worktrees(&repos)
}

// compute sizes in parallel
pub fn fill_sizes(rows: &mut [Worktree]) {
    std::thread::scope(|s| {
        for row in rows.iter_mut() {
            s.spawn(move || row.size = Some(git::dir_size(&row.path)));
        }
    });
}

// run f over items with a bounded pool
pub fn parallel_map<T: Send, R: Send>(
    items: Vec<T>,
    workers: usize,
    f: impl Fn(T) -> R + Sync,
) -> Vec<R> {
    let total = items.len();
    let queue = Mutex::new(items.into_iter().enumerate().collect::<VecDeque<_>>());
    let results: Mutex<Vec<Option<R>>> = Mutex::new((0..total).map(|_| None).collect());
    thread::scope(|s| {
        for _ in 0..workers.clamp(1, total.max(1)) {
            s.spawn(|| {
                loop {
                    let next = queue.lock().ok().and_then(|mut q| q.pop_front());
                    let Some((i, item)) = next else { break };
                    let value = f(item);
                    if let Ok(mut out) = results.lock() {
                        out[i] = Some(value);
                    }
                }
            });
        }
    });
    results
        .into_inner()
        .unwrap_or_default()
        .into_iter()
        .flatten()
        .collect()
}

// remote facts of the branches of the worktrees
pub fn worktree_info(rows: &[Worktree], github: bool) -> Vec<(PathBuf, BranchInfo)> {
    let mut repos: Vec<PathBuf> = rows
        .iter()
        .filter(|r| r.branch.is_some())
        .map(|r| r.repo_path.clone())
        .collect();
    repos.sort();
    repos.dedup();
    let mut branches = branch::load_branches(&repos);
    branches.retain(|b| {
        rows.iter()
            .any(|r| r.repo_path == b.repo_path && r.branch.as_deref() == Some(b.name.as_str()))
    });
    if github {
        github::enrich_all(&mut branches);
    } else {
        for branch in branches.iter_mut() {
            branch::set_gh(branch, Gh::Unavailable);
        }
    }
    rows.iter()
        .map(|row| {
            let info = match &row.branch {
                None => BranchInfo::Unknown,
                Some(name) => branches
                    .iter()
                    .find(|b| b.repo_path == row.repo_path && &b.name == name)
                    .map_or(BranchInfo::Unknown, |b| BranchInfo::Known {
                        state: b.state,
                        gh: b.gh.clone(),
                        unpushed: b.local.unpushed,
                    }),
            };
            (row.path.clone(), info)
        })
        .collect()
}
