use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::branch::{self, Branch, BranchState, Gh, content_safe};
use crate::git::{git, parse_porcelain, run};
use crate::github::parse_origin;
use crate::parallel_map;

// workers for local repo work
const GIT_WORKERS: usize = 16;
// status paths read for the last change
const STATUS_PATHS: usize = 200;

// origin remote of a repo
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    None,
    GitHub {
        owner: String,
        name: String,
        url: String,
    },
    Other(String),
}

// GitHub facts of a repo
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoGh {
    Loading,
    Unavailable,
    Known { archived: bool },
}

// one clone in the Repos tab
#[derive(Debug, Clone)]
pub struct Repo {
    pub path: PathBuf,
    pub name: String,
    pub origin: Origin,
    pub head: Option<String>,
    pub head_sha: String,
    pub head_time: Option<SystemTime>,
    pub updated: Option<SystemTime>,
    pub size: Option<u64>,
    pub dirty: usize,
    pub ignored: Vec<String>,
    pub stashes: usize,
    pub worktrees: usize,
    pub detached_unpushed: u32,
    pub branches: Vec<Branch>,
    pub gh: RepoGh,
    pub scan_failed: bool,
}

// reason a repo is not safe to delete
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    ScanFailed,
    Worktrees(usize),
    NoRemote,
    NotGitHub,
    Unverified,
    Checking,
    Branches(usize),
    Detached(u32),
    Dirty(usize),
    Stashes(usize),
}

// repo named in a delete request
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRef {
    pub path: PathBuf,
    pub tips: Vec<(String, String)>,
    pub head_sha: String,
    pub origin_url: Option<String>,
}

impl Problem {
    // short text for the status column
    pub fn short(self) -> String {
        match self {
            Problem::ScanFailed => "scan failed".to_string(),
            Problem::Worktrees(n) => format!("{n} {}", plural(n, "worktree", "worktrees")),
            Problem::NoRemote => "no remote".to_string(),
            Problem::NotGitHub => "not github".to_string(),
            Problem::Unverified => "unverified".to_string(),
            Problem::Checking => "checking".to_string(),
            Problem::Branches(n) => format!("{n} unpushed"),
            Problem::Detached(n) => format!("detached +{n}"),
            Problem::Dirty(n) => format!("+{n} dirty"),
            Problem::Stashes(n) => format!("{n} {}", plural(n, "stash", "stashes")),
        }
    }

    // full sentence for the pop-up
    pub fn line(self) -> String {
        match self {
            Problem::ScanFailed => "gitidy could not read the repo state.".to_string(),
            Problem::Worktrees(n) => match n {
                1 => "1 linked worktree uses this repo.".to_string(),
                _ => format!("{n} linked worktrees use this repo."),
            },
            Problem::NoRemote => "The repo has no remote.".to_string(),
            Problem::NotGitHub => "The remote is not GitHub. gitidy cannot verify it.".to_string(),
            Problem::Unverified => {
                "Not verified on GitHub. Remote status is from the last fetch.".to_string()
            }
            Problem::Checking => "GitHub status is still loading.".to_string(),
            Problem::Branches(n) => match n {
                1 => "1 branch has commits that are not on GitHub.".to_string(),
                _ => format!("{n} branches have commits that are not on GitHub."),
            },
            Problem::Detached(n) => {
                format!("The detached HEAD has {n} commits that are on no branch and no remote.")
            }
            Problem::Dirty(n) => match n {
                1 => "1 file has uncommitted changes or is untracked.".to_string(),
                _ => format!("{n} files have uncommitted changes or are untracked."),
            },
            Problem::Stashes(n) => match n {
                1 => "1 stash exists only on this machine.".to_string(),
                _ => format!("{n} stashes exist only on this machine."),
            },
        }
    }
}

// singular or plural word
fn plural(n: usize, one: &'static str, many: &'static str) -> &'static str {
    if n == 1 { one } else { many }
}

impl Repo {
    // true when the branch holds commits that GitHub does not have
    fn branch_problem(&self, b: &Branch) -> bool {
        match (&b.gh, &self.gh) {
            (Gh::Known(facts), _) => {
                !(content_safe(b.state, &b.gh) || facts.pr_has_tip || facts.other_branch_has_tip)
            }
            (_, RepoGh::Known { .. }) => !content_safe(b.state, &b.gh),
            _ => matches!(
                b.state,
                BranchState::Unpushed | BranchState::RemoteGone | BranchState::LocalOnly
            ),
        }
    }

