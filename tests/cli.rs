use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use gitidy::config;

// run the binary with a temp home and config dir
fn gitidy(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_gitidy"))
        .args(args)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env_remove("CODEX_HOME")
        .output()
        .unwrap()
}

#[test]
fn show_config_lists_dirs_and_existence() {
    let home = tempfile::TempDir::new().unwrap();
    fs::create_dir(home.path().join("a")).unwrap();
    let file = home.path().join("cfg.toml");
    fs::write(&file, "clone_dirs = [\"~/a\", \"~/missing\"]\n").unwrap();
    let file_arg = file.to_str().unwrap();

    let out = gitidy(home.path(), &["--show-config", "--config", file_arg]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("config"), "{stdout}");
    assert!(stdout.contains("~/a"), "{stdout}");
    assert!(stdout.contains("~/missing"), "{stdout}");
    assert!(stdout.contains("yes"), "{stdout}");
    assert!(stdout.contains("no"), "{stdout}");
}

#[test]
fn unknown_config_key_exits_two_and_names_file() {
    let home = tempfile::TempDir::new().unwrap();
    let file = home.path().join("bad.toml");
    fs::write(&file, "colour = \"red\"\n").unwrap();

    let out = gitidy(home.path(), &["--list", "--config", file.to_str().unwrap()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr.contains(file.to_str().unwrap()), "{stderr}");
}

#[test]
fn init_config_writes_once() {
    let home = tempfile::TempDir::new().unwrap();
    let file = home.path().join("new").join("config.toml");
    let file_arg = file.to_str().unwrap();

    let first = gitidy(home.path(), &["--init-config", "--config", file_arg]);
    assert_eq!(
        first.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let text = fs::read_to_string(&file).unwrap();
    assert!(config::parse(&text).is_ok());

    fs::write(&file, "depth = 2\n").unwrap();
    let second = gitidy(home.path(), &["--init-config", "--config", file_arg]);
    assert_eq!(second.status.code(), Some(2));
    assert_eq!(fs::read_to_string(&file).unwrap(), "depth = 2\n");
}

#[test]
fn list_without_dirs_to_scan_exits_two() {
    let home = tempfile::TempDir::new().unwrap();
    let out = gitidy(home.path(), &["--list", "--no-github"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr.contains("no directory to scan"), "{stderr}");
}
