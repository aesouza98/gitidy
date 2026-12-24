use std::path::Path;
use std::time::SystemTime;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Cell, Paragraph, Row, Table, TableState};

use crate::app::{App, Button, Tab};
use crate::fmt::{format_updated, human_size, shorten_path, truncate_end, truncate_middle};
use crate::repo::{Origin, Problem, Repo, RepoGh};
use crate::repo_tab::{RepoMode, RepoSort};
use crate::ui::{
    button_line, error_popup, field, fit, popup, size_style, size_text, tab_bar, updated_style,
};
use crate::ui_branches::state_text;

// spinner frames
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
// width of the SIZE column
const SIZE_W: usize = 10;
// width of the UPDATED column
const UPDATED_W: usize = 23;
// branch names shown in the detail and pop-up
const NAMES_SHOWN: usize = 3;
// ignored paths shown in the detail
const IGNORED_SHOWN: usize = 5;

// full screen of the repo tab
pub fn render(app: &App, frame: &mut Frame) {
    let now = SystemTime::now();
    let [title, table, detail, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(8),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    frame.render_widget(Paragraph::new(title_line(app)), title);
    render_table(app, frame, table, now);
    frame.render_widget(detail_panel(app), detail);
    frame.render_widget(Paragraph::new(footer_line(app)), footer);
    let area = frame.area();
    match &app.repos.mode {
        RepoMode::List => {}
        RepoMode::Confirm(button) => confirm_popup(app, *button, frame, area),
        RepoMode::Bulk(button) => bulk_popup(app, *button, frame, area),
        RepoMode::Error(text) => error_popup(text, frame, area),
    }
}

// title with tabs, counts and busy text
fn title_line(app: &App) -> Line<'static> {
    let tab = &app.repos;
    let safe = tab.safe_rows().count();
    let filter = if tab.safe_only { " [safe only]" } else { "" };
    let mut spans = vec![Span::styled(
        " gitidy ",
        Style::new().add_modifier(Modifier::BOLD | Modifier::REVERSED),
    )];
    spans.extend(tab_bar(Tab::Repos));
    spans.push(Span::raw(format!(
        "  {} repos - {safe} safe to delete - {} marked{filter}",
        tab.rows.len(),
        tab.marked.len()
    )));
    let busy = tab
        .busy_text()
        .or_else(|| app.fetching.map(|n| format!("Fetching {n} repos...")));
    if let Some(busy) = busy {
        let frame = SPINNER[(app.tick as usize) % SPINNER.len()];
        let quit = if app.quit_pending {
            " quit after it finishes"
        } else {
            ""
        };
        spans.push(Span::styled(
            format!("  {frame} {busy}{quit}"),
            Style::new().fg(Color::Cyan),
        ));
    }
    Line::from(spans)
}

// deleting flag of a row
fn is_deleting(app: &App, repo: &Repo) -> bool {
    app.repos.deleting.contains(&repo.path)
}

// status color: green safe, yellow unverified only, red otherwise
fn status_style(repo: &Repo) -> Style {
    if repo.safe() {
        return Style::new().fg(Color::Green);
    }
    let soft = repo.problems().iter().all(|p| {
        matches!(
            p,
            Problem::Checking | Problem::Unverified | Problem::NotGitHub
        )
    });
    if soft {
        Style::new().fg(Color::Yellow)
    } else {
        Style::new().fg(Color::Red)
    }
}

// column widths from the rows and the terminal width
struct Fit {
    name: usize,
    path: usize,
    status: usize,
}

// widths from the content and the terminal width
fn column_widths(app: &App, rows: &[&Repo], width: usize) -> Fit {
    let home = app.home.as_deref();
    let name_natural = rows
        .iter()
        .map(|r| r.name.chars().count())
        .max()
        .unwrap_or(0)
        .clamp(4, 24);
    let status = rows
        .iter()
        .map(|r| {
            if is_deleting(app, r) {
                "deleting...".chars().count()
            } else {
                r.status_text().chars().count()
            }
        })
        .max()
        .unwrap_or(0)
        .max(6);
    let path_natural = rows
        .iter()
        .map(|r| shorten_path(&r.path, home).chars().count())
        .max()
        .unwrap_or(0);
    // mark, gaps and highlight take 9 columns
    let rest = width.saturating_sub(2 + SIZE_W + status + UPDATED_W + 9);
    let (name, path) = fit(rest, name_natural, path_natural);
    Fit { name, path, status }
}