    // branches that are not on GitHub
    pub fn problem_branches(&self) -> Vec<&Branch> {
        self.branches
            .iter()
            .filter(|b| self.branch_problem(b))
            .collect()
    }

    // every reason the repo is not safe, in display order
    pub fn problems(&self) -> Vec<Problem> {
        let mut out = Vec::new();
        if self.scan_failed {
            out.push(Problem::ScanFailed);
        }
        if self.worktrees > 0 {
            out.push(Problem::Worktrees(self.worktrees));
        }
        match &self.origin {
            Origin::None => out.push(Problem::NoRemote),
            Origin::Other(_) => out.push(Problem::NotGitHub),
            Origin::GitHub { .. } => match self.gh {
                RepoGh::Loading => out.push(Problem::Checking),
                RepoGh::Unavailable => out.push(Problem::Unverified),
                RepoGh::Known { .. } => {}
            },
        }
        let branches = self.problem_branches().len();
        if branches > 0 && self.gh != RepoGh::Loading {
            out.push(Problem::Branches(branches));
        }
        if self.detached_unpushed > 0 {
            out.push(Problem::Detached(self.detached_unpushed));
        }
        if self.dirty > 0 {
            out.push(Problem::Dirty(self.dirty));
        }
        if self.stashes > 0 {
            out.push(Problem::Stashes(self.stashes));
        }
        out
    }

    // no problem at all
    pub fn safe(&self) -> bool {
        self.problems().is_empty()
    }

    // no linked worktree uses the repo
    pub fn deletable(&self) -> bool {
        self.worktrees == 0
    }

    // status column text
    pub fn status_text(&self) -> String {
        if self.safe() {
            return match self.gh {
                RepoGh::Known { archived: true } => "on github (archived)".to_string(),
                _ => "on github".to_string(),
            };
        }
        self.problems()
            .into_iter()
            .map(Problem::short)
            .collect::<Vec<_>>()
            .join(" ")
    }

    // refs and head of the repo for a delete request
    pub fn repo_ref(&self) -> RepoRef {
        let mut tips: Vec<(String, String)> = self
            .branches
            .iter()
            .map(|b| (b.name.clone(), b.tip.clone()))
            .collect();
        tips.sort();
        let origin_url = match &self.origin {
            Origin::None => None,
            Origin::GitHub { url, .. } | Origin::Other(url) => Some(url.clone()),
        };
        RepoRef {
            path: self.path.clone(),
            tips,
            head_sha: self.head_sha.clone(),
            origin_url,
        }
    }
}

// local facts of many repos, sixteen workers
pub fn load_repos(paths: &[PathBuf]) -> Vec<Repo> {
    parallel_map(paths.to_vec(), GIT_WORKERS, |path| load_one(&path))
}

// unix time of a reflog line, None when unusable
pub fn reflog_time(line: &str) -> Option<u64> {
    let head = line.split('\t').next()?;
    let fields: Vec<&str> = head.split_whitespace().collect();
    let count = fields.len();
    fields.get(count.checked_sub(2)?)?.parse().ok()
}

// local facts of one repo, no GitHub call
pub fn load_one(path: &Path) -> Repo {
    let mut scan_failed = false;
    let origin = origin_of(path);
    let (head, head_sha, head_time) = head_info(path);
    let (dirty, ignored, changed) = status(path).unwrap_or_else(|| {
        scan_failed = true;
        (0, Vec::new(), Vec::new())
    });
    let stashes = match run(git(path).args(["stash", "list"])) {
        Ok(out) => out.lines().filter(|l| !l.trim().is_empty()).count(),
        Err(_) => {
            scan_failed = true;
            0
        }
    };
    let worktrees = match run(git(path).args(["worktree", "list", "--porcelain"])) {
        Ok(out) => parse_porcelain(&out).len().saturating_sub(1),
        Err(_) => {
            scan_failed = true;
            0
        }
    };
    let detached_unpushed = match (&head, head_sha.is_empty()) {
        (None, false) => match run(git(path).args([
            "rev-list",
            "--count",
            "HEAD",
            "--not",
            "--branches",
            "--remotes",
        ])) {
            Ok(out) => out.trim().parse().unwrap_or_else(|_| {
                scan_failed = true;
                0
            }),
            Err(_) => {
                scan_failed = true;
                0
            }
        },
        _ => 0,
    };
    let mut branches = branch::load_repo_full(path).unwrap_or_else(|| {
        scan_failed = true;
        Vec::new()
    });
    let is_github = matches!(origin, Origin::GitHub { .. });
    let gh = if is_github {
        RepoGh::Loading
    } else {
        RepoGh::Unavailable
    };
    if !is_github {
        for b in branches.iter_mut() {
            branch::set_gh(b, Gh::Unavailable);
        }
    }
    let updated = last_activity(path, head_time, &changed);
    Repo {
        path: path.to_path_buf(),
        name: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        origin,
        head,
        head_sha,
        head_time,
        updated,
        size: None,
        dirty,
        ignored,
        stashes,
        worktrees,
        detached_unpushed,
        branches,
        gh,
        scan_failed,
    }
}

