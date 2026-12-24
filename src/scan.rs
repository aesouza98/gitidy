use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

// dirs never walked
const SKIP_DIRS: [&str; 2] = ["node_modules", "target"];

// canonical main repo dirs under the roots
pub fn discover(roots: &[PathBuf], depth: usize) -> Vec<PathBuf> {
    let mut found = BTreeSet::new();
    for root in roots {
        walk(root, 0, depth, &mut found);
    }
    found.into_iter().collect()
}

// walk one level and recurse into plain dirs
fn walk(dir: &Path, level: usize, depth: usize, found: &mut BTreeSet<PathBuf>) {
    // repo or worktree: do not descend
    let git = dir.join(".git");
    if let Ok(meta) = fs::symlink_metadata(&git) {
        if let Some(repo) = main_repo(dir, &git, &meta) {
            found.insert(repo);
        }
        return;
    }
    if level >= depth {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || SKIP_DIRS.contains(&name.as_ref()) {
            continue;
        }
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            walk(&entry.path(), level + 1, depth, found);
        }
    }
}

// main repo of a .git dir or worktree file
fn main_repo(dir: &Path, git: &Path, meta: &fs::Metadata) -> Option<PathBuf> {
    if meta.is_dir() {
        return dir.canonicalize().ok();
    }
    if !meta.is_file() {
        return None;
    }
    // resolve worktree gitdir
    let text = fs::read_to_string(git).ok()?;
    let gitdir = text.lines().find_map(|line| line.strip_prefix("gitdir:"))?;
    let gitdir = dir.join(gitdir.trim()).canonicalize().ok()?;
    // resolve common dir
    let common = fs::read_to_string(gitdir.join("commondir")).ok()?;
    let common = gitdir.join(common.trim()).canonicalize().ok()?;
    if common.file_name()? == ".git" {
        common.parent().map(Path::to_path_buf)
    } else {
        Some(common)
    }
}
