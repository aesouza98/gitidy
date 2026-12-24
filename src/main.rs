use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, SystemTime};

use anyhow::Result;
use gitidy::app::{self, Action, App, Msg, SortKey, Tab};
use gitidy::branch::{self, Gh};
use gitidy::branch_tab::{self, BranchSort, is_ctrl_c};
use gitidy::config::{self, Kind, Settings, Source};
use gitidy::git::Containers;
use gitidy::github;
use gitidy::model::Worktree;
use gitidy::repo_tab::{self, RepoSort};
use gitidy::{fmt, parallel_map, repo, scan, ui, ui_branches, ui_repos};
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyEventKind};

const HELP: &str = "\
gitidy - list and delete git worktrees and local branches

usage: gitidy [ROOT]... [--list] [--list-branches] [--list-repos] [--no-github]
              [--depth N] [--config FILE] [--show-config] [--init-config]

  ROOT              scan dirs. ROOT arguments replace the configured dirs
  --list            print the worktree table and exit (read only)
  --list-branches   print the branch table and exit (read only)
  --list-repos      print the repo table and exit (read only)
  --no-github       skip all gh calls (TUI and lists)
  --depth N         max scan depth below each dir (overrides config)
  --config FILE     use this config file
  --show-config     print the settings and scan dirs and exit (read only)
  --init-config     write a config file with the clone dirs and exit
  -h, --help        show this help
  -V, --version     show the version

config: $XDG_CONFIG_HOME/gitidy/config.toml or ~/.config/gitidy/config.toml

TUI keys: 1/2/3 or Tab switch tab. q quits. See README.md for all keys.
";

// parsed command line
struct Cli {
    roots: Vec<PathBuf>,
    depth: Option<usize>,
    list: bool,
    list_branches: bool,
    list_repos: bool,
    no_github: bool,
    config: Option<PathBuf>,
    show_config: bool,
    init_config: bool,
}

// settings for the list modes and TUI
struct Options {
    roots: Vec<PathBuf>,
    depth: usize,
    list: bool,
    list_branches: bool,
    list_repos: bool,
    github: bool,
    log: Option<PathBuf>,
    repo_log: Option<PathBuf>,
    home: Option<PathBuf>,
    containers: Containers,
    missing: usize,
}

// error with exit code
struct Failure {
    code: u8,
    message: String,
}

// usage or config error, exit 2
fn usage(message: impl Into<String>) -> Failure {
    Failure {
        code: 2,
        message: message.into(),
    }
}

fn main() -> ExitCode {
    let cli = match parse_args(std::env::args().skip(1)) {
        Ok(Some(cli)) => cli,
        Ok(None) => return ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("gitidy: {message}");
            eprintln!("try gitidy --help");
            return ExitCode::from(2);
        }
    };
    match start(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            eprintln!("gitidy: {}", failure.message);
            ExitCode::from(failure.code)
        }
    }
}

// parse args, None when help or version ran
fn parse_args(args: impl Iterator<Item = String>) -> Result<Option<Cli>, String> {
    let mut args = args;
    let mut cli = Cli {
        roots: Vec::new(),
        depth: None,
        list: false,
        list_branches: false,
        list_repos: false,
        no_github: false,
        config: None,
        show_config: false,
        init_config: false,
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--list" => cli.list = true,
            "--list-branches" => cli.list_branches = true,
            "--list-repos" => cli.list_repos = true,
            "--no-github" => cli.no_github = true,
            "--show-config" => cli.show_config = true,
            "--init-config" => cli.init_config = true,
            "--config" => {
                let value = args.next().ok_or("--config needs a file")?;
                cli.config = Some(PathBuf::from(value));
            }
            "--depth" => {
                let value = args.next().ok_or("--depth needs a number")?;
                cli.depth = Some(
                    value
                        .parse()
                        .map_err(|_| format!("invalid depth: {value}"))?,
                );
            }
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("gitidy {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            flag if flag.starts_with('-') => return Err(format!("unknown option: {flag}")),
            root => cli.roots.push(PathBuf::from(root)),
        }
    }
    Ok(Some(cli))
}

