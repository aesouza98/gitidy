use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use gitidy::branch::{Branch, BranchState, Gh, delete_branch, load_branches, set_gh};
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

// bare origin and repo with one pushed commit
struct Fixture {
    _tmp: TempDir,
    root: PathBuf,
    origin: PathBuf,
    repo: PathBuf,
}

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
        root,
        origin,
        repo,
    }
}

// branch with commits made in a temp worktree, worktree removed after
fn make_branch(f: &Fixture, name: &str, files: &[(&str, &str)], push: bool) {
    let wt = f.root.join("tmp-wt").join(name);
    fs::create_dir_all(wt.parent().unwrap()).unwrap();
    git(
        &f.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            name,
            wt.to_str().unwrap(),
            "main",
        ],
    );
    for (file, content) in files {
        commit(&wt, file, content, "work");
    }
    if push {
        git(&wt, &["push", "-q", "-u", "origin", name]);
    }
    git(&f.repo, &["worktree", "remove", wt.to_str().unwrap()]);
}

// one more commit on an existing branch
fn extra_commit(f: &Fixture, name: &str, file: &str, content: &str) {
    let wt = f.root.join("tmp-extra").join(name);
    fs::create_dir_all(wt.parent().unwrap()).unwrap();
    git(
        &f.repo,
        &["worktree", "add", "-q", wt.to_str().unwrap(), name],
    );
    commit(&wt, file, content, "extra");
    git(&f.repo, &["worktree", "remove", wt.to_str().unwrap()]);
}

// scan with GitHub unavailable
fn load(repo: &Path) -> Vec<Branch> {
    let mut rows = load_branches(&[repo.to_path_buf()]);
    for row in rows.iter_mut() {
        set_gh(row, Gh::Unavailable);
    }
    rows
}

// row by branch name
fn by_name<'a>(rows: &'a [Branch], name: &str) -> &'a Branch {
    rows.iter()
        .find(|b| b.name == name)
        .unwrap_or_else(|| panic!("no row {name}"))
}

#[test]
fn states_of_local_branches() {
    let f = fixture();
    make_branch(&f, "merged", &[("m.txt", "m\n")], false);
    make_branch(
        &f,
        "squashed",
        &[("s.txt", "one\n"), ("s.txt", "one\ntwo\n")],
        false,
    );
    make_branch(&f, "pushed", &[("p.txt", "p\n")], true);
    make_branch(&f, "unpushed", &[("u1.txt", "u\n")], true);
    extra_commit(&f, "unpushed", "u2.txt", "u2\n");
    make_branch(&f, "gone", &[("g.txt", "g\n")], true);
    git(&f.repo, &["push", "-q", "origin", "--delete", "gone"]);
    git(&f.repo, &["fetch", "-q", "--prune", "origin"]);
    make_branch(&f, "local", &[("l.txt", "l\n")], false);

    git(&f.repo, &["merge", "-q", "--ff-only", "merged"]);
    git(&f.repo, &["merge", "-q", "--squash", "squashed"]);
    git(&f.repo, &["commit", "-q", "-m", "squash"]);
    git(&f.repo, &["push", "-q", "origin", "main"]);

    let rows = load(&f.repo);
    assert!(
        rows.iter().all(|b| b.name != "main"),
        "base row must be hidden"
    );
    assert_eq!(by_name(&rows, "merged").state, BranchState::Merged);
    assert!(by_name(&rows, "merged").safe());
    assert_eq!(by_name(&rows, "squashed").state, BranchState::Squashed);
    assert_eq!(by_name(&rows, "pushed").state, BranchState::Pushed);
    assert_eq!(by_name(&rows, "pushed").local.unpushed, 0);
    let unpushed = by_name(&rows, "unpushed");
    assert_eq!(unpushed.state, BranchState::Unpushed);
    assert_eq!(unpushed.local.unpushed, 1);
    assert_eq!(by_name(&rows, "gone").state, BranchState::RemoteGone);
    let local = by_name(&rows, "local");
    assert_eq!(local.state, BranchState::LocalOnly);
    assert_eq!(local.local.unpushed, 1);
    assert!(!local.safe());
}

#[test]
fn checked_out_branches_are_not_safe() {
    let f = fixture();
    let live = f.root.join("live-wt");
    git(
        &f.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "live",
            live.to_str().unwrap(),
            "main",
        ],
    );
    commit(&live, "live.txt", "x\n", "live work");
    git(&f.repo, &["switch", "-q", "-c", "current"]);

    let rows = load(&f.repo);
    let live_row = by_name(&rows, "live");
    assert_eq!(live_row.checked_out.as_deref(), Some(live.as_path()));
    assert!(!live_row.safe());
    let current = by_name(&rows, "current");
    assert_eq!(current.checked_out.as_deref(), Some(f.repo.as_path()));
    assert!(!current.checkout_dirty);
    assert_eq!(current.safe(), current.merged_group());

    fs::write(f.repo.join("base.txt"), "changed\n").unwrap();
    let rows = load(&f.repo);
    let current = by_name(&rows, "current");
    assert!(current.checkout_dirty);
    assert!(!current.safe());
}

