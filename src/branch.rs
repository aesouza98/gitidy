use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::git::{base_ref, changed_files, full_ref_name, git, is_squashed, run};
use crate::parallel_map;

// workers for local git work
const GIT_WORKERS: usize = 16;

// commit -> (parents, files)
type CommitMap = HashMap<String, (Vec<String>, Vec<String>)>;

// merge state of a local branch
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchState {
    Merged,
    Squashed,
    PrMerged,
    Pushed,
    Unpushed,
    RemoteGone,
    LocalOnly,
}

// local git facts of a branch
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalFacts {
    pub ahead: Option<u32>,
    pub behind: Option<u32>,
    pub squashed: bool,
    pub upstream: Option<String>,
    pub upstream_gone: bool,
    pub unpushed: u32,
}

// pull request state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrState {
    Open,
    Merged,
    Closed,
}

// pull request to show
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pr {
    pub number: u32,
    pub state: PrState,
    pub url: String,
}

// GitHub facts of a branch
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GhFacts {
    pub remote_exists: bool,
    pub remote_has_tip: bool,
    pub merged_pr_has_tip: bool,
    pub pr_has_tip: bool,
    pub other_branch_has_tip: bool,
    pub pr: Option<Pr>,
}

// GitHub status of a branch
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gh {
    Loading,
    Unavailable,
    Known(GhFacts),
}

// one local branch
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    pub repo_path: PathBuf,
    pub repo_name: String,
    pub name: String,
    pub tip: String,
    pub subject: String,
    pub base: Option<String>,
    pub checked_out: Option<PathBuf>,
    pub checkout_dirty: bool,
    pub updated: Option<SystemTime>,
    pub local: LocalFacts,
    pub gh: Gh,
    pub state: BranchState,
}

// branch named in a delete request
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchRef {
    pub repo: PathBuf,
    pub name: String,
    pub tip: String,
    pub switch_to: Option<String>,
}

impl Branch {
    // not checked out, or clean on the main checkout of a repo with a base
    pub fn deletable(&self) -> bool {
        match &self.checked_out {
            None => true,
            Some(path) => path == &self.repo_path && self.base.is_some() && !self.checkout_dirty,
        }
    }

    // deletable and no work lost
    pub fn safe(&self) -> bool {
        self.deletable() && content_safe(self.state, &self.gh)
    }

    // merged by any rule
    pub fn merged_group(&self) -> bool {
        matches!(
            self.state,
            BranchState::Merged | BranchState::Squashed | BranchState::PrMerged
        )
    }

    // delete request for this branch
    pub fn branch_ref(&self) -> BranchRef {
        let switch_to = match (&self.checked_out, &self.base) {
            (Some(path), Some(base)) if path == &self.repo_path => {
                Some(base.strip_prefix("origin/").unwrap_or(base).to_string())
            }
            _ => None,
        };
        BranchRef {
            repo: self.repo_path.clone(),
            name: self.name.clone(),
            tip: self.tip.clone(),
            switch_to,
        }
    }
}

// content of the tip is on the base or on GitHub
pub fn content_safe(state: BranchState, gh: &Gh) -> bool {
    match state {
        BranchState::Merged | BranchState::Squashed | BranchState::PrMerged => true,
        BranchState::Pushed => matches!(gh, Gh::Known(_)),
        _ => false,
    }
}

// state from local and GitHub facts
pub fn classify(local: &LocalFacts, gh: &Gh) -> BranchState {
    if local.ahead == Some(0) {
        return BranchState::Merged;
    }
    if local.squashed {
        return BranchState::Squashed;
    }
    if let Gh::Known(facts) = gh
        && facts.merged_pr_has_tip
    {
        return BranchState::PrMerged;
    }
    let on_remote = match gh {
        Gh::Known(facts) => facts.remote_has_tip,
        _ => local.unpushed == 0,
    };
    if on_remote {
        return BranchState::Pushed;
    }
    let remote_exists = match gh {
        Gh::Known(facts) => facts.remote_exists,
        _ => local.upstream.is_some() && !local.upstream_gone,
    };
    if remote_exists {
        return BranchState::Unpushed;
    }
    if local.upstream.is_some() {
        return BranchState::RemoteGone;
    }
    BranchState::LocalOnly
}

