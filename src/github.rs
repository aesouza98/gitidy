use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::branch::{Branch, Gh, GhFacts, Pr, PrState, apply_gh};
use crate::git::{git, run};
use crate::parallel_map;

// branches per graphql call
const CHUNK: usize = 40;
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
fn facts(repo: &Path, branch: &Branch, raw: &RawGh) -> Gh {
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
    Gh::Known(GhFacts {
        remote_exists: raw.remote_oid.is_some(),
        remote_has_tip,
        merged_pr_has_tip,
        pr: shown,
    })
}

// origin of a repo as owner and name
fn origin_of(repo: &Path) -> Option<(String, String)> {
    let url = run(git(repo).args(["remote", "get-url", "origin"])).ok()?;
    parse_origin(&url)
}

// remote branch name of a local branch
fn remote_name(branch: &Branch) -> String {
    branch
        .local
        .upstream
        .as_deref()
        .and_then(|u| u.strip_prefix("origin/"))
        .unwrap_or(&branch.name)
        .to_string()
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
    let mut out = Vec::new();
    for chunk in branches.chunks(CHUNK) {
        let names: Vec<String> = chunk.iter().map(remote_name).collect();
        match query_chunk(&owner, &name, &names) {
            Some(raw) => out.extend(
                chunk
                    .iter()
                    .zip(&raw)
                    .map(|(b, r)| (b.name.clone(), facts(repo, b, r))),
            ),
            None => out.extend(chunk.iter().map(|b| (b.name.clone(), Gh::Unavailable))),
        }
    }
    out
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
        let gh = facts(Path::new("/nonexistent"), &branch, &raw);
        let Gh::Known(f) = &gh else {
            panic!("not known")
        };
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
        let gh = facts(Path::new("/nonexistent"), &branch, &raw);
        let Gh::Known(f) = &gh else {
            panic!("not known")
        };
        assert!(f.remote_has_tip);
        assert!(!f.merged_pr_has_tip);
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
