use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use crate::model::{BranchInfo, State, Worktree};

// files above this count skip the squash check
const SQUASH_FILE_LIMIT: usize = 1000;

// git in a repo dir, no optional locks
pub(crate) fn git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .stdin(Stdio::null())
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0");
    cmd
}

// stdout on success, trimmed stderr on failure
pub(crate) fn run(cmd: &mut Command) -> Result<String, String> {
    let out = cmd.output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

// one entry of worktree list porcelain
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Entry {
    pub path: PathBuf,
    pub head: String,
    pub branch: Option<String>,
    pub bare: bool,
    pub detached: bool,
    pub locked: Option<String>,
    pub prunable: Option<String>,
}

// parse worktree list porcelain output
pub fn parse_porcelain(text: &str) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut cur: Option<Entry> = None;
    for line in text.lines() {
        if line.is_empty() {
            out.extend(cur.take());
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            out.extend(cur.take());
            cur = Some(Entry {
                path: PathBuf::from(path),
                ..Default::default()
            });
            continue;
        }
        let Some(entry) = cur.as_mut() else {
            continue;
        };
        if let Some(head) = line.strip_prefix("HEAD ") {
            entry.head = head.to_string();
        } else if let Some(branch) = line.strip_prefix("branch ") {
            entry.branch = Some(
                branch
                    .strip_prefix("refs/heads/")
                    .unwrap_or(branch)
                    .to_string(),
            );
        } else if line == "bare" {
            entry.bare = true;
        } else if line == "detached" {
            entry.detached = true;
        } else if let Some(reason) = keyword(line, "locked") {
            entry.locked = Some(reason);
        } else if let Some(reason) = keyword(line, "prunable") {
            entry.prunable = Some(reason);
        }
    }
    out.extend(cur);
    out
}

// keyword with optional reason
fn keyword(line: &str, key: &str) -> Option<String> {
    let rest = line.strip_prefix(key)?;
    if rest.is_empty() {
        Some(String::new())
    } else {
        rest.strip_prefix(' ').map(str::to_string)
    }
}

// full ref name of a short base name
pub(crate) fn full_ref_name(short: &str) -> String {
    if short.starts_with("origin/") {
        format!("refs/remotes/{short}")
    } else {
        format!("refs/heads/{short}")
    }
}

// base ref of a repo, read from files
pub(crate) fn base_ref(repo: &Path) -> Option<String> {
    let common = if repo.join(".git").is_dir() {
        repo.join(".git")
    } else {
        repo.to_path_buf()
    };
    if common.join("reftable").exists() {
        return base_ref_git(repo);
    }
    if let Ok(text) = fs::read_to_string(common.join("refs/remotes/origin/HEAD"))
        && let Some(name) = text.trim().strip_prefix("ref: refs/remotes/")
    {
        return Some(name.to_string());
    }
    let packed = fs::read_to_string(common.join("packed-refs")).unwrap_or_default();
    ["origin/main", "origin/master", "main", "master"]
        .into_iter()
        .find(|candidate| {
            let full = full_ref_name(candidate);
            common.join(&full).is_file() || packed.lines().any(|l| l.ends_with(&format!(" {full}")))
        })
        .map(str::to_string)
}

// base ref through git, for reftable repos
fn base_ref_git(repo: &Path) -> Option<String> {
    if let Ok(out) = run(git(repo).args(["symbolic-ref", "--short", "refs/remotes/origin/HEAD"])) {
        let name = out.trim();
        if !name.is_empty() {
            return Some(name.to_string());
        }
    }
    ["origin/main", "origin/master", "main", "master"]
        .into_iter()
        .find(|candidate| {
            run(git(repo).args(["rev-parse", "--verify", "--quiet", *candidate])).is_ok()
        })
        .map(str::to_string)
}

// head short sha, subject, commit time
fn head_info(dir: &Path, rev: &str, fallback: &str) -> (String, String, Option<u64>) {
    let short = fallback.chars().take(7).collect::<String>();
    let Ok(out) = run(git(dir).args(["log", "-1", "--format=%ct%x00%h%x00%s", rev])) else {
        return (short, String::new(), None);
    };
    let mut parts = out.trim_end_matches('\n').splitn(3, '\0');
    let time = parts.next().and_then(|t| t.parse().ok());
    let head = parts.next().unwrap_or(&short).to_string();
    let subject = parts.next().unwrap_or_default().to_string();
    (head, subject, time)
}