// red warnings of the delete pop-up for a branch
pub fn risk_lines(branch: &Branch) -> Vec<String> {
    let n = branch.local.unpushed;
    let count = match n {
        0 => None,
        1 => Some("1 commit exists only on this machine.".to_string()),
        _ => Some(format!("{n} commits exist only on this machine.")),
    };
    match branch.state {
        BranchState::Unpushed if n == 0 => {
            vec!["The remote branch has a different tip.".to_string()]
        }
        BranchState::Unpushed => count.into_iter().collect(),
        BranchState::RemoteGone => {
            let mut lines =
                vec!["The remote branch is gone and the branch is not merged.".to_string()];
            lines.extend(count);
            lines
        }
        BranchState::LocalOnly => {
            let mut lines = vec!["The branch was never pushed.".to_string()];
            lines.extend(count);
            lines
        }
        BranchState::Pushed if !matches!(branch.gh, Gh::Known(_)) => {
            vec!["Not verified on GitHub. Remote status is from the last fetch.".to_string()]
        }
        _ => Vec::new(),
    }
}

// set GitHub facts and classify again
pub fn set_gh(branch: &mut Branch, gh: Gh) {
    branch.state = classify(&branch.local, &gh);
    branch.gh = gh;
}

// apply repo results to rows
pub fn apply_gh(rows: &mut [Branch], repo: &Path, results: &[(String, Gh)]) {
    for (name, gh) in results {
        if let Some(branch) = rows
            .iter_mut()
            .find(|b| b.repo_path.as_path() == repo && &b.name == name)
        {
            set_gh(branch, gh.clone());
        }
    }
}

// scan local branches of the repos
pub fn load_branches(repos: &[PathBuf]) -> Vec<Branch> {
    parallel_map(repos.to_vec(), GIT_WORKERS, |repo| load_repo(&repo, false))
        .into_iter()
        .flatten()
        .flatten()
        .collect()
}

// branches of one repo, the default branch included, None on error
pub fn load_repo_full(repo: &Path) -> Option<Vec<Branch>> {
    load_repo(repo, true)
}

// branches of one repo, at most four git calls, None on error
fn load_repo(repo: &Path, include_base: bool) -> Option<Vec<Branch>> {
    let mut base = base_ref(repo);
    let (mut rows, base_sha) = match list_refs(repo, base.as_deref(), include_base) {
        Some(found) => found,
        None => {
            base = None;
            match list_refs(repo, None, include_base) {
                Some((rows, _)) => (rows, None),
                None => return None,
            }
        }
    };
    if rows.is_empty() {
        return Some(rows);
    }
    let unpushed = if rows.iter().any(|b| b.local.ahead != Some(0)) {
        unpushed_map(repo)
    } else {
        Some(HashMap::new())
    };
    for branch in rows.iter_mut().filter(|b| b.local.ahead != Some(0)) {
        branch.local.unpushed = match &unpushed {
            Some(map) => count_unpushed(&branch.tip, map),
            None => branch.local.ahead.unwrap_or(1).max(1),
        };
    }
    let mut tips: Vec<String> = rows
        .iter()
        .filter(|b| b.local.ahead.is_some_and(|n| n > 0))
        .map(|b| b.tip.clone())
        .collect();
    tips.sort();
    tips.dedup();
    if let (Some(base), Some(base_sha), false) =
        (base.as_deref(), base_sha.as_deref(), tips.is_empty())
    {
        let commits = commit_files(repo, base, &tips);
        let diffs = tip_diffs(repo, &tips, base_sha);
        for branch in rows
            .iter_mut()
            .filter(|b| b.local.ahead.is_some_and(|n| n > 0))
        {
            branch.local.squashed = match (&commits, &diffs) {
                (Some(commits), Some(diffs)) => match squashed(&branch.tip, commits, diffs) {
                    Some(value) => value,
                    None => old_squash_rule(repo, base, &branch.tip),
                },
                _ => false,
            };
        }
    }
    if rows.iter().any(|b| b.checked_out.as_deref() == Some(repo)) {
        let dirty = checkout_is_dirty(repo);
        for branch in rows
            .iter_mut()
            .filter(|b| b.checked_out.as_deref() == Some(repo))
        {
            branch.checkout_dirty = dirty;
        }
    }
    for branch in rows.iter_mut() {
        branch.state = classify(&branch.local, &branch.gh);
    }
    Some(rows)
}