#[test]
fn delete_branch_logs_and_removes() {
    let f = fixture();
    make_branch(&f, "del", &[("d.txt", "d\n")], false);
    let tip = git(&f.repo, &["rev-parse", "refs/heads/del"])
        .trim()
        .to_string();
    let log = f.root.join("state").join("deleted.log");

    delete_branch(&f.repo, "del", &tip, None, Some(&log)).unwrap();

    assert!(git(&f.repo, &["branch", "--list", "del"]).trim().is_empty());
    let text = fs::read_to_string(&log).unwrap();
    assert_eq!(text.lines().count(), 1);
    assert!(text.contains(f.repo.to_str().unwrap()));
    assert!(text.contains("\tdel\t"));
    assert!(text.contains(&tip));
}

#[test]
fn delete_branch_refuses_moved_tip() {
    let f = fixture();
    make_branch(&f, "moved", &[("m.txt", "m\n")], false);
    let err = delete_branch(
        &f.repo,
        "moved",
        "0000000000000000000000000000000000000000",
        None,
        None,
    )
    .unwrap_err();
    assert!(err.contains("moved"));
    assert!(
        !git(&f.repo, &["branch", "--list", "moved"])
            .trim()
            .is_empty()
    );
}

#[test]
fn delete_branch_refuses_checked_out() {
    let f = fixture();
    let live = f.root.join("live-wt");
    git(
        &f.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "live",
            live.to_str().unwrap(),
            "main",
        ],
    );
    let tip = git(&f.repo, &["rev-parse", "refs/heads/live"])
        .trim()
        .to_string();

    assert!(delete_branch(&f.repo, "live", &tip, None, None).is_err());
    assert!(
        !git(&f.repo, &["branch", "--list", "live"])
            .trim()
            .is_empty()
    );
}

#[test]
fn scan_leaves_repos_unchanged() {
    let f = fixture();
    make_branch(&f, "a", &[("a.txt", "a\n")], true);
    let objects = git(&f.repo, &["count-objects", "-v"]);
    let refs = git(&f.repo, &["for-each-ref", "refs/heads"]);
    let origin_refs = git(&f.origin, &["for-each-ref"]);

    let _ = load(&f.repo);
    let _ = scan::discover(std::slice::from_ref(&f.root), 6);

    assert_eq!(git(&f.repo, &["count-objects", "-v"]), objects);
    assert_eq!(git(&f.repo, &["for-each-ref", "refs/heads"]), refs);
    assert_eq!(git(&f.origin, &["for-each-ref"]), origin_refs);
    assert!(!refs.is_empty());
}

// old per-branch squash rule, kept as the reference
fn old_squashed(repo: &Path, base: &str, tip: &str) -> bool {
    let mb = git(repo, &["merge-base", base, tip]).trim().to_string();
    let files: Vec<String> = git(repo, &["diff", "--name-only", "-z", &mb, tip])
        .split('\0')
        .filter(|f| !f.is_empty())
        .map(str::to_string)
        .collect();
    if files.is_empty() {
        return true;
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["diff", "--quiet", base, tip, "--"])
        .args(&files)
        .output()
        .unwrap();
    out.status.success()
}

#[test]
fn stacked_branches_count_their_own_commits() {
    let f = fixture();
    make_branch(&f, "stack-a", &[("a1.txt", "a1\n")], false);
    let wt = f.root.join("tmp-stack-b");
    git(
        &f.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "stack-b",
            wt.to_str().unwrap(),
            "stack-a",
        ],
    );
    commit(&wt, "b1.txt", "b1\n", "b1");
    git(&f.repo, &["worktree", "remove", wt.to_str().unwrap()]);

    let rows = load(&f.repo);
    assert_eq!(by_name(&rows, "stack-a").local.unpushed, 1);
    assert_eq!(by_name(&rows, "stack-b").local.unpushed, 2);
    assert_eq!(by_name(&rows, "stack-a").state, BranchState::LocalOnly);
}