// ahead and behind counts against base, None on error
fn counts(dir: &Path, base: &str, rev: &str) -> Option<(u32, u32)> {
    let range = format!("{base}...{rev}");
    let out = run(git(dir).args(["rev-list", "--left-right", "--count", &range])).ok()?;
    let nums: Vec<u32> = out
        .split_whitespace()
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    match nums[..] {
        [behind, ahead] => Some((behind, ahead)),
        _ => None,
    }
}

// no usable base for the state
fn base_unusable(base: Option<&str>, counted: Option<(u32, u32)>) -> bool {
    base.is_none() || counted.is_none()
}

// number of reflog entries of a branch
fn reflog_entries(repo: &Path, branch: &str) -> usize {
    let refname = format!("refs/heads/{branch}");
    run(git(repo).args(["reflog", "show", "--format=%H", &refname]))
        .map(|out| out.lines().count())
        .unwrap_or(0)
}

// true when the upstream is gone
fn upstream_gone(repo: &Path, branch: &str) -> bool {
    let refname = format!("refs/heads/{branch}");
    run(git(repo).args(["for-each-ref", "--format=%(upstream:track)", &refname]))
        .is_ok_and(|out| out.contains("[gone]"))
}

// files changed since merge base
pub(crate) fn changed_files(dir: &Path, base: &str, rev: &str) -> Option<Vec<String>> {
    let mb = run(git(dir).args(["merge-base", base, rev])).ok()?;
    let out = run(git(dir).args(["diff", "--name-only", "-z", mb.trim(), rev])).ok()?;
    Some(
        out.split('\0')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

// base already has every changed file
pub(crate) fn is_squashed(dir: &Path, base: &str, rev: &str, files: &[String]) -> bool {
    if files.is_empty() {
        return true;
    }
    if files.len() > SQUASH_FILE_LIMIT {
        return false;
    }
    git(dir)
        .env("GIT_LITERAL_PATHSPECS", "1")
        .args(["diff", "--quiet", base, rev, "--"])
        .args(files)
        .output()
        .is_ok_and(|out| out.status.success())
}

// paths of status entries
fn status_paths(dir: &Path) -> Vec<String> {
    let Ok(out) = run(git(dir).args(["status", "--porcelain", "-z"])) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    let mut tokens = out.split('\0');
    while let Some(token) = tokens.next() {
        if token.len() < 4 {
            continue;
        }
        let code = &token[..2];
        paths.push(token[3..].to_string());
        // renames carry the old path as the next token
        if code.contains('R') || code.contains('C') {
            tokens.next();
        }
    }
    paths
}

// inspect one worktree
fn inspect(repo: &Path, base: Option<&str>, entry: &Entry) -> Worktree {
    let missing = !entry.path.exists();
    let broken = !missing && entry.prunable.is_some();
    let unlinked = missing || broken;
    let (dir, rev) = if unlinked {
        (repo, entry.head.as_str())
    } else {
        (entry.path.as_path(), "HEAD")
    };
    let (head, subject, committed) = head_info(dir, rev, &entry.head);
    let counted = base.and_then(|base| counts(dir, base, rev));
    let (behind, ahead) = counted.unwrap_or((0, 0));
    let branch = entry.branch.clone();

    // merge state
    let mut changed = 0;
    let state = if missing {
        State::Missing
    } else if broken {
        State::Broken
    } else if base_unusable(base, counted) {
        State::NoBase
    } else if ahead == 0 {
        if branch
            .as_deref()
            .is_some_and(|b| reflog_entries(repo, b) == 1)
        {
            State::New
        } else {
            State::Merged
        }
    } else {
        let base = base.unwrap_or_default();
        let files = changed_files(dir, base, rev);
        changed = files.as_ref().map_or(0, Vec::len);
        if files
            .as_ref()
            .is_some_and(|f| is_squashed(dir, base, rev, f))
        {
            State::Squashed
        } else if branch.as_deref().is_some_and(|b| upstream_gone(repo, b)) {
            State::RemoteGone
        } else {
            State::Ahead
        }
    };

    // dirty files and last change
    let paths = if unlinked {
        Vec::new()
    } else {
        status_paths(dir)
    };
    let mut updated = committed.map(|t| UNIX_EPOCH + Duration::from_secs(t));
    for path in &paths {
        let Ok(meta) = fs::symlink_metadata(entry.path.join(path)) else {
            continue;
        };
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        if updated.is_none_or(|u| mtime > u) {
            updated = Some(mtime);
        }
    }

    Worktree {
        path: entry.path.clone(),
        repo_path: repo.to_path_buf(),
        repo_name: repo
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        branch,
        head,
        subject,
        base: base.map(str::to_string),
        ahead,
        behind,
        state,
        dirty: paths.len(),
        changed,
        locked: entry.locked.clone(),
        updated,
        size: None,
        info: BranchInfo::Loading,
    }
}

// registry dir has entries, no git call
fn has_linked_worktrees(repo: &Path) -> bool {
    let registry = if repo.join(".git").is_dir() {
        repo.join(".git").join("worktrees")
    } else {
        repo.join("worktrees")
    };
    fs::read_dir(registry).is_ok_and(|mut entries| entries.next().is_some())
}

// linked entries and base ref of one repo
fn list_repo(repo: &Path) -> Option<(&Path, Option<String>, Vec<Entry>)> {
    let text = run(git(repo).args(["worktree", "list", "--porcelain"])).ok()?;
    let entries: Vec<Entry> = parse_porcelain(&text).into_iter().skip(1).collect();
    if entries.is_empty() {
        return None;
    }
    Some((repo, base_ref(repo), entries))
}

// all worktrees of the repos, except main
pub fn load_worktrees(repos: &[PathBuf]) -> Vec<Worktree> {
    let lists: Vec<(&Path, Option<String>, Vec<Entry>)> = thread::scope(|s| {
        let handles: Vec<_> = repos
            .iter()
            .filter(|repo| has_linked_worktrees(repo))
            .map(|repo| s.spawn(move || list_repo(repo)))
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().ok().flatten())
            .collect()
    });
    let jobs: Vec<(&Path, Option<String>, Entry)> = lists
        .into_iter()
        .flat_map(|(repo, base, entries)| {
            entries
                .into_iter()
                .map(move |entry| (repo, base.clone(), entry))
        })
        .collect();
    thread::scope(|s| {
        let handles: Vec<_> = jobs
            .iter()
            .map(|(repo, base, entry)| s.spawn(move || inspect(repo, base.as_deref(), entry)))
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    })
}

// disk usage like du
pub fn dir_size(path: &Path) -> u64 {
    walk_size(path, &mut HashSet::new())
}

// size of one path, recursive
fn walk_size(path: &Path, seen: &mut HashSet<(u64, u64)>) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        if meta.nlink() > 1 && !seen.insert((meta.dev(), meta.ino())) {
            return 0;
        }
        return meta.blocks() * 512;
    }
    let mut total = meta.blocks() * 512;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            total += walk_size(&entry.path(), seen);
        }
    }
    total
}