// tracked changes in the main checkout, true on error
fn checkout_is_dirty(repo: &Path) -> bool {
    run(git(repo).args(["status", "--porcelain", "--untracked-files=no"]))
        .map(|out| !out.trim().is_empty())
        .unwrap_or(true)
}

// squash rule of the worktree tab, for merge commits
fn old_squash_rule(repo: &Path, base: &str, tip: &str) -> bool {
    changed_files(repo, base, tip).is_some_and(|files| is_squashed(repo, base, tip, &files))
}

// branches of one repo and the base sha, None on error
fn list_refs(
    repo: &Path,
    base: Option<&str>,
    include_base: bool,
) -> Option<(Vec<Branch>, Option<String>)> {
    let base_short = base.map(|b| b.strip_prefix("origin/").unwrap_or(b));
    let mut format = String::from(
        "%(refname:short)%00%(objectname)%00%(upstream:short)%00%(upstream:track)%00%(committerdate:unix)%00%(worktreepath)%00%(subject)",
    );
    let mut args = vec!["for-each-ref".to_string()];
    if let Some(base) = base {
        format.push_str(&format!("%00%(ahead-behind:{base})"));
        args.push(format!("--format={format}"));
        args.push("refs/heads".to_string());
        args.push(full_ref_name(base));
    } else {
        args.push(format!("--format={format}"));
        args.push("refs/heads".to_string());
    }
    let out = run(git(repo).args(&args)).ok()?;
    let repo_name = repo
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut rows = Vec::new();
    let mut base_sha = None;
    let local_base = base.is_some_and(|b| full_ref_name(b).starts_with("refs/heads/"));
    for line in out.lines() {
        let name = line.split('\0').next().unwrap_or("");
        if base == Some(name) {
            base_sha = line.split('\0').nth(1).map(str::to_string);
            // local base has nothing to compare with
            if include_base && local_base {
                rows.extend(parse_record(line, repo, &repo_name, None));
            }
            continue;
        }
        if base_short == Some(name) && !include_base {
            continue;
        }
        if let Some(branch) = parse_record(line, repo, &repo_name, base.map(str::to_string)) {
            rows.push(branch);
        }
    }
    Some((rows, base_sha))
}

// one for-each-ref record
fn parse_record(line: &str, repo: &Path, repo_name: &str, base: Option<String>) -> Option<Branch> {
    let fields: Vec<&str> = line.split('\0').collect();
    if fields.len() < 7 {
        return None;
    }
    let upstream = Some(fields[2])
        .filter(|u| !u.is_empty())
        .map(str::to_string);
    let counts: Vec<u32> = fields
        .get(7)
        .map(|ab| {
            ab.split_whitespace()
                .filter_map(|n| n.parse().ok())
                .collect()
        })
        .unwrap_or_default();
    let (ahead, behind) = if base.is_some() && counts.len() == 2 {
        (Some(counts[0]), Some(counts[1]))
    } else {
        (None, None)
    };
    let local = LocalFacts {
        ahead,
        behind,
        squashed: false,
        upstream,
        upstream_gone: fields[3].contains("[gone]"),
        unpushed: 0,
    };
    let checked_out = Some(PathBuf::from(fields[5])).filter(|p| !p.as_os_str().is_empty());
    let updated = fields[4]
        .parse::<u64>()
        .ok()
        .map(|t| UNIX_EPOCH + Duration::from_secs(t));
    let mut branch = Branch {
        repo_path: repo.to_path_buf(),
        repo_name: repo_name.to_string(),
        name: fields[0].to_string(),
        tip: fields[1].to_string(),
        subject: fields[6].to_string(),
        base,
        checked_out,
        checkout_dirty: false,
        updated,
        state: BranchState::LocalOnly,
        gh: Gh::Loading,
        local,
    };
    branch.state = classify(&branch.local, &branch.gh);
    Some(branch)
}

