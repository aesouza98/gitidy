use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::branch::{Branch, Gh, GhFacts, Pr, PrState, apply_gh};
use crate::git::{git, run};
use crate::parallel_map;
use crate::repo::RepoGh;

// branches per graphql call
const CHUNK: usize = 40;
// remote branches checked per local branch
const MAX_CANDIDATES: usize = 5;
// workers for gh calls
const GH_WORKERS: usize = 8;
// jq program of the graphql output
const JQ: &str = r#".data.repository | to_entries[] | .key as $k | if ($k|startswith("r")) then [$k, (.value.target.oid // "")] else (.value.nodes[] | [$k, (.number|tostring), .state, .headRefOid, .url, (.isCrossRepository|tostring), (.commits.nodes|map(.commit.oid)|join(","))]) end | @tsv"#;

// pull request from graphql
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawPr {
    pub number: u32,
    pub state: PrState,
    pub head_oid: String,
    pub url: String,
    pub commits: Vec<String>,
}

// remote facts of one branch from graphql
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawGh {
    pub remote_oid: Option<String>,
    pub prs: Vec<RawPr>,
}

// owner and repo of a github origin
pub fn parse_origin(url: &str) -> Option<(String, String)> {
    let url = url.trim();
    let rest = url
        .strip_prefix("git@github.com:")
        .or_else(|| url.strip_prefix("https://github.com/"))
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))?;
    let rest = rest.trim_end_matches('/').trim_end_matches(".git");
    let (owner, repo) = rest.split_once('/')?;
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

// graphql query with one alias pair per branch
fn query(count: usize) -> String {
    let mut q = String::from("query($owner:String!,$name:String!");
    for i in 0..count {
        q += &format!(",$b{i}:String!,$r{i}:String!");
    }
    q += "){repository(owner:$owner,name:$name){";
    for i in 0..count {
        q += &format!(
            "p{i}:pullRequests(headRefName:$b{i},first:5,orderBy:{{field:UPDATED_AT,direction:DESC}}){{nodes{{number state headRefOid url isCrossRepository commits(last:100){{nodes{{commit{{oid}}}}}}}}}} "
        );
        q += &format!("r{i}:ref(qualifiedName:$r{i}){{target{{oid}}}} ");
    }
    q += "}}";
    q
}

// gh arguments for one chunk, values passed with -f
pub fn build_args(owner: &str, repo: &str, branches: &[&str]) -> Vec<String> {
    let mut args = vec![
        "api".to_string(),
        "graphql".to_string(),
        "-f".to_string(),
        format!("query={}", query(branches.len())),
        "-f".to_string(),
        format!("owner={owner}"),
        "-f".to_string(),
        format!("name={repo}"),
    ];
    for (i, branch) in branches.iter().enumerate() {
        args.push("-f".to_string());
        args.push(format!("b{i}={branch}"));
        args.push("-f".to_string());
        args.push(format!("r{i}=refs/heads/{branch}"));
    }
    args.push("--jq".to_string());
    args.push(JQ.to_string());
    args
}

