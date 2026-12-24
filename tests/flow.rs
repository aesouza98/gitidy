use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use gitidy::git;
use gitidy::model::{State, Worktree};
use gitidy::scan;
use tempfile::TempDir;

// run git with fixed identity, panic on failure
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

// write a file and commit it
fn commit(dir: &Path, file: &str, content: &str, message: &str) {
    fs::write(dir.join(file), content).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
}

// bare origin, repo with one pushed commit
struct Fixture {
    _tmp: TempDir,
    _outside: TempDir,
    root: PathBuf,
    origin: PathBuf,
    repo: PathBuf,
    outside: PathBuf,
}

fn fixture() -> Fixture {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let outside_tmp = TempDir::new().unwrap();
    let outside = outside_tmp.path().canonicalize().unwrap();
    let origin = root.join("origin.git");
    git(
        &root,
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            origin.to_str().unwrap(),
        ],
    );
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(
        &repo,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    commit(&repo, "base.txt", "base\n", "base");
    git(&repo, &["push", "-q", "-u", "origin", "main"]);
    Fixture {
        _tmp: tmp,
        _outside: outside_tmp,
        root,
        origin,
        repo,
        outside,
    }
}

// linked worktree at root/worktrees/repo/<name>/repo
fn add_worktree(f: &Fixture, name: &str) -> PathBuf {
    let path = f
        .root
        .join("worktrees")
        .join("repo")
        .join(name)
        .join("repo");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    git(
        &f.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            name,
            path.to_str().unwrap(),
            "main",
        ],
    );
    path
}

// worktrees of a repo
fn load(repo: &Path) -> Vec<Worktree> {
    git::load_worktrees(&[repo.to_path_buf()])
}

// row by branch name
fn by_branch<'a>(rows: &'a [Worktree], name: &str) -> &'a Worktree {
    rows.iter()
        .find(|r| r.branch.as_deref() == Some(name))
        .unwrap_or_else(|| panic!("no row for {name}"))
}

// row by path
fn by_path<'a>(rows: &'a [Worktree], path: &Path) -> &'a Worktree {
    rows.iter()
        .find(|r| r.path == path)
        .unwrap_or_else(|| panic!("no row for {}", path.display()))
}

#[test]
fn states_and_flags() {
    let f = fixture();
    let merged = add_worktree(&f, "merged");
    let squashed = add_worktree(&f, "squashed");
    let ahead = add_worktree(&f, "ahead");
    add_worktree(&f, "new");
    let dirty = add_worktree(&f, "dirty");
    let gone = add_worktree(&f, "gone");
    let missing = add_worktree(&f, "missing");
    let outside = f.outside.join("outside");
    git(
        &f.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "outside",
            outside.to_str().unwrap(),
            "main",
        ],
    );

    // merged: fast-forward main and push
    commit(&merged, "m.txt", "m\n", "merged work");
    git(&f.repo, &["merge", "-q", "--ff-only", "merged"]);
    git(&f.repo, &["push", "-q", "origin", "main"]);

    // squashed: two commits, squash into main
    commit(&squashed, "s.txt", "one\n", "s1");
    commit(&squashed, "s.txt", "one\ntwo\n", "s2");
    git(&f.repo, &["merge", "-q", "--squash", "squashed"]);
    git(&f.repo, &["commit", "-q", "-m", "squash"]);
    git(&f.repo, &["push", "-q", "origin", "main"]);

    // ahead: one unpushed commit
    commit(&ahead, "a.txt", "a\n", "ahead work");

    // dirty: untracked file
    fs::write(dirty.join("u.txt"), "x").unwrap();

    // gone: pushed, then remote branch deleted
    commit(&gone, "g.txt", "g\n", "gone work");
    git(&gone, &["push", "-q", "-u", "origin", "gone"]);
    git(&f.repo, &["push", "-q", "origin", "--delete", "gone"]);
    git(&f.repo, &["fetch", "-q", "--prune", "origin"]);

    // missing: directory removed
    fs::remove_dir_all(&missing).unwrap();

    let rows = load(&f.repo);
    assert_eq!(rows.len(), 8);

    let m = by_branch(&rows, "merged");
    assert_eq!(m.state, State::Merged);
    assert_eq!(m.base.as_deref(), Some("origin/main"));
    assert_eq!(m.ahead, 0);

    assert_eq!(by_branch(&rows, "squashed").state, State::Squashed);

    let a = by_branch(&rows, "ahead");
    assert_eq!(a.state, State::Ahead);
    assert_eq!(a.ahead, 1);
    assert_eq!(a.changed, 1);

    assert_eq!(by_branch(&rows, "new").state, State::New);

    let d = by_branch(&rows, "dirty");
    assert_eq!(d.dirty, 1);
    let head_time: u64 = git(&dirty, &["log", "-1", "--format=%ct"])
        .trim()
        .parse()
        .unwrap();
    assert!(d.updated.unwrap() >= UNIX_EPOCH + Duration::from_secs(head_time));

    assert_eq!(by_branch(&rows, "gone").state, State::RemoteGone);

    let mi = by_branch(&rows, "missing");
    assert_eq!(mi.state, State::Missing);
    assert_eq!(mi.dirty, 0);
    assert!(mi.size.is_none());

    assert_eq!(by_path(&rows, &outside).state, State::New);
    assert_eq!(by_path(&rows, &ahead).repo_name, "repo");
}

