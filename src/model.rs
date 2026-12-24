use std::path::PathBuf;
use std::time::SystemTime;

use crate::branch::{BranchState, Gh, content_safe};

// remote facts of the branch of a worktree
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchInfo {
    Loading,
    Unknown,
    Known {
        state: BranchState,
        gh: Gh,
        unpushed: u32,
    },
}

// merge state of a worktree branch
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Missing,
    Broken,
    New,
    Merged,
    Squashed,
    RemoteGone,
    Ahead,
    NoBase,
}

// one linked worktree
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub path: PathBuf,
    pub repo_path: PathBuf,
    pub repo_name: String,
    pub branch: Option<String>,
    pub head: String,
    pub subject: String,
    pub base: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub state: State,
    pub dirty: usize,
    pub changed: usize,
    pub locked: Option<String>,
    pub updated: Option<SystemTime>,
    pub size: Option<u64>,
    pub info: BranchInfo,
}

impl Worktree {
    // branch name, or detached sha
    pub fn name(&self) -> String {
        match &self.branch {
            Some(branch) => branch.clone(),
            None => format!("(detached {})", self.head),
        }
    }

    // dirty or locked needs force
    pub fn needs_force(&self) -> bool {
        self.dirty > 0 || self.locked.is_some() || self.state == State::Broken
    }

    // safe to remove in bulk
    pub fn cleanable(&self) -> bool {
        if self.needs_force() {
            return false;
        }
        match self.state {
            State::Missing => return true,
            State::New => return false,
            _ => {}
        }
        match &self.info {
            BranchInfo::Known { state, gh, .. } => content_safe(*state, gh),
            BranchInfo::Loading => false,
            BranchInfo::Unknown => matches!(self.state, State::Merged | State::Squashed),
        }
    }
}

// clean or dirty row for tests
#[cfg(test)]
pub fn sample_row(name: &str, dirty: usize, locked: Option<&str>) -> Worktree {
    Worktree {
        path: PathBuf::from(format!("/w/{name}")),
        repo_path: PathBuf::from("/r/repo"),
        repo_name: "repo".to_string(),
        branch: Some(name.to_string()),
        head: "abc1234".to_string(),
        subject: "subject".to_string(),
        base: Some("origin/main".to_string()),
        ahead: 0,
        behind: 0,
        state: State::Merged,
        dirty,
        changed: 0,
        locked: locked.map(str::to_string),
        updated: Some(SystemTime::now()),
        size: Some(2048),
        info: BranchInfo::Loading,
    }
}

impl State {
    // short status word
    pub fn label(self) -> &'static str {
        match self {
            State::Missing => "missing",
            State::Broken => "broken",
            State::New => "new",
            State::Merged => "merged",
            State::Squashed => "squashed",
            State::RemoteGone => "remote gone",
            State::Ahead => "ahead",
            State::NoBase => "no base",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::branch::{BranchState, Gh, GhFacts};

    // worktree row with a state and remote facts
    fn wt(state: State, info: BranchInfo) -> Worktree {
        let mut w = sample_row("feat", 0, None);
        w.state = state;
        w.info = info;
        w
    }

    fn known(state: BranchState, gh: Gh) -> BranchInfo {
        BranchInfo::Known {
            state,
            gh,
            unpushed: 0,
        }
    }

    fn confirmed() -> Gh {
        Gh::Known(GhFacts {
            remote_exists: true,
            remote_has_tip: true,
            merged_pr_has_tip: false,
            pr_has_tip: false,
            other_branch_has_tip: false,
            pr: None,
        })
    }

    #[test]
    fn cleanable_rules() {
        let mut dirty = wt(State::Merged, known(BranchState::Merged, Gh::Unavailable));
        dirty.dirty = 1;
        assert!(!dirty.cleanable());

        let mut locked = wt(State::Merged, known(BranchState::Merged, Gh::Unavailable));
        locked.locked = Some("busy".to_string());
        assert!(!locked.cleanable());

        assert!(!wt(State::Broken, known(BranchState::Merged, Gh::Unavailable)).cleanable());
        assert!(wt(State::Missing, BranchInfo::Loading).cleanable());
        assert!(!wt(State::New, known(BranchState::Merged, Gh::Unavailable)).cleanable());
        assert!(wt(State::Ahead, known(BranchState::Pushed, confirmed())).cleanable());
        assert!(!wt(State::Ahead, known(BranchState::Pushed, Gh::Unavailable)).cleanable());
        assert!(!wt(State::Ahead, known(BranchState::LocalOnly, confirmed())).cleanable());
        assert!(!wt(State::Merged, BranchInfo::Loading).cleanable());
        assert!(wt(State::Merged, BranchInfo::Unknown).cleanable());
        assert!(!wt(State::Ahead, BranchInfo::Unknown).cleanable());
    }
}
