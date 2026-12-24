use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

use gitidy::branch::{self, BranchState, Gh, GhFacts};
use gitidy::repo::{self, Origin, Problem, RepoGh, RepoRef};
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

// GitHub origin url of the fixtures
const ORIGIN: &str = "git@github.com:o/r.git";

// temp root with a home dir and one clone
struct Fixture {
    _tmp: TempDir,
    root: PathBuf,
    home: PathBuf,
    repo: PathBuf,
}

// clone pushed to a bare remote, origin then set to GitHub
fn fixture() -> Fixture {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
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
    let repo = root.join("Git").join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(
        &repo,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    commit(&repo, "base.txt", "base\n", "base");
    git(&repo, &["push", "-q", "-u", "origin", "main"]);
    git(&repo, &["remote", "set-url", "origin", ORIGIN]);
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    Fixture {
        _tmp: tmp,
        root,
        home,
        repo,
    }
}

// clone with a GitHub origin and no commit pushed, base is local main
fn local_only() -> Fixture {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let repo = root.join("Git").join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["remote", "add", "origin", ORIGIN]);
    commit(&repo, "base.txt", "base\n", "base");
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    Fixture {
        _tmp: tmp,
        root,
        home,
        repo,
    }
}

// GitHub facts that say nothing is on GitHub
fn not_on_github(pr_has_tip: bool) -> Gh {
    Gh::Known(GhFacts {
        remote_exists: false,
        remote_has_tip: false,
        merged_pr_has_tip: false,
        pr_has_tip,
        other_branch_has_tip: false,
        pr: None,
    })
}

#[test]
fn clean_pushed_clone_is_merged_and_listed() {
    let f = fixture();
    let r = repo::load_one(&f.repo);
    assert_eq!(
        r.origin,
        Origin::GitHub {
            owner: "o".to_string(),
            name: "r".to_string(),
            url: ORIGIN.to_string(),
        }
    );
    let main = r
        .branches
        .iter()
        .find(|b| b.name == "main")
        .expect("main row");
    assert_eq!(main.state, BranchState::Merged);
    assert_eq!((r.dirty, r.stashes, r.worktrees), (0, 0, 0));
    assert_eq!(r.head.as_deref(), Some("main"));
    assert!(r.updated.is_some());
    assert_eq!(r.gh, RepoGh::Loading);
}

#[test]
fn local_commit_ahead_of_origin_is_unpushed() {
    let f = fixture();
    commit(&f.repo, "local.txt", "x\n", "local only");
    let mut r = repo::load_one(&f.repo);
    r.gh = RepoGh::Known { archived: false };
    let main = r
        .branches
        .iter()
        .find(|b| b.name == "main")
        .unwrap()
        .clone();
    assert_ne!(main.state, BranchState::Merged);
    assert_eq!(main.local.unpushed, 1);
    let rows = r.branches.iter_mut().find(|b| b.name == "main").unwrap();
    branch::set_gh(rows, not_on_github(false));
    assert!(r.problems().contains(&Problem::Branches(1)));
}

#[test]
fn local_base_branch_is_checked_against_github() {
    let f = local_only();
    git(&f.repo, &["checkout", "-q", "-b", "feat"]);
    commit(&f.repo, "feat.txt", "f\n", "feat");
    git(&f.repo, &["checkout", "-q", "main"]);
    git(&f.repo, &["merge", "-q", "--ff-only", "feat"]);

    let mut r = repo::load_one(&f.repo);
    r.gh = RepoGh::Known { archived: false };
    let main = r
        .branches
        .iter()
        .find(|b| b.name == "main")
        .expect("default branch row");
    assert_eq!(main.local.ahead, None);
    let feat = r.branches.iter().find(|b| b.name == "feat").unwrap();
    assert_eq!(feat.state, BranchState::Merged);

    for b in r.branches.iter_mut() {
        branch::set_gh(b, not_on_github(false));
    }
    assert!(!r.safe());
    assert_eq!(r.problems(), vec![Problem::Branches(1)]);
}

#[test]
fn untracked_file_counts_as_dirty() {
    let f = fixture();
    fs::write(f.repo.join("u.txt"), "x\n").unwrap();
    let r = repo::load_one(&f.repo);
    assert_eq!(r.dirty, 1);
}

#[test]
fn ignored_file_is_listed_but_not_dirty() {
    let f = fixture();
    commit(&f.repo, ".gitignore", ".env\n", "ignore");
    fs::write(f.repo.join(".env"), "secret\n").unwrap();
    let r = repo::load_one(&f.repo);
    assert_eq!(r.dirty, 0);
    assert_eq!(r.ignored, vec![".env".to_string()]);
}

#[test]
fn stash_linked_worktree_and_detached_head_are_counted() {
    let f = fixture();
    fs::write(f.repo.join("base.txt"), "changed\n").unwrap();
    git(&f.repo, &["stash", "-q"]);
    assert_eq!(repo::load_one(&f.repo).stashes, 1);

    let g = fixture();
    git(
        &g.repo,
        &[
            "worktree",
            "add",
            "-q",
            g.root.join("wt").to_str().unwrap(),
            "-b",
            "wtb",
        ],
    );
    assert_eq!(repo::load_one(&g.repo).worktrees, 1);

    let h = fixture();
    git(&h.repo, &["checkout", "-q", "--detach"]);
    commit(&h.repo, "d.txt", "d\n", "detached commit");
    let r = repo::load_one(&h.repo);
    assert_eq!(r.head, None);
    assert_eq!(r.detached_unpushed, 1);
}