// header label with sort arrow
fn header(label: &str, active: bool, arrow: &str) -> String {
    if active {
        format!("{label} {arrow}")
    } else {
        label.to_string()
    }
}

// table of visible repos
fn render_table(app: &App, frame: &mut Frame, area: Rect, now: SystemTime) {
    let tab = &app.repos;
    let visible: Vec<&Repo> = tab.visible().into_iter().map(|i| &tab.rows[i]).collect();
    if visible.is_empty() {
        let text = if tab.scanning {
            "Scanning repos..."
        } else {
            "No git clones found."
        };
        frame.render_widget(
            Paragraph::new(text).style(Style::new().fg(Color::DarkGray)),
            area,
        );
        return;
    }
    let fit = column_widths(app, &visible, area.width as usize);
    let widths = [
        Constraint::Length(2),
        Constraint::Length(fit.name as u16),
        Constraint::Length(fit.path as u16),
        Constraint::Length(SIZE_W as u16),
        Constraint::Length(fit.status as u16),
        Constraint::Length(UPDATED_W as u16),
    ];
    let head = Row::new([
        Cell::from(""),
        Cell::from(header("NAME", tab.sort == RepoSort::Name, "▲")),
        Cell::from("PATH"),
        Cell::from(header("SIZE", tab.sort == RepoSort::Size, "▼")),
        Cell::from(header("STATUS", tab.sort == RepoSort::Status, "▲")),
        Cell::from(header("UPDATED", tab.sort == RepoSort::Updated, "▲")),
    ])
    .style(Style::new().add_modifier(Modifier::BOLD));
    let home = app.home.as_deref();
    let rows: Vec<Row> = visible
        .iter()
        .map(|r| {
            let deleting = is_deleting(app, r);
            let dim = if deleting {
                Style::new().fg(Color::DarkGray)
            } else {
                Style::new()
            };
            let mark = if tab.marked.contains(&r.path) {
                Span::styled("●", Style::new().fg(Color::Yellow))
            } else if r.safe() {
                Span::styled("✓", Style::new().fg(Color::Green))
            } else {
                Span::raw(" ")
            };
            let status = if deleting {
                Line::from(Span::styled("deleting...", Style::new().fg(Color::Yellow)))
            } else {
                Line::from(Span::styled(r.status_text(), status_style(r)))
            };
            Row::new([
                Cell::from(Line::from(mark)),
                Cell::from(Span::styled(truncate_end(&r.name, fit.name), dim)),
                Cell::from(Span::styled(
                    truncate_middle(&shorten_path(&r.path, home), fit.path),
                    dim,
                )),
                Cell::from(Span::styled(size_text(r.size), size_style(r.size))),
                Cell::from(status),
                Cell::from(Span::styled(
                    format_updated(r.updated, now),
                    updated_style(r.updated, now),
                )),
            ])
        })
        .collect();
    let table = Table::new(rows, widths)
        .header(head)
        .column_spacing(1)
        .highlight_symbol("▶ ")
        .row_highlight_style(
            Style::new()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        );
    let mut state = TableState::default().with_selected(Some(tab.selected));
    frame.render_stateful_widget(table, area, &mut state);
}

// detail lines of the selected repo
fn detail_panel(app: &App) -> Paragraph<'static> {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(" details ");
    let lines = match app.repos.selected_row() {
        Some(repo) => detail_lines(repo, app.home.as_deref()),
        None => vec![Line::from("No repo selected.")],
    };
    Paragraph::new(lines).block(block)
}

// origin text: owner/name, url or dash
fn origin_text(repo: &Repo) -> String {
    match &repo.origin {
        Origin::None => "-".to_string(),
        Origin::Other(url) => url.clone(),
        Origin::GitHub { owner, name, .. } => {
            let archived = match repo.gh {
                RepoGh::Known { archived: true } => " (archived)",
                _ => "",
            };
            format!("{owner}/{name}{archived}")
        }
    }
}