#[test]
fn squash_rule_matches_per_branch_diff() {
    let f = fixture();
    make_branch(&f, "sq-other", &[("x.txt", "x\n")], false);
    make_branch(&f, "sq-same", &[("z.txt", "one\n")], false);
    make_branch(&f, "sq-two", &[("p.txt", "1\n"), ("x2.txt", "x\n")], false);

    // squash both into main
    git(&f.repo, &["merge", "-q", "--squash", "sq-other"]);
    git(&f.repo, &["commit", "-q", "-m", "squash other"]);
    git(&f.repo, &["merge", "-q", "--squash", "sq-same"]);
    git(&f.repo, &["commit", "-q", "-m", "squash same"]);
    git(&f.repo, &["merge", "-q", "--squash", "sq-two"]);
    git(&f.repo, &["commit", "-q", "-m", "squash two"]);
    // base changes a different file, and then the same file as sq-same
    commit(&f.repo, "y.txt", "y\n", "other change");
    commit(&f.repo, "z.txt", "two\n", "same file change");
    commit(&f.repo, "p.txt", "2\n", "p change");
    git(&f.repo, &["push", "-q", "origin", "main"]);

    let rows = load(&f.repo);
    let other = by_name(&rows, "sq-other");
    let same = by_name(&rows, "sq-same");
    assert_eq!(other.state, BranchState::Squashed);
    assert_eq!(same.state, BranchState::LocalOnly);
    let two = by_name(&rows, "sq-two");
    assert_ne!(two.state, BranchState::Squashed);
    assert_eq!(
        two.local.squashed,
        old_squashed(&f.repo, "origin/main", &two.tip)
    );
    for branch in [other, same] {
        assert_eq!(
            branch.local.squashed,
            old_squashed(&f.repo, "origin/main", &branch.tip),
            "squash mismatch for {}",
            branch.name
        );
    }
}

#[test]
fn branch_with_merge_commit_is_squashed_by_old_rule() {
    let f = fixture();
    let wt = f.root.join("tmp-mrg");
    git(
        &f.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "mrg",
            wt.to_str().unwrap(),
            "main",
        ],
    );
    commit(&wt, "m1.txt", "m1\n", "m1");
    commit(&f.repo, "base2.txt", "b2\n", "base2");
    git(&f.repo, &["push", "-q", "origin", "main"]);
    git(&wt, &["merge", "-q", "--no-edit", "origin/main"]);
    git(&f.repo, &["worktree", "remove", wt.to_str().unwrap()]);
    git(&f.repo, &["merge", "-q", "--squash", "mrg"]);
    git(&f.repo, &["commit", "-q", "-m", "squash mrg"]);
    git(&f.repo, &["push", "-q", "origin", "main"]);

    let rows = load(&f.repo);
    let mrg = by_name(&rows, "mrg");
    assert_eq!(mrg.state, BranchState::Squashed);
    assert!(mrg.local.squashed);
    assert_eq!(
        mrg.local.squashed,
        old_squashed(&f.repo, "origin/main", &mrg.tip)
    );
}

#[test]
fn change_made_in_merge_commit_is_seen() {
    let f = fixture();
    let wt = f.root.join("tmp-evil");
    git(
        &f.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "evil",
            wt.to_str().unwrap(),
            "main",
        ],
    );
    commit(&wt, "e1.txt", "e1\n", "e1");
    commit(&f.repo, "base2.txt", "b2\n", "base2");
    git(&f.repo, &["push", "-q", "origin", "main"]);
    git(
        &wt,
        &["merge", "-q", "--no-commit", "--no-ff", "origin/main"],
    );
    fs::write(wt.join("evil.txt"), "evil\n").unwrap();
    git(&wt, &["add", "-A"]);
    git(&wt, &["commit", "-q", "-m", "evil merge"]);
    git(&f.repo, &["worktree", "remove", wt.to_str().unwrap()]);

    let rows = load(&f.repo);
    let evil = by_name(&rows, "evil");
    assert_ne!(evil.state, BranchState::Squashed);
    assert!(!evil.local.squashed);
    assert_eq!(
        evil.local.squashed,
        old_squashed(&f.repo, "origin/main", &evil.tip)
    );
}

#[test]
fn missing_origin_head_target_keeps_branches() {
    let f = fixture();
    make_branch(&f, "keep-me", &[("k.txt", "k\n")], false);
    git(
        &f.repo,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/nope",
        ],
    );

    let rows = load(&f.repo);
    let row = by_name(&rows, "keep-me");
    assert_eq!(row.base, None);
}

// current branch name of a repo, None when detached
fn head_of(repo: &Path) -> String {
    git(repo, &["symbolic-ref", "--short", "-q", "HEAD"])
        .trim()
        .to_string()
}

#[test]
fn delete_current_branch_switches_to_default() {
    let f = fixture();
    make_branch(&f, "sw", &[("s.txt", "s\n")], false);
    git(&f.repo, &["switch", "-q", "sw"]);
    let tip = git(&f.repo, &["rev-parse", "refs/heads/sw"])
        .trim()
        .to_string();

    delete_branch(&f.repo, "sw", &tip, Some("main"), None).unwrap();

    assert_eq!(head_of(&f.repo), "main");
    assert!(git(&f.repo, &["branch", "--list", "sw"]).trim().is_empty());
}