// origin remote, None when missing
fn origin_of(path: &Path) -> Origin {
    match run(git(path).args(["remote", "get-url", "origin"])) {
        Err(_) => Origin::None,
        Ok(text) => {
            let url = text.trim().to_string();
            match parse_origin(&url) {
                Some((owner, name)) => Origin::GitHub { owner, name, url },
                None => Origin::Other(url),
            }
        }
    }
}

// branch name, head sha and commit time of HEAD
fn head_info(path: &Path) -> (Option<String>, String, Option<SystemTime>) {
    let head = run(git(path).args(["symbolic-ref", "--short", "-q", "HEAD"]))
        .ok()
        .map(|out| out.trim().to_string())
        .filter(|name| !name.is_empty());
    let Ok(out) = run(git(path).args(["log", "-1", "--format=%H%x00%ct", "HEAD"])) else {
        return (head, String::new(), None);
    };
    let (sha, time) = out.trim_end().split_once('\0').unwrap_or(("", ""));
    let time = time
        .parse::<u64>()
        .ok()
        .map(|t| UNIX_EPOCH + Duration::from_secs(t));
    (head, sha.to_string(), time)
}

// dirty count, ignored paths and changed paths, None on error
fn status(path: &Path) -> Option<(usize, Vec<String>, Vec<String>)> {
    let out = run(git(path).args(["status", "--porcelain", "-z", "--ignored"])).ok()?;
    let entries = status_entries(&out);
    let dirty = entries.iter().filter(|(ignored, _)| !ignored).count();
    let ignored = entries
        .iter()
        .filter(|(ignored, _)| *ignored)
        .map(|(_, p)| p.clone())
        .collect();
    let changed = entries
        .into_iter()
        .filter(|(ignored, _)| !ignored)
        .map(|(_, p)| p)
        .take(STATUS_PATHS)
        .collect();
    Some((dirty, ignored, changed))
}

// (ignored, path) of each porcelain -z entry
fn status_entries(text: &str) -> Vec<(bool, String)> {
    let mut out = Vec::new();
    let mut tokens = text.split('\0');
    while let Some(token) = tokens.next() {
        if token.len() < 4 {
            continue;
        }
        let code = &token[..2];
        out.push((code == "!!", token[3..].to_string()));
        // renames carry the old path as the next token
        if code.contains('R') || code.contains('C') {
            tokens.next();
        }
    }
    out
}

// dirty count and ignored paths of porcelain -z output
pub fn parse_status(text: &str) -> (usize, Vec<String>) {
    let entries = status_entries(text);
    let dirty = entries.iter().filter(|(ignored, _)| !ignored).count();
    let ignored = entries
        .into_iter()
        .filter(|(ignored, _)| *ignored)
        .map(|(_, p)| p)
        .collect();
    (dirty, ignored)
}

// last reflog entry of HEAD, or the newest changed file
fn last_activity(
    path: &Path,
    head_time: Option<SystemTime>,
    changed: &[String],
) -> Option<SystemTime> {
    let reflog = fs::read_to_string(path.join(".git").join("logs").join("HEAD"))
        .ok()
        .and_then(|text| {
            text.lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .and_then(reflog_time)
        })
        .map(|secs| UNIX_EPOCH + Duration::from_secs(secs));
    let mut best = reflog.or(head_time);
    for file in changed {
        let Ok(mtime) = fs::symlink_metadata(path.join(file)).and_then(|m| m.modified()) else {
            continue;
        };
        best = Some(best.map_or(mtime, |b| b.max(mtime)));
    }
    best
}