// worktree dirs that own empty parents
#[derive(Clone, Debug, Default)]
pub struct Containers {
    pub dirs: Vec<PathBuf>,
    pub relative: Vec<PathBuf>,
}

impl Containers {
    // true when dir holds worktrees
    pub fn holds(&self, dir: &Path, repo: &Path) -> bool {
        if dir.file_name().is_some_and(|n| n == "worktrees") {
            return true;
        }
        if self.dirs.iter().any(|d| d == dir) {
            return true;
        }
        self.relative
            .iter()
            .any(|rel| normalize(&repo.join(rel)) == dir)
    }
}

// resolve . and .. without touching the filesystem
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

// remove a worktree and empty parents
pub fn remove(wt: &Worktree, force: bool, containers: &Containers) -> Result<(), String> {
    if wt.state == State::Broken {
        return remove_broken(wt, force, containers);
    }
    git_remove(wt, force, containers)
}

// git worktree remove, then empty parents
fn git_remove(wt: &Worktree, force: bool, containers: &Containers) -> Result<(), String> {
    let mut cmd = git(&wt.repo_path);
    cmd.args(["worktree", "remove"]);
    if force {
        cmd.arg("--force");
        if wt.locked.is_some() {
            cmd.arg("--force");
        }
    }
    cmd.arg(&wt.path);
    run(&mut cmd)?;
    remove_empty_parents(&wt.path, &wt.repo_path, containers);
    Ok(())
}