// commit -> parents of commits in local branches and not on origin
fn unpushed_map(repo: &Path) -> Option<HashMap<String, Vec<String>>> {
    let out = run(git(repo).args([
        "rev-list",
        "--parents",
        "--branches",
        "--not",
        "--remotes=origin",
    ]))
    .ok()?;
    Some(parse_parents(&out))
}

// parse rev-list --parents output
fn parse_parents(text: &str) -> HashMap<String, Vec<String>> {
    text.lines()
        .filter_map(|line| {
            let mut ids = line.split_whitespace().map(str::to_string);
            let commit = ids.next()?;
            Some((commit, ids.collect()))
        })
        .collect()
}

// commit -> (parents, files) for commits of the tips not in base
fn commit_files(repo: &Path, base: &str, tips: &[String]) -> Option<CommitMap> {
    let mut cmd = git(repo);
    cmd.args([
        "log",
        "--no-renames",
        "--name-only",
        "-z",
        "--format=%x01%H %P",
    ])
    .args(tips)
    .arg("--not")
    .arg(base);
    run(&mut cmd).ok().map(|text| parse_commit_files(&text))
}

// parse the log output of commit_files
fn parse_commit_files(text: &str) -> CommitMap {
    let mut map = HashMap::new();
    for chunk in text.split('\x01').skip(1) {
        let (header_raw, rest) = chunk.split_once('\n').unwrap_or((chunk, ""));
        let header = header_raw.trim_end_matches('\0');
        let mut ids = header.split_whitespace().map(str::to_string);
        let Some(commit) = ids.next() else {
            continue;
        };
        let files: Vec<String> = rest
            .split('\0')
            .map(|f| f.trim_start_matches('\n'))
            .filter(|f| !f.is_empty())
            .map(str::to_string)
            .collect();
        map.insert(commit, (ids.collect(), files));
    }
    map
}