#[test]
fn scan_finds_worktrees_of_outside_repo() {
    let f = fixture();
    let scan_root = f.root.join("scanroot");
    let only = scan_root.join("only");
    fs::create_dir_all(&scan_root).unwrap();
    git(
        &f.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "only",
            only.to_str().unwrap(),
            "main",
        ],
    );

    let repos = scan::discover(std::slice::from_ref(&scan_root), 6);
    assert_eq!(repos, vec![f.repo.clone()]);

    let rows = gitidy::load_rows(&[scan_root], 6);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].path, only);
}

#[test]
fn scan_leaves_repos_unchanged() {
    let f = fixture();
    let wt = add_worktree(&f, "x");
    commit(&wt, "x.txt", "x\n", "x work");
    let repo_before = git(&f.repo, &["count-objects", "-v"]);
    let origin_before = git(&f.origin, &["count-objects", "-v"]);

    let rows = gitidy::load_rows(std::slice::from_ref(&f.root), 6);
    assert!(!rows.is_empty());

    assert_eq!(git(&f.repo, &["count-objects", "-v"]), repo_before);
    assert_eq!(git(&f.origin, &["count-objects", "-v"]), origin_before);
}

#[test]
fn remove_clean_worktree_cleans_parents() {
    let f = fixture();
    let path = f.root.join("worktrees").join("repo").join("x").join("repo");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    git(
        &f.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "x",
            path.to_str().unwrap(),
            "main",
        ],
    );
    let row = by_path(&load(&f.repo), &path).clone();

    git::remove(&row, false, &git::Containers::default()).unwrap();

    assert!(!path.exists());
    assert!(!f.root.join("worktrees").join("repo").join("x").exists());
    assert!(!f.root.join("worktrees").join("repo").exists());
    assert!(f.root.join("worktrees").exists());
    let list = git(&f.repo, &["worktree", "list", "--porcelain"]);
    assert!(!list.contains(path.to_str().unwrap()));
    assert!(f.repo.join(".git").is_dir());
    assert!(f.origin.is_dir());
}

#[test]
fn remove_dirty_needs_force() {
    let f = fixture();
    let path = add_worktree(&f, "d");
    fs::write(path.join("u.txt"), "x").unwrap();
    let row = by_path(&load(&f.repo), &path).clone();

    assert!(git::remove(&row, false, &git::Containers::default()).is_err());
    assert!(path.exists());

    git::remove(&row, true, &git::Containers::default()).unwrap();
    assert!(!path.exists());
    let list = git(&f.repo, &["worktree", "list", "--porcelain"]);
    assert!(!list.contains(path.to_str().unwrap()));
}