// delete a broken dir, then its registry entry
fn remove_broken(wt: &Worktree, force: bool, containers: &Containers) -> Result<(), String> {
    if !force {
        return Err("broken worktree: force is required".to_string());
    }
    check_broken_path(wt)?;
    if fs::symlink_metadata(wt.path.join(".git")).is_ok() {
        return git_remove(wt, true, containers);
    }
    if wt.locked.is_some() {
        return Err("broken worktree is locked: unlock it first".to_string());
    }
    fs::remove_dir_all(&wt.path)
        .map_err(|e| format!("cannot delete {}: {e}", wt.path.display()))?;
    git_remove(wt, false, containers)
}

// guards before deleting a broken dir
fn check_broken_path(wt: &Worktree) -> Result<(), String> {
    let path = wt.path.as_path();
    let shown = path.display();
    let meta = fs::symlink_metadata(path).map_err(|e| format!("cannot read {shown}: {e}"))?;
    if !meta.file_type().is_dir() {
        return Err(format!("refusing to delete {shown}: not a real directory"));
    }
    let normal = path
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .count();
    if !path.is_absolute() || normal < 3 {
        return Err(format!("refusing to delete {shown}: path too short"));
    }
    if std::env::var_os("HOME").is_some_and(|home| Path::new(&home) == path) {
        return Err(format!("refusing to delete {shown}: it is the home dir"));
    }
    if wt.repo_path.starts_with(path) {
        return Err(format!("refusing to delete {shown}: it contains the repo"));
    }
    Ok(())
}