// tip -> paths that differ from base, None on error
fn tip_diffs(repo: &Path, tips: &[String], base_sha: &str) -> Option<HashMap<String, Vec<String>>> {
    let input: String = tips
        .iter()
        .map(|tip| format!("{tip} {base_sha}\n"))
        .collect();
    let mut child = git(repo)
        .args([
            "diff-tree",
            "--stdin",
            "--no-renames",
            "-r",
            "--name-only",
            "-z",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let (written, output) = thread::scope(|s| {
        let writer = s.spawn(move || stdin.write_all(input.as_bytes()));
        let output = child.wait_with_output();
        (writer.join(), output)
    });
    let output = output.ok()?;
    if !output.status.success() || !matches!(written, Ok(Ok(()))) {
        return None;
    }
    Some(parse_tip_diffs(
        &String::from_utf8_lossy(&output.stdout),
        tips,
    ))
}

// parse the diff-tree output of tip_diffs
fn parse_tip_diffs(text: &str, tips: &[String]) -> HashMap<String, Vec<String>> {
    let known: HashSet<&str> = tips.iter().map(String::as_str).collect();
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    let mut current: Option<String> = None;
    for token in text.split('\0') {
        let token = token.trim_start_matches('\n');
        let (head, tail) = token.split_once('\n').unwrap_or((token, ""));
        if known.contains(head) {
            current = Some(head.to_string());
            let entry = map.entry(head.to_string()).or_default();
            if !tail.is_empty() {
                entry.push(tail.to_string());
            }
        } else if let Some(tip) = &current
            && !token.is_empty()
        {
            map.entry(tip.clone()).or_default().push(token.to_string());
        }
    }
    map
}

// commits reachable from tip inside the map
fn walk(tip: &str, parents_of: impl Fn(&str) -> Option<Vec<String>>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut stack = vec![tip.to_string()];
    let mut visited = Vec::new();
    while let Some(sha) = stack.pop() {
        if !seen.insert(sha.clone()) {
            continue;
        }
        if let Some(parents) = parents_of(&sha) {
            stack.extend(parents);
            visited.push(sha);
        }
    }
    visited
}

// unpushed commits reachable from tip
fn count_unpushed(tip: &str, map: &HashMap<String, Vec<String>>) -> u32 {
    walk(tip, |sha| map.get(sha).cloned()).len() as u32
}

// files changed by the visited commits
fn files_of(visited: &[String], commits: &CommitMap) -> Vec<String> {
    let files: HashSet<String> = visited
        .iter()
        .filter_map(|sha| commits.get(sha))
        .flat_map(|(_, files)| files.iter().cloned())
        .collect();
    files.into_iter().collect()
}

// batch squash rule, None when a merge commit needs the old rule
fn squashed(tip: &str, commits: &CommitMap, diffs: &HashMap<String, Vec<String>>) -> Option<bool> {
    if !commits.contains_key(tip) {
        return Some(false);
    }
    let visited = walk(tip, |sha| {
        commits.get(sha).map(|(parents, _)| parents.clone())
    });
    if visited.iter().any(|sha| {
        commits
            .get(sha)
            .is_some_and(|(parents, _)| parents.len() >= 2)
    }) {
        return None;
    }
    let differing: HashSet<&String> = diffs
        .get(tip)
        .map(|paths| paths.iter().collect())
        .unwrap_or_default();
    let files = files_of(&visited, commits);
    if files.is_empty() {
        return Some(differing.is_empty());
    }
    Some(files.iter().all(|file| !differing.contains(file)))
}

// delete a local branch after checks, switching the checkout first when asked
pub fn delete_branch(
    repo: &Path,
    name: &str,
    tip: &str,
    switch_to: Option<&str>,
    log: Option<&Path>,
) -> Result<(), String> {
    let refname = format!("refs/heads/{name}");
    let current = run(git(repo).args(["rev-parse", "--verify", "--quiet", &refname]))
        .map(|out| out.trim().to_string())
        .unwrap_or_default();
    if current != tip {
        return Err("branch moved since the scan: refresh".to_string());
    }
    if let Some(default) = switch_to {
        let head = run(git(repo).args(["symbolic-ref", "--short", "-q", "HEAD"]))
            .map(|out| out.trim().to_string())
            .unwrap_or_default();
        if head == name {
            if checkout_is_dirty(repo) {
                return Err("checkout has uncommitted changes".to_string());
            }
            run(git(repo).args(["switch", default]))?;
        }
    }
    run(git(repo).args(["branch", "-D", "--", name]))?;
    if let Some(log) = log {
        append_log(log, repo, name, tip);
    }
    Ok(())
}

// plain gc of one repo
pub fn gc_repo(repo: &Path) -> Result<(), String> {
    run(git(repo).args(["gc", "--quiet"])).map(|_| ())
}

// gitidy state dir under XDG_STATE_HOME or home
pub fn state_dir() -> Option<PathBuf> {
    let state = match std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME")?)
            .join(".local")
            .join("state"),
    };
    Some(state.join("gitidy"))
}

// deleted-branch log path
pub fn log_path() -> Option<PathBuf> {
    Some(state_dir()?.join("deleted-branches.log"))
}

// append one line, errors ignored
fn append_log(log: &Path, repo: &Path, name: &str, tip: &str) {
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
    let _ = writeln!(file, "{secs}\t{}\t{name}\t{tip}", repo.display());
}

// branches grouped by repo, for the list
pub fn group_by_repo(rows: &[Branch]) -> BTreeMap<PathBuf, Vec<Branch>> {
    let mut groups: BTreeMap<PathBuf, Vec<Branch>> = BTreeMap::new();
    for row in rows {
        groups
            .entry(row.repo_path.clone())
            .or_default()
            .push(row.clone());
    }
    groups
}

// sample branch for tests
#[cfg(test)]
pub fn sample_branch(name: &str, state: BranchState) -> Branch {
    Branch {
        repo_path: PathBuf::from("/r/repo"),
        repo_name: "repo".to_string(),
        name: name.to_string(),
        tip: "abc1234567890".to_string(),
        subject: "subject".to_string(),
        base: Some("origin/main".to_string()),
        checked_out: None,
        checkout_dirty: false,
        updated: Some(SystemTime::now()),
        local: LocalFacts::default(),
        gh: Gh::Unavailable,
        state,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> LocalFacts {
        LocalFacts {
            ahead: Some(1),
            behind: Some(0),
            squashed: false,
            upstream: None,
            upstream_gone: false,
            unpushed: 1,
        }
    }

    fn known(remote_exists: bool, remote_has_tip: bool, merged: bool) -> Gh {
        Gh::Known(GhFacts {
            remote_exists,
            remote_has_tip,
            merged_pr_has_tip: merged,
            pr_has_tip: false,
            other_branch_has_tip: false,
            pr: None,
        })
    }

    #[test]
    fn classify_rules_in_order() {
        let mut local = facts();
        local.ahead = Some(0);
        assert_eq!(classify(&local, &Gh::Loading), BranchState::Merged);

        let mut local = facts();
        local.squashed = true;
        assert_eq!(classify(&local, &Gh::Loading), BranchState::Squashed);

        assert_eq!(
            classify(&facts(), &known(true, false, true)),
            BranchState::PrMerged
        );
        assert_eq!(
            classify(&facts(), &known(true, true, false)),
            BranchState::Pushed
        );
        assert_eq!(
            classify(&facts(), &known(true, false, false)),
            BranchState::Unpushed
        );
        let mut gone = facts();
        gone.upstream = Some("origin/x".to_string());
        gone.upstream_gone = true;
        assert_eq!(
            classify(&gone, &known(false, false, false)),
            BranchState::RemoteGone
        );
        assert_eq!(
            classify(&facts(), &known(false, false, false)),
            BranchState::LocalOnly
        );
    }

    #[test]
    fn known_remote_missing_is_not_pushed() {
        let mut local = facts();
        local.unpushed = 0;
        assert_eq!(
            classify(&local, &known(false, false, false)),
            BranchState::LocalOnly
        );
        assert_eq!(classify(&local, &Gh::Unavailable), BranchState::Pushed);
    }

    #[test]
    fn record_parse_with_gone_and_worktree() {
        let line =
            "feat/x\x00abc\x00origin/feat/x\x00[gone]\x001700000000\x00/w/path\x00subject\x00 2 3";
        let b = parse_record(
            line,
            Path::new("/r/repo"),
            "repo",
            Some("origin/main".into()),
        )
        .unwrap();
        assert_eq!(b.name, "feat/x");
        assert_eq!((b.local.ahead, b.local.behind), (Some(2), Some(3)));
        assert!(b.local.upstream_gone);
        assert_eq!(b.checked_out, Some(PathBuf::from("/w/path")));
        assert!(!b.safe());
    }

    #[test]
    fn record_parse_without_base() {
        let line = "main\x00abc\x00\x00\x001700000000\x00\x00msg";
        let b = parse_record(line, Path::new("/r/repo"), "repo", None).unwrap();
        assert_eq!(b.local.ahead, None);
        assert!(b.checked_out.is_none());
        assert!(b.local.upstream.is_none());
    }

    #[test]
    fn parents_and_unpushed_walk() {
        let map = parse_parents("b1 a1\na1 x\n");
        assert_eq!(count_unpushed("b1", &map), 2);
        assert_eq!(count_unpushed("a1", &map), 1);
        assert_eq!(count_unpushed("x", &map), 0);
        assert_eq!(count_unpushed("gone", &map), 0);
    }

    #[test]
    fn commit_files_reads_nul_after_header() {
        let text = "\x01A pA\0\nf1\0f2\0\x01M pM1 pM2\0\x01B pB\0\ng\0";
        let map = parse_commit_files(text);
        assert_eq!(
            map["A"],
            (
                vec!["pA".to_string()],
                vec!["f1".to_string(), "f2".to_string()]
            )
        );
        assert_eq!(
            map["M"],
            (vec!["pM1".to_string(), "pM2".to_string()], Vec::new())
        );
        assert_eq!(map["B"], (vec!["pB".to_string()], vec!["g".to_string()]));
    }

    #[test]
    fn commit_files_keeps_merge_without_files() {
        let text = "\x01A pA\nf1\0f2\0\x01M pM1 pM2\n\x01B pB\n\ng\0";
        let map = parse_commit_files(text);
        assert_eq!(
            map["A"],
            (
                vec!["pA".to_string()],
                vec!["f1".to_string(), "f2".to_string()]
            )
        );
        assert_eq!(
            map["M"],
            (vec!["pM1".to_string(), "pM2".to_string()], Vec::new())
        );
        assert_eq!(map["B"].1, vec!["g".to_string()]);
    }

    #[test]
    fn tip_diffs_skip_identical_trees() {
        let tips = vec!["t1".to_string(), "t2".to_string()];
        let map = parse_tip_diffs("t1\nf1\0f2\0", &tips);
        assert_eq!(map["t1"], vec!["f1".to_string(), "f2".to_string()]);
        assert!(!map.contains_key("t2"));
        let map = parse_tip_diffs("t1\0f1\0", &tips);
        assert_eq!(map["t1"], vec!["f1".to_string()]);
    }

    #[test]
    fn squashed_rules() {
        let mut commits = HashMap::new();
        commits.insert(
            "t".to_string(),
            (vec!["p".to_string()], vec!["x".to_string()]),
        );
        commits.insert("p".to_string(), (Vec::new(), Vec::new()));
        let mut diffs: HashMap<String, Vec<String>> = HashMap::new();
        // disjoint files
        diffs.insert("t".to_string(), vec!["y".to_string()]);
        assert_eq!(squashed("t", &commits, &diffs), Some(true));
        // overlap
        diffs.insert("t".to_string(), vec!["x".to_string()]);
        assert_eq!(squashed("t", &commits, &diffs), Some(false));
        // tip missing from the commit map
        assert_eq!(squashed("gone", &commits, &diffs), Some(false));
        // no files on the branch, but the trees differ
        let mut empty = HashMap::new();
        empty.insert("e".to_string(), (vec!["p".to_string()], Vec::new()));
        let mut differs: HashMap<String, Vec<String>> = HashMap::new();
        differs.insert("e".to_string(), vec!["z".to_string()]);
        assert_eq!(squashed("e", &empty, &differs), Some(false));
        // no files and identical trees
        assert_eq!(squashed("e", &empty, &HashMap::new()), Some(true));
    }

    #[test]
    fn merge_commit_on_path_needs_old_rule() {
        let mut commits = HashMap::new();
        commits.insert(
            "m".to_string(),
            (vec!["a".to_string(), "b".to_string()], Vec::new()),
        );
        commits.insert("a".to_string(), (Vec::new(), vec!["f".to_string()]));
        assert_eq!(squashed("m", &commits, &HashMap::new()), None);
    }

    #[test]
    fn failed_git_calls_give_no_batch_result() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tips = vec!["0123456789abcdef".to_string()];
        assert!(commit_files(tmp.path(), "origin/main", &tips).is_none());
        assert!(tip_diffs(tmp.path(), &tips, "fedcba9876543210").is_none());
    }

    #[test]
    fn pushed_safe_only_when_known() {
        let mut b = sample_branch("p", BranchState::Pushed);
        assert!(!b.safe());
        b.gh = Gh::Loading;
        assert!(!b.safe());
        b.gh = Gh::Known(GhFacts {
            remote_exists: true,
            remote_has_tip: true,
            merged_pr_has_tip: false,
            pr_has_tip: false,
            other_branch_has_tip: false,
            pr: None,
        });
        assert!(b.safe());
    }

    #[test]
    fn risk_lines_per_state() {
        let mut b = sample_branch("x", BranchState::Unpushed);
        b.local.unpushed = 1;
        assert_eq!(
            risk_lines(&b),
            vec!["1 commit exists only on this machine.".to_string()]
        );
        b.local.unpushed = 3;
        assert_eq!(
            risk_lines(&b),
            vec!["3 commits exist only on this machine.".to_string()]
        );
        b.local.unpushed = 0;
        assert_eq!(
            risk_lines(&b),
            vec!["The remote branch has a different tip.".to_string()]
        );
        let gone = sample_branch("g", BranchState::RemoteGone);
        assert_eq!(
            risk_lines(&gone)[0],
            "The remote branch is gone and the branch is not merged."
        );
        let mut local = sample_branch("l", BranchState::LocalOnly);
        local.local.unpushed = 2;
        assert_eq!(
            risk_lines(&local),
            vec![
                "The branch was never pushed.".to_string(),
                "2 commits exist only on this machine.".to_string(),
            ]
        );
        let pushed = sample_branch("p", BranchState::Pushed);
        assert_eq!(
            risk_lines(&pushed),
            vec!["Not verified on GitHub. Remote status is from the last fetch.".to_string()]
        );
        assert!(risk_lines(&sample_branch("m", BranchState::Merged)).is_empty());
    }

    #[test]
    fn content_safe_table() {
        let known = Gh::Known(GhFacts {
            remote_exists: true,
            remote_has_tip: true,
            merged_pr_has_tip: false,
            pr_has_tip: false,
            other_branch_has_tip: false,
            pr: None,
        });
        for state in [
            BranchState::Merged,
            BranchState::Squashed,
            BranchState::PrMerged,
        ] {
            assert!(content_safe(state, &Gh::Loading));
            assert!(content_safe(state, &Gh::Unavailable));
        }
        assert!(content_safe(BranchState::Pushed, &known));
        assert!(!content_safe(BranchState::Pushed, &Gh::Unavailable));
        assert!(!content_safe(BranchState::Pushed, &Gh::Loading));
        for state in [
            BranchState::Unpushed,
            BranchState::RemoteGone,
            BranchState::LocalOnly,
        ] {
            assert!(!content_safe(state, &known));
        }
    }

    #[test]
    fn checkout_rules_and_switch_target() {
        let mut b = sample_branch("x", BranchState::Merged);
        assert!(b.safe());
        assert_eq!(b.branch_ref().switch_to, None);
        b.checked_out = Some(PathBuf::from("/r/repo"));
        assert!(b.safe());
        assert_eq!(b.branch_ref().switch_to.as_deref(), Some("main"));
        b.checkout_dirty = true;
        assert!(!b.safe());
        b.checkout_dirty = false;
        b.base = None;
        assert!(!b.safe());
        b.base = Some("origin/main".to_string());
        b.checked_out = Some(PathBuf::from("/w/linked"));
        assert!(!b.safe());
        assert_eq!(b.branch_ref().switch_to, None);
    }
}
