use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::git::Containers;

// depth used when the config has none
const DEFAULT_DEPTH: usize = 6;

// clone dirs tried when the config has no clone_dirs key
const DEFAULT_CLONE_DIRS: [&str; 14] = [
    "Git",
    "git",
    "Projects",
    "projects",
    "src",
    "code",
    "Code",
    "dev",
    "Developer",
    "repos",
    "workspace",
    "work",
    "Documents/GitHub",
    "ghq",
];

// keys of the config file, all optional
#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    pub clone_dirs: Option<Vec<String>>,
    pub worktree_dirs: Option<Vec<String>>,
    pub depth: Option<usize>,
    pub github: Option<bool>,
    pub detect: Option<bool>,
}

// dir kind: holds clones or worktrees
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Clone,
    Worktree,
}

// where a scan dir came from
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Arg,
    Config,
    Default,
    Detected(&'static str),
}

// one dir to scan
#[derive(Clone, Debug)]
pub struct ScanDir {
    pub path: PathBuf,
    pub kind: Kind,
    pub source: Source,
    pub exists: bool,
}

// effective settings after all sources
pub struct Settings {
    pub dirs: Vec<ScanDir>,
    pub depth: usize,
    pub github: bool,
    pub zed_dir: Option<PathBuf>,
    pub zed_from_settings: bool,
}

// values read from the environment by main
#[derive(Default)]
pub struct Env {
    pub codex_home: Option<PathBuf>,
    pub zed_settings: Option<String>,
}

impl Settings {
    // paths of the dirs that exist
    pub fn scan_roots(&self) -> Vec<PathBuf> {
        self.dirs
            .iter()
            .filter(|d| d.exists)
            .map(|d| d.path.clone())
            .collect()
    }

    // configured or argument dirs that do not exist
    pub fn missing(&self) -> Vec<&ScanDir> {
        self.dirs
            .iter()
            .filter(|d| !d.exists && matches!(d.source, Source::Config | Source::Arg))
            .collect()
    }

    // worktree containers for empty-parent cleanup
    pub fn containers(&self) -> Containers {
        Containers {
            dirs: self
                .dirs
                .iter()
                .filter(|d| d.kind == Kind::Worktree && d.exists)
                .filter_map(|d| fs::canonicalize(&d.path).ok())
                .collect(),
            relative: self.zed_dir.iter().cloned().collect(),
        }
    }
}

// config file path from XDG_CONFIG_HOME or home
pub fn config_path(xdg_config: Option<&Path>, home: &Path) -> PathBuf {
    match xdg_config.filter(|p| !p.as_os_str().is_empty()) {
        Some(dir) => dir.join("gitidy").join("config.toml"),
        None => home.join(".config").join("gitidy").join("config.toml"),
    }
}

// parse config text
pub fn parse(text: &str) -> Result<FileConfig, String> {
    toml::from_str(text).map_err(|e| e.to_string())
}

// read config file, None when missing
pub fn load(path: &Path) -> Result<Option<FileConfig>, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    parse(&text)
        .map(Some)
        .map_err(|e| format!("{}: {e}", path.display()))
}

// expand ~ and check the path rule
pub fn expand(text: &str, home: &Path) -> Result<PathBuf, String> {
    if text == "~" {
        return Ok(home.to_path_buf());
    }
    if let Some(rest) = text.strip_prefix("~/") {
        return Ok(home.join(rest));
    }
    if Path::new(text).is_absolute() {
        return Ok(PathBuf::from(text));
    }
    Err(format!(
        "invalid path in config: {text:?} (use an absolute path, or start with ~/)"
    ))
}