// read config and settings, then run the mode
fn start(cli: &Cli) -> Result<(), Failure> {
    // read env and config files
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| usage("HOME is not set"))?;
    let xdg_config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let path = match &cli.config {
        Some(path) => path.clone(),
        None => config::config_path(xdg_config.as_deref(), &home),
    };
    if cli.config.is_some() && !cli.init_config && !path.is_file() {
        return Err(usage(format!("config file not found: {}", path.display())));
    }
    let file = config::load(&path).map_err(usage)?;
    let zed_settings = fs::read_to_string(zed_settings_path(xdg_config.as_deref(), &home)).ok();
    let env = config::Env {
        codex_home: std::env::var_os("CODEX_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
        zed_settings,
    };

    // apply cli over config
    let mut settings = config::resolve(file.as_ref(), &cli.roots, &home, &env)
        .map_err(|e| usage(format!("{}: {e}", path.display())))?;
    if let Some(depth) = cli.depth {
        settings.depth = depth;
    }
    if cli.no_github {
        settings.github = false;
    }

    // config commands
    if cli.init_config {
        return init_config(&settings, &path, &home);
    }
    if cli.show_config {
        print!("{}", show_config(&settings, &path, file.is_some(), &home));
        return Ok(());
    }

    // scan or list
    if settings.scan_roots().is_empty() {
        return Err(usage(format!(
            "no directory to scan. Pass a ROOT, or run gitidy --init-config and edit {}.",
            path.display()
        )));
    }
    if cli.list || cli.list_branches || cli.list_repos {
        for dir in settings.missing() {
            eprintln!(
                "gitidy: warning: dir does not exist: {}",
                dir.path.display()
            );
        }
    }
    let options = Options {
        roots: settings.scan_roots(),
        depth: settings.depth,
        list: cli.list,
        list_branches: cli.list_branches,
        list_repos: cli.list_repos,
        github: settings.github,
        log: branch::log_path(),
        repo_log: repo::log_path(),
        home: Some(home),
        containers: settings.containers(),
        missing: settings.missing().len(),
    };
    run(&options).map_err(|err| Failure {
        code: 1,
        message: err.to_string(),
    })
}

// zed settings file path from XDG_CONFIG_HOME or home
fn zed_settings_path(xdg_config: Option<&Path>, home: &Path) -> PathBuf {
    match xdg_config.filter(|p| !p.as_os_str().is_empty()) {
        Some(dir) => dir.join("zed").join("settings.json"),
        None => home.join(".config").join("zed").join("settings.json"),
    }
}

// write the config file, never overwrite
fn init_config(settings: &Settings, path: &Path, home: &Path) -> Result<(), Failure> {
    let clones: Vec<PathBuf> = settings
        .dirs
        .iter()
        .filter(|d| d.kind == Kind::Clone)
        .map(|d| absolute(&d.path))
        .collect();
    let text = config::init_text(&clones, home);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| cannot_write(path, &e))?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| {
            if e.kind() == ErrorKind::AlreadyExists {
                usage(format!("config already exists: {}", path.display()))
            } else {
                cannot_write(path, &e)
            }
        })?;
    file.write_all(text.as_bytes())
        .map_err(|e| cannot_write(path, &e))?;
    println!("wrote {}", path.display());
    Ok(())
}

// error for a failed config write
fn cannot_write(path: &Path, err: &std::io::Error) -> Failure {
    Failure {
        code: 1,
        message: format!("cannot write {}: {err}", path.display()),
    }
}

// absolute path without touching symlinks
fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

// text of --show-config
fn show_config(settings: &Settings, path: &Path, found: bool, home: &Path) -> String {
    let shown = |p: &Path| fmt::shorten_path(p, Some(home));
    let state = if found {
        "found"
    } else {
        "not found, defaults in use"
    };
    let zed = match (&settings.zed_dir, settings.zed_from_settings) {
        (None, _) => "off".to_string(),
        (Some(dir), true) => format!("{} (zed settings)", dir.display()),
        (Some(dir), false) => format!("{} (zed default)", dir.display()),
    };
    let mut out = format!(
        "config   {} ({state})\ndepth    {}\ngithub   {}\nzed      {zed}\n\n",
        shown(path),
        settings.depth,
        settings.github
    );
    let rows: Vec<[String; 4]> = settings
        .dirs
        .iter()
        .map(|d| {
            let kind = match d.kind {
                Kind::Clone => "clone".to_string(),
                Kind::Worktree => "worktree".to_string(),
            };
            let source = match d.source {
                Source::Arg => "arg".to_string(),
                Source::Config => "config".to_string(),
                Source::Default => "default".to_string(),
                Source::Detected(tool) => format!("detected: {tool}"),
            };
            let exists = if d.exists { "yes" } else { "no" };
            [kind, source, exists.to_string(), shown(&d.path)]
        })
        .collect();
    out.push_str(&table(&rows));
    out
}

// aligned table with a header, last column not padded
fn table(rows: &[[String; 4]]) -> String {
    let header = ["KIND", "SOURCE", "EXISTS", "PATH"].map(str::to_string);
    let mut widths = [0usize; 3];
    for row in std::iter::once(&header).chain(rows.iter()) {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.len());
        }
    }
    let mut out = String::new();
    for row in std::iter::once(&header).chain(rows.iter()) {
        let cells: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(i, cell)| match widths.get(i) {
                Some(&width) => format!("{cell:<width$}"),
                None => cell.clone(),
            })
            .collect();
        out.push_str(&cells.join("  "));
        out.push('\n');
    }
    out
}