// six detail lines of a repo
fn detail_lines(repo: &Repo, home: Option<&Path>) -> Vec<Line<'static>> {
    let label = |text: &str| Span::styled(text.to_string(), Style::new().fg(Color::DarkGray));
    let head = match &repo.head {
        Some(branch) => format!(
            "{branch}   last commit {}",
            format_updated(repo.head_time, SystemTime::now())
        ),
        None => {
            let short: String = repo.head_sha.chars().take(7).collect();
            format!("detached {short}")
        }
    };
    let problem: Vec<String> = repo
        .problem_branches()
        .iter()
        .take(NAMES_SHOWN)
        .map(|b| {
            format!(
                "{} ({})",
                b.name,
                state_text(b.state, &b.gh, b.local.unpushed).0
            )
        })
        .collect();
    let on_github = matches!(repo.origin, Origin::GitHub { .. });
    let branches = if problem.is_empty() && on_github {
        format!("{} local, all on GitHub", repo.branches.len())
    } else if problem.is_empty() {
        format!("{} local", repo.branches.len())
    } else {
        format!(
            "{} local, not on GitHub: {}",
            repo.branches.len(),
            problem.join(", ")
        )
    };
    let ignored = if repo.ignored.is_empty() {
        "-".to_string()
    } else {
        let shown: Vec<&str> = repo
            .ignored
            .iter()
            .take(IGNORED_SHOWN)
            .map(String::as_str)
            .collect();
        let more = repo.ignored.len().saturating_sub(IGNORED_SHOWN);
        if more > 0 {
            format!("{} (+{more})", shown.join(", "))
        } else {
            shown.join(", ")
        }
    };
    vec![
        Line::from(vec![
            label("path      "),
            Span::raw(shorten_path(&repo.path, home)),
        ]),
        Line::from(vec![label("origin    "), Span::raw(origin_text(repo))]),
        Line::from(vec![label("head      "), Span::raw(head)]),
        Line::from(vec![label("branches  "), Span::raw(branches)]),
        Line::from(vec![
            label("local     "),
            Span::raw(format!(
                "{} uncommitted or untracked, {} stashes, {} worktrees",
                repo.dirty, repo.stashes, repo.worktrees
            )),
        ]),
        Line::from(vec![label("ignored   "), Span::raw(ignored)]),
    ]
}

// hints and notice of the repo tab
fn footer_line(app: &App) -> Line<'static> {
    let mut spans = vec![Span::styled(
        "↑/↓ j/k move  space mark  enter delete  D delete marked  s sort  a safe only  r rescan  f fetch  tab/1/2/3 switch  q quit",
        Style::new().fg(Color::DarkGray),
    )];
    if let Some(notice) = &app.repos.notice {
        let color = if notice.ok { Color::Green } else { Color::Red };
        spans.push(Span::raw("   "));
        spans.push(Span::styled(notice.text.clone(), Style::new().fg(color)));
    }
    Line::from(spans)
}