// parse tsv of one chunk, None when unusable
pub fn parse_tsv(text: &str, count: usize) -> Option<Vec<RawGh>> {
    let mut out: Vec<RawGh> = (0..count)
        .map(|_| RawGh {
            remote_oid: None,
            prs: Vec::new(),
        })
        .collect();
    let mut seen = vec![false; count];
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let fields: Vec<&str> = line.split('\t').collect();
        let key = fields[0];
        let index: usize = key.get(1..)?.parse().ok()?;
        if index >= count {
            return None;
        }
        match key.chars().next()? {
            'r' => {
                seen[index] = true;
                let oid = fields.get(1).copied().unwrap_or("");
                if !oid.is_empty() {
                    out[index].remote_oid = Some(oid.to_string());
                }
            }
            'p' => {
                if fields.len() < 6 {
                    return None;
                }
                let commits = fields
                    .get(6)
                    .map(|list| {
                        list.split(',')
                            .filter(|c| !c.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let state = match fields[2] {
                    "OPEN" => PrState::Open,
                    "MERGED" => PrState::Merged,
                    "CLOSED" => PrState::Closed,
                    _ => return None,
                };
                out[index].prs.push(RawPr {
                    number: fields[1].parse().ok()?,
                    state,
                    head_oid: fields[3].to_string(),
                    url: fields[4].to_string(),
                    commits,
                });
            }
            _ => return None,
        }
    }
    seen.iter().all(|s| *s).then_some(out)
}

// tip is the remote tip or an ancestor of it
fn is_ancestor(repo: &Path, tip: &str, of: &str) -> bool {
    git(repo)
        .args(["merge-base", "--is-ancestor", tip, of])
        .output()
        .is_ok_and(|out| out.status.success())
}

// GitHub facts of one branch from raw data
fn facts_of(repo: &Path, branch: &Branch, raw: &RawGh) -> GhFacts {
    let tip = branch.tip.as_str();
    let has_tip = |p: &RawPr| p.head_oid == tip || p.commits.iter().any(|c| c == tip);
    let merged_pr_has_tip = raw
        .prs
        .iter()
        .any(|p| p.state == PrState::Merged && has_tip(p));
    let open_pr_has_tip = raw
        .prs
        .iter()
        .any(|p| p.state == PrState::Open && has_tip(p));
    let pr_has_tip = raw.prs.iter().any(has_tip);
    let remote_has_tip = raw
        .remote_oid
        .as_deref()
        .is_some_and(|oid| oid == tip || open_pr_has_tip || is_ancestor(repo, tip, oid));
    let shown = raw
        .prs
        .iter()
        .find(|p| has_tip(p))
        .or_else(|| raw.prs.iter().find(|p| p.state == PrState::Open))
        .or(raw.prs.first())
        .map(|p| Pr {
            number: p.number,
            state: p.state,
            url: p.url.clone(),
        });
    GhFacts {
        remote_exists: raw.remote_oid.is_some(),
        remote_has_tip,
        merged_pr_has_tip,
        pr_has_tip,
        other_branch_has_tip: false,
        pr: shown,
    }
}

// origin of a repo as owner and name
fn origin_of(repo: &Path) -> Option<(String, String)> {
    let url = run(git(repo).args(["remote", "get-url", "origin"])).ok()?;
    parse_origin(&url)
}

// one gh call, None when it fails
fn query_chunk(owner: &str, repo: &str, names: &[String]) -> Option<Vec<RawGh>> {
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let out = Command::new("gh")
        .args(build_args(owner, repo, &refs))
        .stdin(Stdio::null())
        .env("GH_PROMPT_DISABLED", "1")
        .env("NO_COLOR", "1")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_tsv(&String::from_utf8_lossy(&out.stdout), names.len())
}

// archived flag of a repo, one gh call
pub fn repo_meta(owner: &str, name: &str) -> RepoGh {
    let out = Command::new("gh")
        .args(["api", &format!("repos/{owner}/{name}"), "--jq", ".archived"])
        .stdin(Stdio::null())
        .env("GH_PROMPT_DISABLED", "1")
        .env("NO_COLOR", "1")
        .output();
    match out {
        Ok(out) if out.status.success() => parse_archived(&String::from_utf8_lossy(&out.stdout)),
        _ => RepoGh::Unavailable,
    }
}

// archived flag from gh output
pub fn parse_archived(text: &str) -> RepoGh {
    match text.trim() {
        "true" => RepoGh::Known { archived: true },
        "false" => RepoGh::Known { archived: false },
        _ => RepoGh::Unavailable,
    }
}

// remote names that may hold a branch, local name first
fn candidate_names(branch: &Branch) -> Vec<String> {
    let mut names = vec![branch.name.clone()];
    let upstream = branch
        .local
        .upstream
        .as_deref()
        .and_then(|u| u.strip_prefix("origin/"));
    if let Some(upstream) = upstream
        && !names.iter().any(|n| n == upstream)
    {
        names.push(upstream.to_string());
    }
    names
}

// best facts of the candidate names of one branch
fn pick(candidates: Vec<GhFacts>) -> Option<GhFacts> {
    let covers = |f: &GhFacts| f.merged_pr_has_tip || f.remote_has_tip || f.pr_has_tip;
    let exists = |f: &GhFacts| f.remote_exists || f.pr.is_some();
    let index = candidates
        .iter()
        .position(covers)
        .or_else(|| candidates.iter().position(exists))
        .unwrap_or(0);
    candidates.into_iter().nth(index)
}

// GitHub status of the branches of one repo
pub fn enrich_repo(repo: &Path, branches: &[Branch]) -> Vec<(String, Gh)> {
    let unavailable = || -> Vec<(String, Gh)> {
        branches
            .iter()
            .map(|b| (b.name.clone(), Gh::Unavailable))
            .collect()
    };
    if branches.is_empty() {
        return Vec::new();
    }
    let Some((owner, name)) = origin_of(repo) else {
        return unavailable();
    };
    let mut names: Vec<String> = Vec::new();
    for b in branches {
        for n in candidate_names(b) {
            if !names.contains(&n) {
                names.push(n);
            }
        }
    }
    // raw remote data per name, None when its chunk failed
    let mut raws: HashMap<String, Option<RawGh>> = HashMap::new();
    for chunk in names.chunks(CHUNK) {
        match query_chunk(&owner, &name, chunk) {
            Some(found) => {
                for (n, raw) in chunk.iter().zip(found) {
                    raws.insert(n.clone(), Some(raw));
                }
            }
            None => {
                for n in chunk {
                    raws.insert(n.clone(), None);
                }
            }
        }
    }
    branches
        .iter()
        .map(|b| {
            let mut found = Vec::new();
            let mut failed = false;
            for n in candidate_names(b) {
                match raws.get(&n) {
                    Some(Some(raw)) => found.push(facts_of(repo, b, raw)),
                    _ => failed = true,
                }
            }
            let gh = match pick(found) {
                Some(facts) if !failed => Gh::Known(facts),
                _ => Gh::Unavailable,
            };
            (b.name.clone(), gh)
        })
        .collect()
}

// true when a candidate's GitHub oid is the local oid or contains the tip
fn proven_by(
    candidates: &[(String, String)],
    github: &HashMap<String, String>,
    is_ancestor: impl Fn(&str, &str) -> bool,
    tip: &str,
) -> bool {
    candidates.iter().any(|(remote, local_oid)| {
        github
            .get(remote)
            .is_some_and(|gh_oid| gh_oid == local_oid || is_ancestor(tip, gh_oid))
    })
}

// local branches whose tip is on another GitHub branch, given (name, tip)
pub fn verify_elsewhere(
    repo: &Path,
    owner: &str,
    name: &str,
    branches: &[(String, String)],
) -> Vec<String> {
    // remote branches that contain each tip
    type Plan<'a> = (&'a str, &'a str, Vec<(String, String)>);
    let mut plans: Vec<Plan> = Vec::new();
    for (local, tip) in branches {
        let out = run(git(repo).args([
            "for-each-ref",
            "--contains",
            tip,
            "--format=%(refname:lstrip=3)%00%(objectname)",
            "refs/remotes/origin",
        ]))
        .unwrap_or_default();
        let candidates: Vec<(String, String)> = out
            .lines()
            .filter_map(|line| {
                let (remote, oid) = line.split_once('\0')?;
                (remote != "HEAD").then(|| (remote.to_string(), oid.to_string()))
            })
            .take(MAX_CANDIDATES)
            .collect();
        plans.push((local.as_str(), tip.as_str(), candidates));
    }
    // current GitHub oid of each distinct candidate
    let mut names: Vec<String> = Vec::new();
    for (_, _, candidates) in &plans {
        for (remote, _) in candidates {
            if !names.contains(remote) {
                names.push(remote.clone());
            }
        }
    }
    let mut github: HashMap<String, String> = HashMap::new();
    for chunk in names.chunks(CHUNK) {
        if let Some(raw) = query_chunk(owner, name, chunk) {
            for (n, r) in chunk.iter().zip(raw) {
                if let Some(oid) = r.remote_oid {
                    github.insert(n.clone(), oid);
                }
            }
        }
    }
    plans
        .into_iter()
        .filter(|(_, tip, candidates)| {
            proven_by(candidates, &github, |t, of| is_ancestor(repo, t, of), tip)
        })
        .map(|(local, _, _)| local.to_string())
        .collect()
}

// GitHub status of all rows, repos in a pool
pub fn enrich_all(rows: &mut [Branch]) {
    let mut groups: BTreeMap<PathBuf, Vec<Branch>> = BTreeMap::new();
    for row in rows.iter() {
        groups
            .entry(row.repo_path.clone())
            .or_default()
            .push(row.clone());
    }
    let results = parallel_map(
        groups.into_iter().collect(),
        GH_WORKERS,
        |(repo, items): (PathBuf, Vec<Branch>)| {
            let found = enrich_repo(&repo, &items);
            (repo, found)
        },
    );
    for (repo, found) in results {
        apply_gh(rows, &repo, &found);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::branch::{BranchState, sample_branch};

    const SAMPLE: &str = "p0\t353\tCLOSED\taaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\thttps://github.com/o/r/pull/353\tfalse\n\
p1\t524\tMERGED\tbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\thttps://github.com/o/r/pull/524\tfalse\n\
r0\t\n\
r1\t\n";

    #[test]
    fn origin_forms() {
        let want = Some(("o".to_string(), "r".to_string()));
        assert_eq!(parse_origin("git@github.com:o/r.git"), want);
        assert_eq!(parse_origin("git@github.com:o/r"), want);
        assert_eq!(parse_origin("https://github.com/o/r.git"), want);
        assert_eq!(parse_origin("https://github.com/o/r"), want);
        assert_eq!(parse_origin("ssh://git@github.com/o/r.git"), want);
        assert_eq!(parse_origin("git@gitlab.com:o/r.git"), None);
    }

    #[test]
    fn args_for_two_branches() {
        let args = build_args("o", "r", &["feat/a", "feat/b"]);
        assert!(args.contains(&"owner=o".to_string()));
        assert!(args.contains(&"name=r".to_string()));
        assert!(args.contains(&"b0=feat/a".to_string()));
        assert!(args.contains(&"r0=refs/heads/feat/a".to_string()));
        assert!(args.contains(&"b1=feat/b".to_string()));
        assert!(args.contains(&"r1=refs/heads/feat/b".to_string()));
        let q = query(2);
        for alias in ["p0:", "r0:", "p1:", "r1:"] {
            assert!(q.contains(alias), "missing {alias}");
        }
    }

    #[test]
    fn tsv_sample() {
        let raw = parse_tsv(SAMPLE, 2).unwrap();
        assert_eq!(raw[0].remote_oid, None);
        assert_eq!(raw[0].prs.len(), 1);
        assert_eq!(raw[0].prs[0].state, PrState::Closed);
        assert_eq!(raw[1].prs[0].number, 524);
        assert_eq!(raw[1].prs[0].state, PrState::Merged);
        assert_eq!(raw[1].remote_oid, None);
    }

    #[test]
    fn tsv_missing_ref_line_is_unusable() {
        assert!(parse_tsv("r0\t\n", 2).is_none());
        assert!(parse_tsv("", 1).is_none());
    }

    #[test]
    fn merged_pr_gives_pr_merged_state_through_commit_list() {
        let branch = sample_branch("feat/x", BranchState::LocalOnly);
        let raw = RawGh {
            remote_oid: None,
            prs: vec![RawPr {
                number: 5,
                state: PrState::Merged,
                head_oid: "other-head".to_string(),
                url: "u".to_string(),
                commits: vec!["first".to_string(), branch.tip.clone()],
            }],
        };
        let f = facts_of(Path::new("/nonexistent"), &branch, &raw);
        assert!(f.merged_pr_has_tip);
        assert!(!f.remote_has_tip);
        assert_eq!(f.pr.as_ref().map(|p| p.number), Some(5));
    }

    #[test]
    fn open_pr_commit_list_means_remote_has_tip() {
        let branch = sample_branch("feat/x", BranchState::LocalOnly);
        let raw = RawGh {
            remote_oid: Some("remote-head".to_string()),
            prs: vec![RawPr {
                number: 7,
                state: PrState::Open,
                head_oid: "remote-head".to_string(),
                url: "u".to_string(),
                commits: vec![branch.tip.clone()],
            }],
        };
        let f = facts_of(Path::new("/nonexistent"), &branch, &raw);
        assert!(f.remote_has_tip);
        assert!(!f.merged_pr_has_tip);
    }

    #[test]
    fn archived_output_parses() {
        assert_eq!(parse_archived("true\n"), RepoGh::Known { archived: true });
        assert_eq!(parse_archived("false"), RepoGh::Known { archived: false });
        assert_eq!(parse_archived("null"), RepoGh::Unavailable);
        assert_eq!(parse_archived(""), RepoGh::Unavailable);
    }

    #[test]
    fn closed_pr_with_tip_sets_pr_has_tip() {
        let branch = sample_branch("feat/x", BranchState::LocalOnly);
        let raw = |commits: Vec<String>| RawGh {
            remote_oid: None,
            prs: vec![RawPr {
                number: 9,
                state: PrState::Closed,
                head_oid: "other".to_string(),
                url: "u".to_string(),
                commits,
            }],
        };
        let with = facts_of(
            Path::new("/nonexistent"),
            &branch,
            &raw(vec![branch.tip.clone()]),
        );
        assert!(with.pr_has_tip);
        let without = facts_of(
            Path::new("/nonexistent"),
            &branch,
            &raw(vec!["x".to_string()]),
        );
        assert!(!without.pr_has_tip);
    }

    // facts with the given proof flags
    fn gf(exists: bool, remote_tip: bool, merged: bool, pr_tip: bool) -> GhFacts {
        GhFacts {
            remote_exists: exists,
            remote_has_tip: remote_tip,
            merged_pr_has_tip: merged,
            pr_has_tip: pr_tip,
            other_branch_has_tip: false,
            pr: None,
        }
    }

    #[test]
    fn pick_prefers_covering_then_existing_then_first() {
        let covers = pick(vec![
            gf(true, false, false, false),
            gf(false, false, true, false),
        ]);
        assert!(covers.unwrap().merged_pr_has_tip);
        let exists = pick(vec![
            gf(false, false, false, false),
            gf(true, false, false, false),
        ]);
        assert!(exists.unwrap().remote_exists);
        let mut flagged = gf(false, false, false, false);
        flagged.other_branch_has_tip = true;
        let first = pick(vec![flagged, gf(false, false, false, false)]);
        assert!(first.unwrap().other_branch_has_tip);
        assert!(pick(Vec::new()).is_none());
    }

    #[test]
    fn merged_pr_on_local_name_beats_remote_main() {
        let branch = sample_branch("feat/x", BranchState::Unpushed);
        let pr_commits = vec![branch.tip.clone()];
        let feat = RawGh {
            remote_oid: None,
            prs: vec![RawPr {
                number: 42,
                state: PrState::Merged,
                head_oid: "head".to_string(),
                url: "u".to_string(),
                commits: pr_commits,
            }],
        };
        let main = RawGh {
            remote_oid: Some("other-main".to_string()),
            prs: Vec::new(),
        };
        let candidates = vec![
            facts_of(Path::new("/nonexistent"), &branch, &feat),
            facts_of(Path::new("/nonexistent"), &branch, &main),
        ];
        let picked = pick(candidates).unwrap();
        assert!(picked.merged_pr_has_tip);
    }

    #[test]
    fn candidates_are_local_name_then_upstream() {
        let mut b = sample_branch("feat/x", BranchState::Unpushed);
        b.local.upstream = Some("origin/main".to_string());
        assert_eq!(
            candidate_names(&b),
            vec!["feat/x".to_string(), "main".to_string()]
        );
        b.local.upstream = Some("origin/feat/x".to_string());
        assert_eq!(candidate_names(&b), vec!["feat/x".to_string()]);
    }

    #[test]
    fn proof_by_equal_oid_or_ancestor() {
        let candidates = vec![("feat".to_string(), "local-oid".to_string())];
        let mut github = HashMap::new();
        github.insert("feat".to_string(), "local-oid".to_string());
        assert!(proven_by(&candidates, &github, |_, _| false, "tip"));

        github.insert("feat".to_string(), "moved-oid".to_string());
        assert!(proven_by(&candidates, &github, |_, _| true, "tip"));
        assert!(!proven_by(&candidates, &github, |_, _| false, "tip"));

        github.clear();
        assert!(!proven_by(&candidates, &github, |_, _| true, "tip"));
    }

    #[test]
    fn seven_field_tsv_reads_commits() {
        let text = "p0\t6422\tMERGED\tc8e9\thttps://github.com/o/r/pull/6422\tfalse\ta1,b2\nr0\t\n";
        let raw = parse_tsv(text, 1).unwrap();
        assert_eq!(
            raw[0].prs[0].commits,
            vec!["a1".to_string(), "b2".to_string()]
        );
    }
}