// list modes or TUI
fn run(options: &Options) -> Result<()> {
    if options.list {
        let mut rows = gitidy::load_rows(&options.roots, options.depth);
        gitidy::fill_sizes(&mut rows);
        for (path, info) in gitidy::worktree_info(&rows, options.github) {
            if let Some(row) = rows.iter_mut().find(|r| r.path == path) {
                row.info = info;
            }
        }
        app::sort_rows(&mut rows, SortKey::Updated);
        print!(
            "{}",
            ui::plain_table(&rows, options.home.as_deref(), SystemTime::now())
        );
        return Ok(());
    }
    if options.list_repos {
        let paths = scan::discover(&options.roots, options.depth);
        let mut rows = repo::load_repos(&paths);
        repo_tab::enrich_repos(&mut rows, options.github);
        let paths: Vec<PathBuf> = rows.iter().map(|r| r.path.clone()).collect();
        let sizes = parallel_map(paths, 4, |path: PathBuf| gitidy::git::dir_size(&path));
        for (row, size) in rows.iter_mut().zip(sizes) {
            row.size = Some(size);
        }
        repo_tab::sort_repos(&mut rows, RepoSort::Updated);
        print!(
            "{}",
            ui_repos::plain_table(&rows, options.home.as_deref(), SystemTime::now())
        );
        return Ok(());
    }
    if options.list_branches {
        let repos = scan::discover(&options.roots, options.depth);
        let mut rows = branch::load_branches(&repos);
        if options.github {
            github::enrich_all(&mut rows);
        } else {
            for row in rows.iter_mut() {
                branch::set_gh(row, Gh::Unavailable);
            }
        }
        branch_tab::sort_branches(&mut rows, BranchSort::RepoName);
        print!(
            "{}",
            ui_branches::plain_table(&rows, options.home.as_deref(), SystemTime::now())
        );
        return Ok(());
    }
    let mut terminal = ratatui::init();
    let result = tui(&mut terminal, options);
    ratatui::restore();
    result
}

// event loop
fn tui(terminal: &mut DefaultTerminal, options: &Options) -> Result<()> {
    let (tx, rx) = mpsc::channel::<Msg>();
    let mut app = App::new(Vec::new(), options.home.clone());
    if options.missing > 0 {
        let text = format!(
            "{} configured dirs do not exist. Run gitidy --show-config.",
            options.missing
        );
        app.set_notice(text, false);
    }
    execute(Action::Refresh, &mut app, &tx, options, false);
    loop {
        terminal.draw(|frame| ui::render(&app, frame))?;
        if event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
            && let Some(action) = app.on_key(key)
            && execute(action, &mut app, &tx, options, is_ctrl_c(key))
        {
            break;
        }
        while let Ok(msg) = rx.try_recv() {
            if let Some(action) = app.on_message(msg) {
                execute(action, &mut app, &tx, options, false);
            }
        }
        if app.quit_done() {
            break;
        }
        app.tick = app.tick.wrapping_add(1);
    }
    Ok(())
}

// scan branches of the active roots
fn start_branch_scan(app: &mut App, tx: &Sender<Msg>, options: &Options) {
    let generation = app.branches.start_scan();
    branch_tab::spawn_branch_scan(
        tx.clone(),
        generation,
        options.roots.clone(),
        options.depth,
        options.github,
    );
}

// scan repos of the active roots
fn start_repo_scan(app: &mut App, tx: &Sender<Msg>, options: &Options) {
    let generation = app.repos.start_scan();
    repo_tab::spawn_repo_scan(
        tx.clone(),
        generation,
        options.roots.clone(),
        options.depth,
        options.github,
    );
}

// run an action, true when quitting
fn execute(
    action: Action,
    app: &mut App,
    tx: &Sender<Msg>,
    options: &Options,
    forced: bool,
) -> bool {
    match action {
        Action::Quit => return app.should_exit(forced),
        Action::Refresh => match app.tab {
            Tab::Worktrees => {
                let generation = app.start_refresh();
                app::spawn_refresh(
                    tx.clone(),
                    generation,
                    options.roots.clone(),
                    options.depth,
                    options.github,
                );
            }
            Tab::Branches => start_branch_scan(app, tx, options),
            Tab::Repos => start_repo_scan(app, tx, options),
        },
        Action::ScanBranches => start_branch_scan(app, tx, options),
        Action::ScanRepos => start_repo_scan(app, tx, options),
        Action::DeleteRepos { items, force } => repo_tab::spawn_repo_delete(
            tx.clone(),
            items,
            force,
            options.home.clone(),
            options.repo_log.clone(),
        ),
        Action::Fetch => {
            let repos = app.start_fetch();
            app::spawn_fetch(tx.clone(), repos);
        }
        Action::Delete { path, force } => match app.find(&path).cloned() {
            Some(row) => app::spawn_remove(tx.clone(), row, force, options.containers.clone()),
            None => app.deleting.retain(|p| p != &path),
        },
        Action::DeleteMany { paths } => {
            let missing: Vec<PathBuf> = paths
                .iter()
                .filter(|p| app.find(p).is_none())
                .cloned()
                .collect();
            let rows: Vec<Worktree> = paths.iter().filter_map(|p| app.find(p).cloned()).collect();
            app.bulk_total = app.bulk_total.saturating_sub(missing.len());
            app.deleting.retain(|d| !missing.contains(d));
            if !rows.is_empty() {
                app::spawn_remove_many(tx.clone(), rows, options.containers.clone());
            }
        }
        Action::Gc { repos } => branch_tab::spawn_gc(tx.clone(), repos),
        Action::DeleteBranches { items } => {
            branch_tab::spawn_branch_delete(tx.clone(), items, options.log.clone());
        }
    }
    false
}