// refs of the repo, the same loader as the scan
fn same_refs(repo: &Repo) -> Vec<(String, String)> {
    let mut tips: Vec<(String, String)> = repo
        .branches
        .iter()
        .map(|b| (b.name.clone(), b.tip.clone()))
        .collect();
    tips.sort();
    tips
}

// the repo is not a main clone we can delete
fn refuse(path: &Path, reason: &str) -> String {
    format!("refusing to delete {}: {reason}", path.display())
}

// guards, then a fresh check, then remove the dir
pub fn delete_repo(
    item: &RepoRef,
    force: bool,
    home: Option<&Path>,
    log: Option<&Path>,
) -> Result<(), String> {
    let path = item.path.as_path();
    if !path.is_absolute() {
        return Err(refuse(path, "path is not absolute"));
    }
    let meta = fs::symlink_metadata(path).map_err(|e| refuse(path, &format!("{e}")))?;
    if !meta.is_dir() {
        return Err(refuse(path, "not a real directory"));
    }
    let normal = path
        .components()
        .filter(|c| matches!(c, std::path::Component::Normal(_)))
        .count();
    if normal < 3 {
        return Err(refuse(path, "path too short"));
    }
    if home.is_some_and(|h| h == path) {
        return Err(refuse(path, "it is the home dir"));
    }
    if home.is_some_and(|h| h.starts_with(path)) {
        return Err(refuse(path, "it contains the home dir"));
    }
    let git_dir = fs::symlink_metadata(path.join(".git"));
    if !git_dir.is_ok_and(|m| m.is_dir()) {
        return Err(refuse(path, "not a main repo (.git is not a dir)"));
    }

    // fresh facts before the delete
    let fresh = load_one(path);
    if fresh.scan_failed {
        return Err("cannot read the repo state: rescan".to_string());
    }
    if fresh.worktrees > 0 {
        return Err("the repo has linked worktrees: remove them first".to_string());
    }
    let changed = same_refs(&fresh) != item.tips || fresh.head_sha != item.head_sha;
    if changed {
        return Err("repo changed since the scan: rescan".to_string());
    }
    let unsafe_now = fresh.dirty > 0 || fresh.stashes > 0 || fresh.detached_unpushed > 0;
    if !force && unsafe_now {
        return Err("repo changed since the scan: rescan".to_string());
    }

    // remove the dir
    fs::remove_dir_all(path).map_err(|e| {
        format!(
            "delete failed part way: {e}. Some files can remain at {}",
            path.display()
        )
    })?;
    if let Some(log) = log {
        append_log(log, item);
    }
    Ok(())
}

// append one line, errors ignored
fn append_log(log: &Path, item: &RepoRef) {
    let Some(dir) = log.parent() else {
        return;
    };
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    let Ok(mut file) = OpenOptions::new().create(true).append(true).open(log) else {
        return;
    };
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let origin = item.origin_url.as_deref().unwrap_or("-");
    let _ = writeln!(
        file,
        "{secs}\t{}\t{origin}\t{}",
        item.path.display(),
        item.head_sha
    );
}