// remove empty dirs below a worktrees container
pub fn remove_empty_parents(path: &Path, repo: &Path, containers: &Containers) {
    let mut dir = path.parent();
    while let Some(d) = dir {
        let below_container = d.ancestors().skip(1).any(|a| containers.holds(a, repo));
        if containers.holds(d, repo) || !below_container || !is_empty_dir(d) {
            break;
        }
        if fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

// dir without entries
fn is_empty_dir(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_none())
}

// fetch all repos with origin, returns (failed, total)
pub fn fetch_all(repos: &[PathBuf]) -> (usize, usize) {
    let with_origin: Vec<&Path> = repos
        .iter()
        .map(PathBuf::as_path)
        .filter(|repo| run(git(repo).args(["remote", "get-url", "origin"])).is_ok())
        .collect();
    let total = with_origin.len();
    let failed = thread::scope(|s| {
        let handles: Vec<_> = with_origin
            .iter()
            .map(|repo| s.spawn(move || fetch_one(repo)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or(false))
            .filter(|ok| !ok)
            .count()
    });
    (failed, total)
}

// fetch one repo without prompts
fn fetch_one(repo: &Path) -> bool {
    let ssh = std::env::var("GIT_SSH_COMMAND")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            run(git(repo).args(["config", "--get", "core.sshCommand"]))
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        })
        .unwrap_or_else(|| "ssh".to_string());
    let ssh = format!("{ssh} -o BatchMode=yes -o ConnectTimeout=10");
    run(git(repo)
        .env("GIT_SSH_COMMAND", ssh)
        .args(["fetch", "--prune", "--quiet", "origin"]))
    .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_entries() {
        let text = "worktree /r/main\nHEAD aaa\nbranch refs/heads/main\n\n\
            worktree /r/bare\nHEAD bbb\nbare\n\n\
            worktree /r/feat\nHEAD ccc\nbranch refs/heads/feat/x\nlocked busy now\n\n\
            worktree /r/det\nHEAD ddd\ndetached\nprunable gitdir file points to non-existent location\n";
        let entries = parse_porcelain(text);
        assert_eq!(entries.len(), 4);
        assert!(entries[1].bare);
        assert_eq!(entries[2].branch.as_deref(), Some("feat/x"));
        assert_eq!(entries[2].locked.as_deref(), Some("busy now"));
        assert!(entries[3].detached);
        assert!(entries[3].branch.is_none());
        assert_eq!(
            entries[3].prunable.as_deref(),
            Some("gitdir file points to non-existent location")
        );
    }

    #[test]
    fn porcelain_bare_keywords() {
        let entries = parse_porcelain("worktree /r/x\nHEAD aaa\nlocked\nprunable\n");
        assert_eq!(entries[0].locked.as_deref(), Some(""));
        assert_eq!(entries[0].prunable.as_deref(), Some(""));
    }

    #[test]
    fn parents_removed_below_worktrees_only() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let worktrees = base.join("worktrees");
        let wt = worktrees.join("aws").join("x").join("aws");
        fs::create_dir_all(&wt).unwrap();
        fs::remove_dir(&wt).unwrap();
        remove_empty_parents(&wt, &base, &Containers::default());
        assert!(!worktrees.join("aws").exists());
        assert!(worktrees.exists());

        let keep = worktrees.join("repo").join("y");
        fs::create_dir_all(&keep).unwrap();
        fs::write(worktrees.join("repo").join("file"), "x").unwrap();
        remove_empty_parents(&keep.join("gone"), &base, &Containers::default());
        assert!(worktrees.join("repo").join("file").exists());
        assert!(!keep.exists());

        let outside = base.join("other").join("empty");
        fs::create_dir_all(&outside).unwrap();
        remove_empty_parents(&outside.join("gone"), &base, &Containers::default());
        assert!(outside.exists());
    }

    #[test]
    fn parents_removed_below_listed_dir() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let ws = base.join("ws");
        let kept = ws.join("repo").join("x").join("gone");
        fs::create_dir_all(ws.join("repo").join("x")).unwrap();
        let containers = Containers {
            dirs: vec![ws.clone()],
            relative: Vec::new(),
        };
        remove_empty_parents(&kept, &base.join("elsewhere"), &containers);
        assert!(!ws.join("repo").exists());
        assert!(ws.exists());
    }

    #[test]
    fn parents_removed_below_relative_container() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let repo = base.join("clones").join("repo");
        let wt = base.join("clones").join("wt");
        let removed = wt.join("repo").join("br").join("repo");
        fs::create_dir_all(wt.join("repo").join("br")).unwrap();
        fs::create_dir_all(repo.clone()).unwrap();
        let containers = Containers {
            dirs: Vec::new(),
            relative: vec![PathBuf::from("../wt")],
        };
        remove_empty_parents(&removed, &repo, &containers);
        assert!(!wt.join("repo").exists());
        assert!(wt.exists());
        assert!(base.join("clones").exists());
    }

    #[test]
    fn nothing_removed_outside_containers() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let dir = base.join("other").join("empty");
        fs::create_dir_all(&dir).unwrap();
        remove_empty_parents(&dir.join("gone"), &base, &Containers::default());
        assert!(dir.exists());
    }

    #[test]
    fn base_ref_reads_files_without_git() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path().join("r");
        fs::create_dir_all(repo.join(".git/refs/remotes/origin")).unwrap();
        fs::write(
            repo.join(".git/refs/remotes/origin/HEAD"),
            "ref: refs/remotes/origin/main\n",
        )
        .unwrap();
        assert_eq!(base_ref(&repo).as_deref(), Some("origin/main"));

        let packed = tmp.path().join("p");
        fs::create_dir_all(packed.join(".git")).unwrap();
        fs::write(
            packed.join(".git/packed-refs"),
            "# pack-refs\nabc refs/remotes/origin/master\n",
        )
        .unwrap();
        assert_eq!(base_ref(&packed).as_deref(), Some("origin/master"));

        let empty = tmp.path().join("e");
        fs::create_dir_all(empty.join(".git")).unwrap();
        assert_eq!(base_ref(&empty), None);
    }

    #[test]
    fn failed_counts_mean_no_usable_base() {
        assert!(base_unusable(Some("origin/main"), None));
        assert!(base_unusable(None, Some((0, 1))));
        assert!(!base_unusable(Some("origin/main"), Some((0, 1))));
    }
}