// delete pop-up of one repo
fn confirm_popup(app: &App, button: Button, frame: &mut Frame, area: Rect) {
    let Some(repo) = app.repos.selected_row() else {
        return;
    };
    let safe = repo.safe();
    let red = Style::new().fg(Color::Red);
    let yellow = Style::new().fg(Color::Yellow);
    let dim = Style::new().fg(Color::DarkGray);
    let mut lines = vec![
        field("repo", repo.name.clone()),
        field("path", shorten_path(&repo.path, app.home.as_deref())),
        field("size", size_text(repo.size)),
        Line::raw(""),
    ];
    for problem in repo.problems() {
        lines.push(Line::from(Span::styled(problem.line(), red)));
    }
    let names: Vec<&str> = repo
        .problem_branches()
        .iter()
        .take(NAMES_SHOWN + 2)
        .map(|b| b.name.as_str())
        .collect();
    if !names.is_empty() {
        lines.push(Line::from(Span::styled(
            format!("Branches: {}", names.join(", ")),
            red,
        )));
    }
    if !repo.ignored.is_empty() {
        let shown: Vec<&str> = repo
            .ignored
            .iter()
            .take(IGNORED_SHOWN)
            .map(String::as_str)
            .collect();
        let more = repo.ignored.len().saturating_sub(IGNORED_SHOWN);
        let tail = if more > 0 {
            format!(" (+{more})")
        } else {
            String::new()
        };
        lines.push(Line::from(Span::styled(
            format!("Ignored files are deleted too: {}{tail}", shown.join(", ")),
            yellow,
        )));
    }
    lines.push(Line::raw(
        "This deletes the directory on this machine. GitHub is not changed.",
    ));
    lines.push(Line::from(Span::styled(
        "The delete is permanent. It is not moved to the Trash.",
        dim,
    )));
    lines.push(Line::raw(""));
    let delete_label = if safe {
        "[ Delete ]"
    } else {
        "[ Y: force delete ]"
    };
    lines.push(button_line(vec![
        ("[ Cancel ]".to_string(), button == Button::Cancel),
        (delete_label.to_string(), button == Button::Delete),
    ]));
    let hint = if safe {
        "n/Esc cancel   y delete   tab/arrows switch   enter confirm"
    } else {
        "n/Esc cancel   Y force delete   tab/arrows switch"
    };
    lines.push(Line::from(Span::styled(hint, dim)));
    popup(frame, area, lines, " Delete repo? ", red);
}

// bulk pop-up for the marked repos
fn bulk_popup(app: &App, button: Button, frame: &mut Frame, area: Rect) {
    let tab = &app.repos;
    let marked: Vec<&Repo> = tab
        .rows
        .iter()
        .filter(|r| tab.marked.contains(&r.path))
        .collect();
    let safe: Vec<&&Repo> = marked.iter().filter(|r| r.safe()).collect();
    let skipped = marked.len() - safe.len();
    let total: u64 = safe.iter().filter_map(|r| r.size).sum();
    let red = Style::new().fg(Color::Red);
    let dim = Style::new().fg(Color::DarkGray);
    let mut lines = vec![
        Line::raw(format!(
            "{} marked. {} safe repos will be deleted ({} on disk). {skipped} not safe are skipped.",
            marked.len(),
            safe.len(),
            human_size(total),
        )),
        Line::from(Span::styled(
            "The delete is permanent. It is not moved to the Trash.",
            dim,
        )),
        Line::raw(""),
    ];
    lines.push(button_line(vec![
        ("[ Cancel ]".to_string(), button == Button::Cancel),
        (
            format!("[ Delete ({}) ]", safe.len()),
            button == Button::Delete,
        ),
    ]));
    lines.push(Line::from(Span::styled(
        "n/Esc cancel   A delete safe   tab/arrows switch   enter confirm",
        dim,
    )));
    popup(frame, area, lines, " Delete marked repos? ", red);
}

// plain text table for --list-repos
pub fn plain_table(rows: &[Repo], home: Option<&Path>, now: SystemTime) -> String {
    let header = ["SAFE", "NAME", "PATH", "SIZE", "STATUS", "UPDATED"];
    let data: Vec<[String; 6]> = rows
        .iter()
        .map(|r| {
            [
                if r.safe() { "yes" } else { "-" }.to_string(),
                r.name.clone(),
                shorten_path(&r.path, home),
                r.size.map_or("-".to_string(), human_size),
                r.status_text(),
                format_updated(r.updated, now),
            ]
        })
        .collect();
    let mut widths = header.map(str::len);
    for cells in &data {
        for (width, cell) in widths.iter_mut().zip(cells) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    let mut push_line = |cells: [&str; 6]| {
        let line: Vec<String> = cells
            .iter()
            .enumerate()
            .map(|(i, cell)| format!("{cell:<w$}", w = widths[i]))
            .collect();
        out.push_str(line.join("  ").trim_end());
        out.push('\n');
    };
    push_line(header);
    for cells in &data {
        push_line(cells.each_ref().map(String::as_str));
    }
    out
}