// scan dirs from the config and defaults, deduped
pub fn resolve(
    file: Option<&FileConfig>,
    args: &[PathBuf],
    home: &Path,
    env: &Env,
) -> Result<Settings, String> {
    let depth = file.and_then(|f| f.depth).unwrap_or(DEFAULT_DEPTH);
    let github = file.and_then(|f| f.github).unwrap_or(true);
    let detect = file.and_then(|f| f.detect).unwrap_or(true);
    if !args.is_empty() {
        let dirs = args
            .iter()
            .map(|p| scan_dir(p.clone(), Kind::Clone, Source::Arg));
        return Ok(Settings {
            dirs: dedupe(dirs.collect()),
            depth,
            github,
            zed_dir: None,
            zed_from_settings: false,
        });
    }

    // clone dirs from config or defaults
    let mut dirs = Vec::new();
    match file.and_then(|f| f.clone_dirs.as_ref()) {
        Some(list) => {
            for text in list {
                let path = expand(text, home)?;
                dirs.push(scan_dir(path, Kind::Clone, Source::Config));
            }
        }
        None => {
            for name in DEFAULT_CLONE_DIRS {
                let path = home.join(name);
                if path.is_dir() {
                    dirs.push(scan_dir(path, Kind::Clone, Source::Default));
                }
            }
        }
    }

    // extra worktree dirs from config
    for text in file
        .and_then(|f| f.worktree_dirs.as_ref())
        .into_iter()
        .flatten()
    {
        let path = expand(text, home)?;
        dirs.push(scan_dir(path, Kind::Worktree, Source::Config));
    }

    // known tool worktree dirs
    let mut zed_dir = None;
    let mut zed_from_settings = false;
    if detect {
        let codex = env
            .codex_home
            .as_ref()
            .map_or_else(|| home.join(".codex"), Clone::clone)
            .join("worktrees");
        let tools = [
            ("herdr", home.join(".herdr").join("worktrees")),
            ("codex", codex),
            ("windsurf", home.join(".windsurf").join("worktrees")),
            ("cursor", home.join(".cursor").join("worktrees")),
            ("conductor", home.join("conductor").join("workspaces")),
        ];
        for (tool, path) in tools {
            if path.is_dir() {
                dirs.push(scan_dir(path, Kind::Worktree, Source::Detected(tool)));
            }
        }
        let zed = env.zed_settings.as_deref().and_then(zed_worktree_dir);
        zed_from_settings = zed.is_some();
        zed_dir = Some(zed.map_or_else(|| PathBuf::from("../worktrees"), PathBuf::from));
    }

    Ok(Settings {
        dirs: dedupe(dirs),
        depth,
        github,
        zed_dir,
        zed_from_settings,
    })
}

// scan dir with exists flag
fn scan_dir(path: PathBuf, kind: Kind, source: Source) -> ScanDir {
    let exists = path.is_dir();
    ScanDir {
        path,
        kind,
        source,
        exists,
    }
}

// keep the first dir of each directory
fn dedupe(dirs: Vec<ScanDir>) -> Vec<ScanDir> {
    let mut seen: Vec<Identity> = Vec::new();
    let mut out = Vec::new();
    for dir in dirs {
        let id = identity(&dir.path);
        if seen.contains(&id) {
            continue;
        }
        seen.push(id);
        out.push(dir);
    }
    out
}

// same dir for existing paths, else the path
#[derive(PartialEq)]
enum Identity {
    Inode(u64, u64),
    Path(PathBuf),
}

// device and inode of an existing dir
fn identity(path: &Path) -> Identity {
    match fs::metadata(path) {
        Ok(meta) if meta.is_dir() => Identity::Inode(meta.dev(), meta.ino()),
        _ => Identity::Path(path.to_path_buf()),
    }
}

// worktree_directory value of Zed settings, None when unusable
pub fn zed_worktree_dir(settings_text: &str) -> Option<String> {
    const KEY: &str = "\"worktree_directory\"";
    for line in settings_text.lines() {
        let line = line.trim();
        if line.starts_with("//") {
            continue;
        }
        let Some(pos) = line.find(KEY) else {
            continue;
        };
        let Some(rest) = line[pos + KEY.len()..].trim_start().strip_prefix(':') else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix('"') else {
            continue;
        };
        let value = &rest[..rest.find('"')?];
        if value.is_empty() || value.contains('\\') || Path::new(value).is_absolute() {
            return None;
        }
        return Some(value.to_string());
    }
    None
}

// config file text for the given clone dirs
pub fn init_text(clone_dirs: &[PathBuf], home: &Path) -> String {
    let list: Vec<String> = clone_dirs
        .iter()
        .map(|dir| toml::Value::String(tilde(dir, home)).to_string())
        .collect();
    format!(
        "# gitidy config\n\n\
# dirs that hold git clones\n\
clone_dirs = [{}]\n\n\
# extra dirs that hold worktrees\n\
worktree_dirs = []\n\n\
# max scan depth below each dir\n\
depth = 6\n\n\
# use gh for pull request facts\n\
github = true\n\n\
# add known tool worktree dirs when they exist\n\
detect = true\n",
        list.join(", ")
    )
}