#[test]
fn tracked_change_blocks_the_switch() {
    let f = fixture();
    make_branch(&f, "sw", &[("s.txt", "s\n")], false);
    git(&f.repo, &["switch", "-q", "sw"]);
    let tip = git(&f.repo, &["rev-parse", "refs/heads/sw"])
        .trim()
        .to_string();
    fs::write(f.repo.join("s.txt"), "edited\n").unwrap();

    assert!(delete_branch(&f.repo, "sw", &tip, Some("main"), None).is_err());
    assert_eq!(head_of(&f.repo), "sw");
    assert!(!git(&f.repo, &["branch", "--list", "sw"]).trim().is_empty());
}

#[test]
fn untracked_file_does_not_block_the_switch() {
    let f = fixture();
    make_branch(&f, "sw", &[("s.txt", "s\n")], false);
    git(&f.repo, &["switch", "-q", "sw"]);
    let tip = git(&f.repo, &["rev-parse", "refs/heads/sw"])
        .trim()
        .to_string();
    fs::write(f.repo.join("untracked.txt"), "u\n").unwrap();

    delete_branch(&f.repo, "sw", &tip, Some("main"), None).unwrap();
    assert_eq!(head_of(&f.repo), "main");
}

#[test]
fn missing_local_default_is_created_from_origin() {
    let f = fixture();
    make_branch(&f, "sw", &[("s.txt", "s\n")], false);
    git(&f.repo, &["switch", "-q", "-c", "other"]);
    git(&f.repo, &["branch", "-q", "-D", "main"]);
    git(&f.repo, &["switch", "-q", "sw"]);
    let tip = git(&f.repo, &["rev-parse", "refs/heads/sw"])
        .trim()
        .to_string();

    delete_branch(&f.repo, "sw", &tip, Some("main"), None).unwrap();

    assert_eq!(head_of(&f.repo), "main");
    assert!(
        !git(&f.repo, &["branch", "--list", "main"])
            .trim()
            .is_empty()
    );
}

#[test]
fn other_checkout_is_left_alone() {
    let f = fixture();
    make_branch(&f, "sw", &[("s.txt", "s\n")], false);
    git(&f.repo, &["switch", "-q", "-c", "other"]);
    let tip = git(&f.repo, &["rev-parse", "refs/heads/sw"])
        .trim()
        .to_string();

    delete_branch(&f.repo, "sw", &tip, Some("main"), None).unwrap();

    assert_eq!(head_of(&f.repo), "other");
    assert!(git(&f.repo, &["branch", "--list", "sw"]).trim().is_empty());
}

#[test]
fn gc_runs_on_a_repo_and_fails_on_a_plain_dir() {
    let f = fixture();
    gitidy::branch::gc_repo(&f.repo).unwrap();
    let plain = TempDir::new().unwrap();
    assert!(gitidy::branch::gc_repo(plain.path()).is_err());
}

#[test]
fn worktree_info_without_github() {
    let f = fixture();
    let merged = f.root.join("wt-merged");
    git(
        &f.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wm",
            merged.to_str().unwrap(),
            "main",
        ],
    );
    commit(&merged, "wm.txt", "wm\n", "wm work");
    git(&f.repo, &["merge", "-q", "--ff-only", "wm"]);
    git(&f.repo, &["push", "-q", "origin", "main"]);
    let pushed = f.root.join("wt-pushed");
    git(
        &f.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wp",
            pushed.to_str().unwrap(),
            "main",
        ],
    );
    commit(&pushed, "wp.txt", "wp\n", "wp work");
    git(&pushed, &["push", "-q", "-u", "origin", "wp"]);
    let detached = f.root.join("wt-detached");
    git(
        &f.repo,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            detached.to_str().unwrap(),
            "main",
        ],
    );

    let rows = gitidy::git::load_worktrees(std::slice::from_ref(&f.repo));
    let info = gitidy::worktree_info(&rows, false);
    let apply = |path: &Path| {
        let mut row = rows.iter().find(|r| r.path == path).unwrap().clone();
        row.info = info.iter().find(|(p, _)| p == path).unwrap().1.clone();
        row
    };

    let m = apply(&merged);
    assert!(matches!(
        m.info,
        gitidy::model::BranchInfo::Known {
            state: BranchState::Merged,
            gh: Gh::Unavailable,
            ..
        }
    ));
    assert!(m.cleanable());

    let p = apply(&pushed);
    assert!(matches!(
        p.info,
        gitidy::model::BranchInfo::Known {
            state: BranchState::Pushed,
            ..
        }
    ));
    assert!(!p.cleanable());

    assert_eq!(apply(&detached).info, gitidy::model::BranchInfo::Unknown);
}