// deleted-repo log path
pub fn log_path() -> Option<PathBuf> {
    Some(branch::state_dir()?.join("deleted-repos.log"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::branch::{GhFacts, sample_branch};

    // GitHub origin of the sample repo
    fn github() -> Origin {
        Origin::GitHub {
            owner: "o".to_string(),
            name: "r".to_string(),
            url: "git@github.com:o/r.git".to_string(),
        }
    }

    // clean repo with no branches
    fn sample(origin: Origin, gh: RepoGh) -> Repo {
        Repo {
            path: PathBuf::from("/c/Git/r"),
            name: "r".to_string(),
            origin,
            head: Some("main".to_string()),
            head_sha: "abc1234".to_string(),
            head_time: None,
            updated: None,
            size: None,
            dirty: 0,
            ignored: Vec::new(),
            stashes: 0,
            worktrees: 0,
            detached_unpushed: 0,
            branches: Vec::new(),
            gh,
            scan_failed: false,
        }
    }

    // GitHub facts with the given PR tip flag
    fn facts(pr_has_tip: bool) -> GhFacts {
        GhFacts {
            remote_exists: true,
            remote_has_tip: false,
            merged_pr_has_tip: false,
            pr_has_tip,
            other_branch_has_tip: false,
            pr: None,
        }
    }

    // branch with a state and GitHub status
    fn branch(name: &str, state: BranchState, gh: Gh) -> Branch {
        let mut b = sample_branch(name, state);
        b.gh = gh;
        b
    }

    // clean GitHub repo, GitHub known, one merged branch
    fn clean_known() -> Repo {
        let mut repo = sample(github(), RepoGh::Known { archived: false });
        repo.branches = vec![branch("feat", BranchState::Merged, Gh::Known(facts(false)))];
        repo
    }

    #[test]
    fn clean_repo_on_github_is_safe() {
        let repo = clean_known();
        assert!(repo.problems().is_empty());
        assert!(repo.safe());
        assert_eq!(repo.status_text(), "on github");
        let mut archived = clean_known();
        archived.gh = RepoGh::Known { archived: true };
        assert_eq!(archived.status_text(), "on github (archived)");
    }

    #[test]
    fn each_single_problem() {
        let mut dirty = clean_known();
        dirty.dirty = 1;
        assert_eq!(dirty.problems(), vec![Problem::Dirty(1)]);

        let mut stash = clean_known();
        stash.stashes = 2;
        assert_eq!(stash.problems(), vec![Problem::Stashes(2)]);

        let mut wt = clean_known();
        wt.worktrees = 1;
        assert_eq!(wt.problems(), vec![Problem::Worktrees(1)]);
        assert!(!wt.deletable());

        let mut detached = clean_known();
        detached.detached_unpushed = 2;
        assert_eq!(detached.problems(), vec![Problem::Detached(2)]);

        let mut none = clean_known();
        none.origin = Origin::None;
        assert_eq!(none.problems(), vec![Problem::NoRemote]);

        let mut other = clean_known();
        other.origin = Origin::Other("https://example.com/r".to_string());
        assert_eq!(other.problems(), vec![Problem::NotGitHub]);

        let mut unverified = clean_known();
        unverified.gh = RepoGh::Unavailable;
        assert_eq!(unverified.problems(), vec![Problem::Unverified]);

        let mut loading = clean_known();
        loading.gh = RepoGh::Loading;
        assert_eq!(loading.problems(), vec![Problem::Checking]);

        for repo in [dirty, stash, wt, detached, none, other, unverified, loading] {
            assert!(!repo.safe());
        }
    }

    #[test]
    fn known_branch_rules() {
        let mut pushed = sample(github(), RepoGh::Known { archived: false });
        pushed.branches = vec![branch("a", BranchState::Pushed, Gh::Known(facts(false)))];
        assert!(pushed.problems().is_empty());

        let mut unpushed = sample(github(), RepoGh::Known { archived: false });
        unpushed.branches = vec![branch("b", BranchState::Unpushed, Gh::Known(facts(false)))];
        assert_eq!(unpushed.problems(), vec![Problem::Branches(1)]);

        for state in [BranchState::Unpushed, BranchState::LocalOnly] {
            let mut covered = sample(github(), RepoGh::Known { archived: false });
            covered.branches = vec![branch("c", state, Gh::Known(facts(true)))];
            assert!(covered.problems().is_empty());
        }
    }

    #[test]
    fn unavailable_branch_rules() {
        let mut pushed = sample(github(), RepoGh::Unavailable);
        pushed.branches = vec![branch("a", BranchState::Pushed, Gh::Unavailable)];
        assert_eq!(pushed.problems(), vec![Problem::Unverified]);

        let mut local = sample(github(), RepoGh::Unavailable);
        local.branches = vec![branch("b", BranchState::LocalOnly, Gh::Unavailable)];
        assert_eq!(
            local.problems(),
            vec![Problem::Unverified, Problem::Branches(1)]
        );
    }

    #[test]
    fn loading_hides_branch_count() {
        let mut repo = sample(github(), RepoGh::Loading);
        repo.branches = vec![branch("b", BranchState::LocalOnly, Gh::Loading)];
        assert_eq!(repo.problems(), vec![Problem::Checking]);
    }

    #[test]
    fn problems_keep_display_order() {
        let mut repo = sample(github(), RepoGh::Known { archived: false });
        repo.worktrees = 1;
        repo.dirty = 1;
        repo.stashes = 2;
        repo.branches = vec![branch("b", BranchState::Unpushed, Gh::Known(facts(false)))];
        assert_eq!(
            repo.problems(),
            vec![
                Problem::Worktrees(1),
                Problem::Branches(1),
                Problem::Dirty(1),
                Problem::Stashes(2),
            ]
        );
    }

    #[test]
    fn status_output_is_counted() {
        let text = "?? a\0 M b\0!! .env\0!! target/\0R  new\0old\0";
        assert_eq!(
            parse_status(text),
            (3, vec![".env".to_string(), "target/".to_string()])
        );
    }
}

#[cfg(test)]
mod failure_tests {
    use super::*;
    use crate::branch::{GhFacts, sample_branch};

    // clean GitHub repo with the given scan state
    fn repo(scan_failed: bool) -> Repo {
        Repo {
            path: PathBuf::from("/c/Git/r"),
            name: "r".to_string(),
            origin: Origin::GitHub {
                owner: "o".to_string(),
                name: "r".to_string(),
                url: "git@github.com:o/r.git".to_string(),
            },
            head: Some("main".to_string()),
            head_sha: "abc1234".to_string(),
            head_time: None,
            updated: None,
            size: None,
            dirty: 0,
            ignored: Vec::new(),
            stashes: 0,
            worktrees: 0,
            detached_unpushed: 0,
            branches: Vec::new(),
            gh: RepoGh::Known { archived: false },
            scan_failed,
        }
    }

    // branch with a state and GitHub status
    fn branch(state: BranchState, gh: Gh) -> Branch {
        let mut b = sample_branch("feat", state);
        b.gh = gh;
        b
    }

    // GitHub facts with no proof
    fn facts() -> Gh {
        Gh::Known(GhFacts {
            remote_exists: false,
            remote_has_tip: false,
            merged_pr_has_tip: false,
            pr_has_tip: false,
            other_branch_has_tip: false,
            pr: None,
        })
    }

    #[test]
    fn scan_failure_alone_is_not_safe() {
        let r = repo(true);
        assert_eq!(r.problems(), vec![Problem::ScanFailed]);
        assert!(!r.safe());
        assert_eq!(r.status_text(), "scan failed");
    }

    #[test]
    fn scan_failure_comes_first() {
        let mut r = repo(true);
        r.dirty = 2;
        assert_eq!(r.problems(), vec![Problem::ScanFailed, Problem::Dirty(2)]);
    }

    #[test]
    fn unavailable_pushed_branch_on_known_repo_is_a_problem() {
        let mut r = repo(false);
        r.branches = vec![branch(BranchState::Pushed, Gh::Unavailable)];
        assert_eq!(r.problems(), vec![Problem::Branches(1)]);
    }

    #[test]
    fn unavailable_merged_branch_on_known_repo_is_fine() {
        let mut r = repo(false);
        r.branches = vec![branch(BranchState::Merged, Gh::Unavailable)];
        assert!(r.safe());
    }

    #[test]
    fn other_branch_proof_clears_a_problem() {
        let mut r = repo(false);
        let mut proven = facts();
        if let Gh::Known(f) = &mut proven {
            f.other_branch_has_tip = true;
        }
        r.branches = vec![branch(BranchState::Unpushed, proven)];
        assert!(r.safe());
    }
}

#[cfg(test)]
mod reflog_tests {
    use super::*;

    #[test]
    fn reflog_time_reads_the_time_before_the_message() {
        let line =
            "1a2b3c 4d5e6f Adriano Elias <a@example.com> 1765000000 -0300\tcommit: a\tb message";
        assert_eq!(reflog_time(line), Some(1_765_000_000));
    }

    #[test]
    fn reflog_time_without_tab_reads_the_whole_line() {
        assert_eq!(
            reflog_time("1a2b 3c4d Name <n@x> 1700000001 +0000"),
            Some(1_700_000_001)
        );
    }

    #[test]
    fn reflog_time_rejects_garbage() {
        assert_eq!(reflog_time("garbage"), None);
        assert_eq!(reflog_time(""), None);
        assert_eq!(reflog_time("a b c\tmsg"), None);
    }
}