#[test]
fn remove_missing_worktree() {
    let f = fixture();
    let path = add_worktree(&f, "m");
    fs::remove_dir_all(&path).unwrap();
    let row = by_path(&load(&f.repo), &path).clone();
    assert_eq!(row.state, State::Missing);

    git::remove(&row, false, &git::Containers::default()).unwrap();

    let list = git(&f.repo, &["worktree", "list", "--porcelain"]);
    assert!(!list.contains(path.to_str().unwrap()));
    assert!(
        git(&f.repo, &["branch", "--list", "m"])
            .lines()
            .any(|l| l.trim() == "m")
    );
}

#[test]
fn fetch_counts_only_repos_with_origin() {
    let f = fixture();
    let other = f.root.join("no-remote");
    fs::create_dir_all(&other).unwrap();
    git(&other, &["init", "-q", "-b", "main"]);

    let (failed, total) = git::fetch_all(&[f.repo.clone(), other]);
    assert_eq!((failed, total), (0, 1));
}

// worktree list of the repo
fn registry(f: &Fixture) -> String {
    git(&f.repo, &["worktree", "list", "--porcelain"])
}

// row built by hand, for guard tests
fn manual_row(path: PathBuf, repo: &Path) -> Worktree {
    Worktree {
        path,
        repo_path: repo.to_path_buf(),
        repo_name: "repo".to_string(),
        branch: Some("x".to_string()),
        head: "abc1234".to_string(),
        subject: String::new(),
        base: None,
        ahead: 0,
        behind: 0,
        state: State::Broken,
        dirty: 0,
        changed: 0,
        locked: None,
        updated: None,
        size: None,
        info: gitidy::model::BranchInfo::Loading,
    }
}

#[test]
fn broken_worktree_is_removed_with_force() {
    let f = fixture();
    let broken = add_worktree(&f, "b");
    fs::write(broken.join("data.txt"), "x".repeat(4096)).unwrap();
    fs::remove_file(broken.join(".git")).unwrap();
    let ok = add_worktree(&f, "ok");
    let missing = add_worktree(&f, "m");
    fs::remove_dir_all(&missing).unwrap();

    let rows = load(&f.repo);
    let row = by_path(&rows, &broken).clone();
    assert_eq!(row.state, State::Broken);
    assert!(git::dir_size(&broken) > 0);
    assert_eq!(by_path(&rows, &missing).state, State::Missing);

    assert!(git::remove(&row, false, &git::Containers::default()).is_err());
    assert!(broken.join("data.txt").exists());
    assert!(registry(&f).contains(broken.to_str().unwrap()));

    git::remove(&row, true, &git::Containers::default()).unwrap();
    assert!(!broken.exists());
    let list = registry(&f);
    assert!(!list.contains(broken.to_str().unwrap()));
    assert!(list.contains(ok.to_str().unwrap()));
    assert!(list.contains(missing.to_str().unwrap()));
}

#[test]
fn broken_guard_refuses_symlink() {
    let f = fixture();
    let target = f.root.join("target-dir");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("keep.txt"), "k").unwrap();
    let link = f
        .root
        .join("worktrees")
        .join("repo")
        .join("link")
        .join("repo");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let row = manual_row(link.clone(), &f.repo);
    assert!(git::remove(&row, true, &git::Containers::default()).is_err());
    assert!(target.join("keep.txt").exists());
    assert!(link.symlink_metadata().is_ok());
}

#[test]
fn broken_guard_refuses_ancestor_of_repo() {
    let f = fixture();
    let row = manual_row(f.root.clone(), &f.repo);
    assert!(git::remove(&row, true, &git::Containers::default()).is_err());
    assert!(f.repo.join("base.txt").exists());
    assert!(f.origin.is_dir());
}

#[test]
fn bulk_remove_refuses_worktree_dirty_after_scan() {
    let f = fixture();
    let path = add_worktree(&f, "bulk");
    let row = by_path(&load(&f.repo), &path).clone();
    fs::write(path.join("u.txt"), "x").unwrap();

    assert!(git::remove(&row, false, &git::Containers::default()).is_err());
    assert!(path.exists());
}