// path with home as ~
fn tilde(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // home dir and dir helper
    fn home() -> tempfile::TempDir {
        tempfile::TempDir::new().unwrap()
    }

    #[test]
    fn expand_paths() {
        let home = Path::new("/h/me");
        assert_eq!(expand("~", home).unwrap(), PathBuf::from("/h/me"));
        assert_eq!(expand("~/a/b", home).unwrap(), PathBuf::from("/h/me/a/b"));
        assert_eq!(expand("/abs", home).unwrap(), PathBuf::from("/abs"));
        assert!(expand("rel/x", home).unwrap_err().contains("rel/x"));
        assert!(expand("", home).is_err());
    }

    #[test]
    fn parse_full_and_errors() {
        let text = "clone_dirs = [\"~/Git\"]\nworktree_dirs = [\"~/wt\"]\ndepth = 3\ngithub = false\ndetect = false\n";
        let cfg = parse(text).unwrap();
        assert_eq!(
            cfg,
            FileConfig {
                clone_dirs: Some(vec!["~/Git".to_string()]),
                worktree_dirs: Some(vec!["~/wt".to_string()]),
                depth: Some(3),
                github: Some(false),
                detect: Some(false),
            }
        );
        assert!(parse("colour = 1\n").is_err());
        assert!(parse("depth = \"x\"\n").is_err());
    }

    #[test]
    fn defaults_when_no_file() {
        let tmp = home();
        fs::create_dir(tmp.path().join("Projects")).unwrap();
        fs::create_dir(tmp.path().join("src")).unwrap();
        let s = resolve(None, &[], tmp.path(), &Env::default()).unwrap();
        assert_eq!(s.dirs.len(), 2);
        assert_eq!(s.dirs[0].path, tmp.path().join("Projects"));
        assert_eq!(s.dirs[1].path, tmp.path().join("src"));
        assert!(
            s.dirs
                .iter()
                .all(|d| d.kind == Kind::Clone && d.source == Source::Default)
        );
        assert_eq!(s.depth, 6);
        assert!(s.github);
    }

    #[test]
    fn config_dirs_replace_defaults() {
        let tmp = home();
        fs::create_dir(tmp.path().join("a")).unwrap();
        fs::create_dir(tmp.path().join("wt")).unwrap();
        fs::create_dir(tmp.path().join("Projects")).unwrap();
        let file = FileConfig {
            clone_dirs: Some(vec!["~/a".to_string()]),
            worktree_dirs: Some(vec!["~/wt".to_string(), "~/missing".to_string()]),
            ..Default::default()
        };
        let s = resolve(Some(&file), &[], tmp.path(), &Env::default()).unwrap();
        assert_eq!(s.dirs.len(), 3);
        assert_eq!(s.dirs[0].kind, Kind::Clone);
        assert_eq!(s.dirs[0].source, Source::Config);
        assert!(s.dirs[0].exists);
        assert_eq!(s.dirs[1].kind, Kind::Worktree);
        assert_eq!(s.dirs[1].source, Source::Config);
        assert!(s.dirs[1].exists);
        assert!(!s.dirs[2].exists);
        assert_eq!(s.scan_roots().len(), 2);
        let missing = s.missing();
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].path, tmp.path().join("missing"));
    }

    #[test]
    fn detects_tool_dirs() {
        let tmp = home();
        fs::create_dir_all(tmp.path().join(".codex/worktrees")).unwrap();
        fs::create_dir_all(tmp.path().join(".herdr/worktrees")).unwrap();
        let s = resolve(None, &[], tmp.path(), &Env::default()).unwrap();
        assert!(s.dirs.iter().any(|d| d.source == Source::Detected("codex")));
        assert!(s.dirs.iter().any(|d| d.source == Source::Detected("herdr")));
        assert_eq!(s.zed_dir, Some(PathBuf::from("../worktrees")));

        let off = FileConfig {
            detect: Some(false),
            ..Default::default()
        };
        let s = resolve(Some(&off), &[], tmp.path(), &Env::default()).unwrap();
        assert!(s.dirs.iter().all(|d| d.kind == Kind::Clone));
        assert_eq!(s.zed_dir, None);
    }

    #[test]
    fn codex_home_overrides_default() {
        let tmp = home();
        fs::create_dir_all(tmp.path().join(".codex/worktrees")).unwrap();
        let other = tmp.path().join("other-codex");
        fs::create_dir_all(other.join("worktrees")).unwrap();
        let env = Env {
            codex_home: Some(other.clone()),
            zed_settings: None,
        };
        let s = resolve(None, &[], tmp.path(), &env).unwrap();
        let codex: Vec<&ScanDir> = s
            .dirs
            .iter()
            .filter(|d| d.source == Source::Detected("codex"))
            .collect();
        assert_eq!(codex.len(), 1);
        assert_eq!(codex[0].path, other.join("worktrees"));
    }

    #[test]
    fn config_entry_wins_over_detected_duplicate() {
        let tmp = home();
        fs::create_dir_all(tmp.path().join(".herdr/worktrees")).unwrap();
        let file = FileConfig {
            worktree_dirs: Some(vec!["~/.herdr/worktrees".to_string()]),
            ..Default::default()
        };
        let s = resolve(Some(&file), &[], tmp.path(), &Env::default()).unwrap();
        let wt = tmp.path().join(".herdr/worktrees");
        let hits: Vec<&ScanDir> = s.dirs.iter().filter(|d| d.path == wt).collect();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].source, Source::Config);
    }

    #[test]
    fn case_variants_of_one_dir_dedupe() {
        let tmp = home();
        fs::create_dir(tmp.path().join("Git")).unwrap();
        let s = resolve(None, &[], tmp.path(), &Env::default()).unwrap();
        let clones: Vec<&ScanDir> = s.dirs.iter().filter(|d| d.kind == Kind::Clone).collect();
        assert_eq!(clones.len(), 1);
        assert_eq!(clones[0].path, tmp.path().join("Git"));
    }

    #[test]
    fn args_replace_everything() {
        let tmp = home();
        fs::create_dir_all(tmp.path().join(".herdr/worktrees")).unwrap();
        fs::create_dir(tmp.path().join("Projects")).unwrap();
        let arg = tmp.path().join("Projects");
        let file = FileConfig {
            worktree_dirs: Some(vec!["~/.herdr/worktrees".to_string()]),
            ..Default::default()
        };
        let s = resolve(
            Some(&file),
            std::slice::from_ref(&arg),
            tmp.path(),
            &Env::default(),
        )
        .unwrap();
        assert_eq!(s.dirs.len(), 1);
        assert_eq!(s.dirs[0].path, arg);
        assert_eq!(s.dirs[0].source, Source::Arg);
        assert_eq!(s.zed_dir, None);
    }

    #[test]
    fn zed_setting_read_from_env() {
        let tmp = home();
        let text = "// zed\n{\n  // \"worktree_directory\": \"../no\",\n  \"git\": { \"worktree_directory\": \"../wt\", },\n}\n";
        let env = Env {
            codex_home: None,
            zed_settings: Some(text.to_string()),
        };
        let s = resolve(None, &[], tmp.path(), &env).unwrap();
        assert_eq!(s.zed_dir, Some(PathBuf::from("../wt")));
        assert!(s.zed_from_settings);

        let s = resolve(None, &[], tmp.path(), &Env::default()).unwrap();
        assert_eq!(s.zed_dir, Some(PathBuf::from("../worktrees")));
        assert!(!s.zed_from_settings);
    }

    #[test]
    fn zed_value_rules() {
        let commented = "// \"worktree_directory\": \"../x\"\n{}\n";
        assert_eq!(zed_worktree_dir(commented), None);
        assert_eq!(
            zed_worktree_dir("{ \"worktree_directory\": \"/abs\" }"),
            None
        );
        assert_eq!(zed_worktree_dir("{ \"worktree_directory\": \"\" }"), None);
        assert_eq!(
            zed_worktree_dir("{ \"worktree_directory\": \"a\\\\b\" }"),
            None
        );
        assert_eq!(zed_worktree_dir("{ \"tabs\": 1 }"), None);
        assert_eq!(
            zed_worktree_dir("{ \"worktree_directory\": \"../wt\", }"),
            Some("../wt".to_string())
        );
    }

    #[test]
    fn init_text_round_trips() {
        let home = Path::new("/h/me");
        let text = init_text(&[home.join("Git"), PathBuf::from("/opt/x")], home);
        let cfg = parse(&text).unwrap();
        assert_eq!(
            cfg.clone_dirs,
            Some(vec!["~/Git".to_string(), "/opt/x".to_string()])
        );
        assert_eq!(cfg.depth, Some(6));
        assert_eq!(cfg.github, Some(true));
        assert_eq!(cfg.detect, Some(true));
    }

    #[test]
    fn config_path_uses_xdg_or_home() {
        let home = Path::new("/h/me");
        assert_eq!(
            config_path(Some(Path::new("/x")), home),
            PathBuf::from("/x/gitidy/config.toml")
        );
        assert_eq!(
            config_path(None, home),
            PathBuf::from("/h/me/.config/gitidy/config.toml")
        );
    }
}