#[test]
fn load_branches_still_skips_default_branch() {
    let f = fixture();
    let rows = branch::load_branches(std::slice::from_ref(&f.repo));
    assert!(rows.iter().all(|b| b.name != "main"));
}

#[test]
fn safe_delete_removes_dir_and_logs_one_line() {
    let f = fixture();
    let item = repo::load_one(&f.repo).repo_ref();
    let log = f.root.join("state").join("deleted-repos.log");
    repo::delete_repo(&item, false, Some(&f.home), Some(&log)).unwrap();
    assert!(!f.repo.exists());
    let text = fs::read_to_string(&log).unwrap();
    assert_eq!(text.lines().count(), 1);
    assert!(text.contains(&f.repo.display().to_string()), "{text}");
    assert!(text.contains(ORIGIN), "{text}");
    assert!(text.contains(&item.head_sha), "{text}");
}

#[test]
fn delete_refuses_when_repo_changed_after_scan() {
    let changed = "repo changed since the scan: rescan".to_string();
    let home = Path::new("/nonexistent-home");

    let f = fixture();
    let item = repo::load_one(&f.repo).repo_ref();
    fs::write(f.repo.join("untracked.txt"), "x\n").unwrap();
    assert_eq!(
        repo::delete_repo(&item, false, Some(home), None),
        Err(changed.clone())
    );
    assert!(f.repo.exists());

    let g = fixture();
    let item = repo::load_one(&g.repo).repo_ref();
    fs::write(g.repo.join("base.txt"), "changed\n").unwrap();
    git(&g.repo, &["stash", "-q"]);
    assert_eq!(
        repo::delete_repo(&item, false, Some(home), None),
        Err(changed.clone())
    );
    assert!(g.repo.exists());

    let h = fixture();
    let item = repo::load_one(&h.repo).repo_ref();
    commit(&h.repo, "new.txt", "n\n", "moves the tip");
    assert_eq!(
        repo::delete_repo(&item, false, Some(home), None),
        Err(changed.clone())
    );
    assert_eq!(
        repo::delete_repo(&item, true, Some(home), None),
        Err(changed)
    );
    assert!(h.repo.exists());
}

#[test]
fn delete_refuses_with_linked_worktree_even_when_forced() {
    let f = fixture();
    let item = repo::load_one(&f.repo).repo_ref();
    git(
        &f.repo,
        &[
            "worktree",
            "add",
            "-q",
            f.root.join("wt").to_str().unwrap(),
            "-b",
            "wtb",
        ],
    );
    let want = Err("the repo has linked worktrees: remove them first".to_string());
    assert_eq!(repo::delete_repo(&item, false, Some(&f.home), None), want);
    assert_eq!(repo::delete_repo(&item, true, Some(&f.home), None), want);
    assert!(f.repo.exists());
}

#[test]
fn guards_refuse_home_worktree_and_symlink() {
    let f = fixture();
    let item = repo::load_one(&f.repo).repo_ref();
    let err = repo::delete_repo(&item, true, Some(&f.repo), None).unwrap_err();
    assert!(err.contains("it is the home dir"), "{err}");
    assert!(f.repo.exists());

    let wt = f.root.join("wt");
    git(
        &f.repo,
        &["worktree", "add", "-q", wt.to_str().unwrap(), "-b", "wtb"],
    );
    let fake = RepoRef {
        path: wt.clone(),
        tips: Vec::new(),
        head_sha: String::new(),
        origin_url: None,
    };
    let err = repo::delete_repo(&fake, true, Some(&f.home), None).unwrap_err();
    assert!(err.contains("not a main repo"), "{err}");
    assert!(wt.exists());

    let link = f.root.join("link");
    symlink(&f.repo, &link).unwrap();
    let fake = RepoRef {
        path: link.clone(),
        tips: Vec::new(),
        head_sha: String::new(),
        origin_url: None,
    };
    let err = repo::delete_repo(&fake, true, Some(&f.home), None).unwrap_err();
    assert!(err.contains("not a real directory"), "{err}");
    assert!(f.repo.exists());
}

#[test]
fn forced_delete_of_dirty_repo_with_same_tips_works() {
    let f = fixture();
    let item = repo::load_one(&f.repo).repo_ref();
    fs::write(f.repo.join("untracked.txt"), "x\n").unwrap();
    repo::delete_repo(&item, true, Some(&f.home), None).unwrap();
    assert!(!f.repo.exists());
}

#[test]
fn unreadable_repo_state_fails_closed() {
    let f = fixture();
    fs::write(f.repo.join(".git").join("HEAD"), "garbage\n").unwrap();
    let r = repo::load_one(&f.repo);
    assert!(r.scan_failed);
    assert!(!r.safe());
    let item = RepoRef {
        path: f.repo.clone(),
        tips: Vec::new(),
        head_sha: String::new(),
        origin_url: None,
    };
    for force in [false, true] {
        let err = repo::delete_repo(&item, force, Some(&f.home), None).unwrap_err();
        assert_eq!(err, "cannot read the repo state: rescan");
    }
    assert!(f.repo.exists());
}
