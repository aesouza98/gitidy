use std::path::Path;
use std::time::SystemTime;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Cell, Paragraph, Row, Table, TableState};

use crate::app::{App, Button, Tab};
use crate::branch::{Branch, BranchState, Gh, PrState, risk_lines};
use crate::branch_tab::{BranchMode, BranchSort, BulkButton};
use crate::fmt::{format_updated, shorten_path, truncate_end, truncate_middle};
use crate::ui::{button_line, error_popup, field, fit, popup, repo_color, tab_bar, updated_style};

// spinner frames
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
// width of the UPDATED column
const UPDATED_W: usize = 23;
// REPO width limits
const REPO_MAX: usize = 24;
// PR width limit
const PR_MAX: usize = 16;

// full screen of the branch tab
pub fn render(app: &App, frame: &mut Frame) {
    let now = SystemTime::now();
    let [title, table, detail, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(7),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    frame.render_widget(Paragraph::new(title_line(app)), title);
    render_table(app, frame, table, now);
    frame.render_widget(detail_panel(app), detail);
    frame.render_widget(Paragraph::new(footer_line(app)), footer);
    let area = frame.area();
    match &app.branches.mode {
        BranchMode::List => {}
        BranchMode::Confirm(button) => confirm_popup(app, *button, frame, area),
        BranchMode::Bulk(button) => bulk_popup(app, *button, frame, area),
        BranchMode::Error(text) => error_popup(text, frame, area),
    }
}

// title with tabs, counts and busy text
fn title_line(app: &App) -> Line<'static> {
    let tab = &app.branches;
    let safe = tab.safe_rows().count();
    let merged = tab.safe_rows().filter(|b| b.merged_group()).count();
    let filter = if tab.safe_only { " [safe only]" } else { "" };
    let mut spans = vec![Span::styled(
        " gitidy ",
        Style::new().add_modifier(Modifier::BOLD | Modifier::REVERSED),
    )];
    spans.extend(tab_bar(Tab::Branches));
    spans.push(Span::raw(format!(
        "  {} branches - {safe} safe to delete ({merged} merged){filter}",
        tab.rows.len()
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
fn is_deleting(app: &App, branch: &Branch) -> bool {
    app.branches
        .deleting
        .iter()
        .any(|(repo, name)| repo == &branch.repo_path && name == &branch.name)
}

// status text without colors
fn status_text(branch: &Branch) -> String {
    status_spans(branch)
        .into_iter()
        .map(|span| span.content.into_owned())
        .collect()
}

// status word and color of a branch state
pub(crate) fn state_text(state: BranchState, gh: &Gh, unpushed: u32) -> (String, Color) {
    match state {
        BranchState::Merged => ("merged".to_string(), Color::Green),
        BranchState::Squashed => ("squashed".to_string(), Color::Green),
        BranchState::PrMerged => ("pr merged".to_string(), Color::Green),
        BranchState::Pushed => {
            let color = if matches!(gh, Gh::Known(_)) {
                Color::Green
            } else {
                Color::Yellow
            };
            ("pushed".to_string(), color)
        }
        BranchState::Unpushed if unpushed == 0 => ("remote differs".to_string(), Color::Yellow),
        BranchState::Unpushed => (format!("{unpushed} unpushed"), Color::Yellow),
        BranchState::RemoteGone => ("remote gone".to_string(), Color::Cyan),
        BranchState::LocalOnly => ("local only".to_string(), Color::LightRed),
    }
}

// colored status parts
fn status_spans(branch: &Branch) -> Vec<Span<'static>> {
    let (text, color) = state_text(branch.state, &branch.gh, branch.local.unpushed);
    let mut spans = vec![Span::styled(text, Style::new().fg(color))];
    if let Some(path) = &branch.checked_out {
        let word = match (path == &branch.repo_path, branch.checkout_dirty) {
            (true, true) => " current dirty",
            (true, false) => " current",
            (false, _) => " worktree",
        };
        let color = if branch.checkout_dirty {
            Color::LightRed
        } else {
            Color::Magenta
        };
        spans.push(Span::styled(word, Style::new().fg(color)));
    }
    spans
}

// PR cell text
pub(crate) fn pr_text(gh: &Gh) -> String {
    match gh {
        Gh::Loading => "…".to_string(),
        Gh::Unavailable => "-".to_string(),
        Gh::Known(facts) => match &facts.pr {
            None => "-".to_string(),
            Some(pr) => {
                let word = match pr.state {
                    PrState::Open => "open",
                    PrState::Merged => "merged",
                    PrState::Closed => "closed",
                };
                format!("#{} {word}", pr.number)
            }
        },
    }
}

// PR cell color
pub(crate) fn pr_style(gh: &Gh) -> Style {
    match gh {
        Gh::Known(facts) => match facts.pr.as_ref().map(|p| p.state) {
            Some(PrState::Merged) => Style::new().fg(Color::Magenta),
            Some(PrState::Open) => Style::new().fg(Color::Green),
            Some(PrState::Closed) => Style::new().fg(Color::Red),
            None => Style::new(),
        },
        _ => Style::new().fg(Color::DarkGray),
    }
}

// column widths for the visible rows
struct Fit {
    name: usize,
    repo: usize,
    path: usize,
    status: usize,
    pr: usize,
}

// widths from the content and the terminal width
fn column_widths(app: &App, rows: &[&Branch], width: usize) -> Fit {
    let home = app.home.as_deref();
    let repo = rows
        .iter()
        .map(|b| b.repo_name.chars().count())
        .max()
        .unwrap_or(0)
        .clamp(4, REPO_MAX);
    let status = rows
        .iter()
        .map(|b| {
            if is_deleting(app, b) {
                "deleting...".chars().count()
            } else {
                status_text(b).chars().count()
            }
        })
        .max()
        .unwrap_or(0)
        .max(6);
    let pr = rows
        .iter()
        .map(|b| pr_text(&b.gh).chars().count())
        .max()
        .unwrap_or(0)
        .clamp(3, PR_MAX);
    let name_natural = rows
        .iter()
        .map(|b| b.name.chars().count())
        .max()
        .unwrap_or(0);
    let path_natural = rows
        .iter()
        .map(|b| shorten_path(&b.repo_path, home).chars().count())
        .max()
        .unwrap_or(0);
    // mark, gaps and highlight take 8 columns
    let rest = width.saturating_sub(1 + repo + status + pr + UPDATED_W + 8);
    let (name, path) = fit(rest, name_natural, path_natural);
    Fit {
        name,
        repo,
        path,
        status,
        pr,
    }
}

// header label with sort arrow
fn header(label: &str, active: bool, arrow: &str) -> String {
    if active {
        format!("{label} {arrow}")
    } else {
        label.to_string()
    }
}

// table of visible branches
fn render_table(app: &App, frame: &mut Frame, area: Rect, now: SystemTime) {
    let tab = &app.branches;
    let visible: Vec<&Branch> = tab.visible().into_iter().map(|i| &tab.rows[i]).collect();
    if visible.is_empty() {
        let text = if tab.scanning {
            "Scanning branches..."
        } else {
            "No local branches found."
        };
        frame.render_widget(
            Paragraph::new(text).style(Style::new().fg(Color::DarkGray)),
            area,
        );
        return;
    }
    let fit = column_widths(app, &visible, area.width as usize);
    let widths = [
        Constraint::Length(1),
        Constraint::Length(fit.name as u16),
        Constraint::Length(fit.repo as u16),
        Constraint::Length(fit.path as u16),
        Constraint::Length(fit.status as u16),
        Constraint::Length(fit.pr as u16),
        Constraint::Length(UPDATED_W as u16),
    ];
    let head = Row::new([
        Cell::from(""),
        Cell::from(header("BRANCH", tab.sort == BranchSort::Name, "▲")),
        Cell::from(header("REPO", tab.sort == BranchSort::RepoName, "▲")),
        Cell::from("PATH"),
        Cell::from(header("STATUS", tab.sort == BranchSort::Status, "▲")),
        Cell::from("PR"),
        Cell::from(header("UPDATED", tab.sort == BranchSort::Updated, "▼")),
    ])
    .style(Style::new().add_modifier(Modifier::BOLD));
    let home = app.home.as_deref();
    let rows: Vec<Row> = visible
        .iter()
        .map(|b| {
            let deleting = is_deleting(app, b);
            let dim = if deleting {
                Style::new().fg(Color::DarkGray)
            } else {
                Style::new()
            };
            let mark = if b.safe() {
                Span::styled("✓", Style::new().fg(Color::Green))
            } else {
                Span::raw(" ")
            };
            let status = if deleting {
                Line::from(Span::styled("deleting...", Style::new().fg(Color::Yellow)))
            } else {
                Line::from(status_spans(b))
            };
            Row::new([
                Cell::from(Line::from(mark)),
                Cell::from(Span::styled(truncate_end(&b.name, fit.name), dim)),
                Cell::from(Span::styled(
                    truncate_end(&b.repo_name, fit.repo),
                    Style::new().fg(repo_color(&b.repo_name)),
                )),
                Cell::from(Span::styled(
                    truncate_middle(&shorten_path(&b.repo_path, home), fit.path),
                    dim,
                )),
                Cell::from(status),
                Cell::from(Span::styled(
                    truncate_end(&pr_text(&b.gh), fit.pr),
                    pr_style(&b.gh),
                )),
                Cell::from(Span::styled(
                    format_updated(b.updated, now),
                    updated_style(b.updated, now),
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

// detail lines of the selected branch
fn detail_panel(app: &App) -> Paragraph<'static> {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(" details ");
    let lines = match app.branches.selected_row() {
        Some(branch) => detail_lines(branch, app.home.as_deref()),
        None => vec![Line::from("No branch selected.")],
    };
    Paragraph::new(lines).block(block)
}

// five detail lines
fn detail_lines(branch: &Branch, home: Option<&Path>) -> Vec<Line<'static>> {
    let label = |text: &str| Span::styled(text.to_string(), Style::new().fg(Color::DarkGray));
    let upstream = branch.local.upstream.as_deref().unwrap_or("none");
    let base = match &branch.base {
        Some(base) => {
            let ahead = branch
                .local
                .ahead
                .map_or("?".to_string(), |n| n.to_string());
            let behind = branch
                .local
                .behind
                .map_or("?".to_string(), |n| n.to_string());
            format!("{base}  ahead {ahead}  behind {behind}")
        }
        None => "none".to_string(),
    };
    let short: String = branch.tip.chars().take(7).collect();
    let pr_url = match &branch.gh {
        Gh::Known(facts) => facts.pr.as_ref().map_or("-".to_string(), |p| p.url.clone()),
        _ => "-".to_string(),
    };
    let checked = branch
        .checked_out
        .as_ref()
        .map_or("-".to_string(), |p| shorten_path(p, home));
    vec![
        Line::from(vec![
            label("repo    "),
            Span::raw(shorten_path(&branch.repo_path, home)),
        ]),
        Line::from(vec![
            label("branch  "),
            Span::raw(format!("{}   upstream {upstream}", branch.name)),
        ]),
        Line::from(vec![label("base    "), Span::raw(base)]),
        Line::from(vec![
            label("tip     "),
            Span::raw(format!("{short} {}", branch.subject)),
        ]),
        Line::from(vec![
            label("pr      "),
            Span::raw(format!("{pr_url}   checked out: {checked}")),
        ]),
    ]
}

// hints and notice of the branch tab
fn footer_line(app: &App) -> Line<'static> {
    let mut spans = vec![Span::styled(
        "↑/↓ j/k move  enter delete  D clean all  s sort  a safe only  r rescan  f fetch  tab/1/2 switch  q quit",
        Style::new().fg(Color::DarkGray),
    )];
    if let Some(notice) = &app.branches.notice {
        let color = if notice.ok { Color::Green } else { Color::Red };
        spans.push(Span::raw("   "));
        spans.push(Span::styled(notice.text.clone(), Style::new().fg(color)));
    }
    Line::from(spans)
}

// reason line of the single pop-up
fn reason(branch: &Branch) -> Option<String> {
    let base = branch.base.as_deref().unwrap_or("base");
    match branch.state {
        BranchState::Merged => Some(format!("Merged into {base}.")),
        BranchState::Squashed => Some(format!("{base} already has its content (squash).")),
        BranchState::PrMerged => Some(match &branch.gh {
            Gh::Known(facts) => facts
                .pr
                .as_ref()
                .map_or("PR is merged on GitHub.".to_string(), |p| {
                    format!("PR #{} is merged on GitHub.", p.number)
                }),
            _ => "PR is merged on GitHub.".to_string(),
        }),
        BranchState::Pushed if matches!(branch.gh, Gh::Known(_)) => {
            Some("The tip is on the remote.".to_string())
        }
        _ => None,
    }
}

// delete pop-up of one branch
fn confirm_popup(app: &App, button: Button, frame: &mut Frame, area: Rect) {
    let Some(branch) = app.branches.selected_row() else {
        return;
    };
    let safe = branch.safe();
    let short: String = branch.tip.chars().take(7).collect();
    let red = Style::new().fg(Color::Red);
    let mut lines = vec![
        field("branch", branch.name.clone()),
        field("repo", branch.repo_name.clone()),
        Line::from(vec![
            Span::styled(format!("{:<8}", "status"), Style::new().fg(Color::DarkGray)),
            Span::raw(status_text(branch)),
        ]),
        field("pr", pr_text(&branch.gh)),
        field("tip", format!("{short} {}", branch.subject)),
        Line::raw(""),
    ];
    if branch.checked_out.as_deref() == Some(branch.repo_path.as_path()) {
        let default = branch.base.as_deref().unwrap_or("base");
        let default = default.strip_prefix("origin/").unwrap_or(default);
        lines.push(Line::raw(format!(
            "The checkout switches to {default} first."
        )));
    }
    if let Some(text) = reason(branch) {
        lines.push(Line::raw(text));
    }
    if !safe {
        for text in risk_lines(branch) {
            lines.push(Line::from(Span::styled(text, red)));
        }
    }
    lines.push(Line::from(Span::styled(
        format!("Restore: git branch {} {short}", branch.name),
        Style::new().fg(Color::DarkGray),
    )));
    lines.push(Line::raw(""));
    let delete_label = if safe {
        "[ Delete ]"
    } else {
        "[ Force delete ]"
    };
    lines.push(button_line(vec![
        ("[ Cancel ]".to_string(), button == Button::Cancel),
        (delete_label.to_string(), button == Button::Delete),
    ]));
    let hint = if safe {
        "n/Esc cancel   y delete   tab/arrows switch   enter confirm"
    } else {
        "n/Esc cancel   Y force delete   tab/arrows switch   enter confirm"
    };
    lines.push(Line::from(Span::styled(
        hint,
        Style::new().fg(Color::DarkGray),
    )));
    popup(frame, area, lines, " Delete branch? ", red);
}

// bulk pop-up for safe branches
fn bulk_popup(app: &App, button: BulkButton, frame: &mut Frame, area: Rect) {
    let tab = &app.branches;
    let count = |state: BranchState| tab.safe_rows().filter(|b| b.state == state).count();
    let repos = {
        let mut repos: Vec<&Path> = tab.safe_rows().map(|b| b.repo_path.as_path()).collect();
        repos.sort();
        repos.dedup();
        repos.len()
    };
    let merged_only = tab.safe_rows().filter(|b| b.merged_group()).count();
    let all_safe = tab.safe_rows().count();
    let red = Style::new().fg(Color::Red);
    let dim = Style::new().fg(Color::DarkGray);
    let mut lines = vec![
        Line::raw(format!(
            "merged {}, squashed {}, pr merged {}, pushed {}",
            count(BranchState::Merged),
            count(BranchState::Squashed),
            count(BranchState::PrMerged),
            count(BranchState::Pushed),
        )),
        Line::raw(format!("in {repos} repos")),
    ];
    let switches = tab.safe_rows().filter(|b| b.checked_out.is_some()).count();
    if switches > 0 {
        lines.push(Line::raw(format!(
            "{switches} checkouts switch to the default branch first."
        )));
    }
    lines.push(Line::from(Span::styled(
        "git gc runs in the repos after the delete.",
        dim,
    )));
    if tab.rows.iter().any(|b| matches!(b.gh, Gh::Loading)) {
        lines.push(Line::from(Span::styled(
            "GitHub status is still loading.",
            Style::new().fg(Color::Yellow),
        )));
    }
    lines.push(Line::raw(""));
    lines.push(button_line(vec![
        ("[ Cancel ]".to_string(), button == BulkButton::Cancel),
        (
            format!("[ Merged only ({merged_only}) ]"),
            button == BulkButton::Merged,
        ),
        (
            format!("[ All safe ({all_safe}) ]"),
            button == BulkButton::All,
        ),
    ]));
    lines.push(Line::from(Span::styled(
        "n/Esc cancel   M merged only   A all safe   tab/arrows switch   enter confirm",
        dim,
    )));
    popup(frame, area, lines, " Delete safe branches? ", red);
}

// plain text table for --list-branches
pub fn plain_table(rows: &[Branch], home: Option<&Path>, now: SystemTime) -> String {
    let header = ["SAFE", "BRANCH", "REPO", "PATH", "STATUS", "PR", "UPDATED"];
    let data: Vec<[String; 7]> = rows
        .iter()
        .map(|b| {
            [
                if b.safe() { "yes" } else { "-" }.to_string(),
                b.name.clone(),
                b.repo_name.clone(),
                shorten_path(&b.repo_path, home),
                status_text(b),
                pr_text(&b.gh),
                format_updated(b.updated, now),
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
    let mut push_line = |cells: [&str; 7]| {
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::*;
    use crate::app::Action;
    use crate::branch::{BranchRef, sample_branch};

    // branch row with a state and a checkout flag
    fn row(name: &str, state: BranchState, checked_out: Option<&str>) -> Branch {
        let mut b = sample_branch(name, state);
        b.checked_out = checked_out.map(PathBuf::from);
        b
    }

    // GitHub facts that confirm the remote tip
    fn known() -> Gh {
        Gh::Known(crate::branch::GhFacts {
            remote_exists: true,
            remote_has_tip: true,
            merged_pr_has_tip: false,
            pr_has_tip: false,
            other_branch_has_tip: false,
            pr: None,
        })
    }

    fn pushed_known(name: &str) -> Branch {
        let mut b = row(name, BranchState::Pushed, None);
        b.gh = known();
        b
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    // app on the branch tab with rows
    fn app_with(rows: Vec<Branch>) -> App {
        let mut app = App::new(Vec::new(), None);
        app.tab = Tab::Branches;
        app.branches.rows = rows;
        app.branches.started = true;
        app
    }

    fn screen_sized(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| render(app, frame)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    fn screen(app: &App) -> String {
        screen_sized(app, 170, 45)
    }

    // refs of a dispatched action
    fn items(action: Option<Action>) -> Vec<BranchRef> {
        match action {
            Some(Action::DeleteBranches { items }) => items,
            other => panic!("expected DeleteBranches, got {other:?}"),
        }
    }

    #[test]
    fn headers_and_row_render() {
        let app = app_with(vec![row("feat-a", BranchState::Merged, None)]);
        let text = screen(&app);
        for header in ["BRANCH", "REPO", "PATH", "STATUS", "PR", "UPDATED"] {
            assert!(text.contains(header), "missing {header}");
        }
        assert!(text.contains("feat-a"));
        assert!(text.contains("merged"));
    }

    #[test]
    fn enter_on_safe_row_then_y_deletes() {
        let mut app = app_with(vec![row("feat-a", BranchState::Merged, None)]);
        assert_eq!(app.on_key(key(KeyCode::Enter)), None);
        assert!(screen(&app).contains("Delete branch?"));
        let found = items(app.on_key(key(KeyCode::Char('y'))));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "feat-a");
    }

    #[test]
    fn unsafe_row_needs_capital_y() {
        let mut local = row("local", BranchState::LocalOnly, None);
        local.local.unpushed = 2;
        let mut app = app_with(vec![local]);
        app.on_key(key(KeyCode::Enter));
        assert!(screen(&app).contains("commits exist only"));
        assert_eq!(app.on_key(key(KeyCode::Char('y'))), None);
        assert_eq!(items(app.on_key(key(KeyCode::Char('Y')))).len(), 1);
    }

    #[test]
    fn checked_out_row_opens_no_pop_up() {
        let mut app = app_with(vec![row("wt", BranchState::Merged, Some("/w/wt"))]);
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.branches.mode, BranchMode::List);
        let notice = app.branches.notice.as_ref().unwrap();
        assert!(notice.text.starts_with("Checked out at /w/wt"));
    }

    #[test]
    fn bulk_pop_up_shows_counts_and_merged_filter() {
        let mut app = app_with(vec![
            row("a", BranchState::Merged, None),
            pushed_known("b"),
            row("c", BranchState::LocalOnly, None),
        ]);
        app.on_key(key(KeyCode::Char('D')));
        let text = screen(&app);
        assert!(text.contains("Merged only (1)"));
        assert!(text.contains("All safe (2)"));
        let merged = items(app.on_key(key(KeyCode::Char('M'))));
        assert_eq!(
            merged.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
            vec!["a"]
        );
    }

    #[test]
    fn bulk_all_safe_skips_unsafe_and_checked_out() {
        let mut app = app_with(vec![
            row("a", BranchState::Merged, None),
            pushed_known("b"),
            row("c", BranchState::Merged, Some("/w/c")),
            row("d", BranchState::LocalOnly, None),
        ]);
        app.on_key(key(KeyCode::Char('D')));
        let all = items(app.on_key(key(KeyCode::Char('A'))));
        let names: Vec<&str> = all.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b"]);
    }

    #[test]
    fn bulk_default_enter_cancels() {
        let mut app = app_with(vec![row("a", BranchState::Merged, None)]);
        app.on_key(key(KeyCode::Char('D')));
        assert_eq!(app.on_key(key(KeyCode::Enter)), None);
        assert_eq!(app.branches.mode, BranchMode::List);
    }

    #[test]
    fn bulk_without_safe_row_sets_notice() {
        let mut app = app_with(vec![row("local", BranchState::LocalOnly, None)]);
        assert_eq!(app.on_key(key(KeyCode::Char('D'))), None);
        assert_eq!(app.branches.mode, BranchMode::List);
        assert_eq!(
            app.branches.notice.as_ref().map(|n| n.text.as_str()),
            Some("No safe branch to delete.")
        );
    }

    #[test]
    fn safe_only_filter_hides_unsafe_rows() {
        let mut app = app_with(vec![
            row("aaa-safe", BranchState::Merged, None),
            row("zzz-unsafe", BranchState::LocalOnly, None),
        ]);
        app.on_key(key(KeyCode::Char('a')));
        let text = screen(&app);
        assert!(text.contains("aaa-safe"));
        assert!(!text.contains("zzz-unsafe"));
        assert!(text.contains("[safe only]"));
    }

    #[test]
    fn plain_table_has_header_and_status() {
        let rows = vec![row("feat-a", BranchState::Pushed, None)];
        let text = plain_table(&rows, None, SystemTime::now());
        assert!(text.starts_with("SAFE"));
        assert!(text.contains("pushed"));
    }

    #[test]
    fn long_name_and_path_fit_at_160_columns() {
        let name = format!("feature/{}", "n".repeat(37));
        let mut b = row(&name, BranchState::Merged, None);
        b.repo_path = PathBuf::from(format!("/w/{}", "p".repeat(59)));
        let app = app_with(vec![b]);
        let text = screen_sized(&app, 160, 35);
        assert!(text.contains(&name));
        assert!(text.contains(&format!("/w/{}", "p".repeat(59))));
    }

    #[test]
    fn unverified_pushed_is_in_no_bulk_set() {
        let mut app = app_with(vec![
            row("pushed-unknown", BranchState::Pushed, None),
            row("merged", BranchState::Merged, None),
        ]);
        app.on_key(key(KeyCode::Char('D')));
        let all = items(app.on_key(key(KeyCode::Char('A'))));
        assert_eq!(
            all.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
            vec!["merged"]
        );
    }

    #[test]
    fn unverified_pushed_row_alone_gives_no_bulk() {
        let mut app = app_with(vec![row("pushed-unknown", BranchState::Pushed, None)]);
        app.on_key(key(KeyCode::Char('D')));
        assert_eq!(app.branches.mode, BranchMode::List);
        assert_eq!(
            app.branches.notice.as_ref().map(|n| n.text.as_str()),
            Some("No safe branch to delete.")
        );
    }

    #[test]
    fn status_texts_remote_differs_and_unverified_pushed() {
        let mut unpushed_zero = row("a", BranchState::Unpushed, None);
        unpushed_zero.local.unpushed = 0;
        let rows = vec![unpushed_zero, row("b", BranchState::Pushed, None)];
        let text = plain_table(&rows, None, SystemTime::now());
        assert!(text.contains("remote differs"));
        assert!(text.contains("pushed"));
    }

    #[test]
    fn current_clean_row_joins_bulk_with_switch_and_gc_lines() {
        let mut current = row("cur", BranchState::Merged, Some("/r/repo"));
        current.base = Some("origin/main".to_string());
        let mut app = app_with(vec![current, row("other", BranchState::Merged, None)]);
        app.on_key(key(KeyCode::Char('D')));
        let text = screen(&app);
        assert!(text.contains("checkouts switch to the default branch first."));
        assert!(text.contains("git gc runs in the repos after the delete."));
        let all = items(app.on_key(key(KeyCode::Char('A'))));
        let cur = all.iter().find(|i| i.name == "cur").unwrap();
        assert_eq!(cur.switch_to.as_deref(), Some("main"));
    }

    #[test]
    fn enter_on_current_rows() {
        let mut clean = row("cur", BranchState::Merged, Some("/r/repo"));
        clean.base = Some("origin/main".to_string());
        let mut app = app_with(vec![clean]);
        app.on_key(key(KeyCode::Enter));
        assert!(screen(&app).contains("The checkout switches to main first."));

        let mut dirty = row("cur", BranchState::Merged, Some("/r/repo"));
        dirty.base = Some("origin/main".to_string());
        dirty.checkout_dirty = true;
        let mut app = app_with(vec![dirty]);
        assert_eq!(app.on_key(key(KeyCode::Enter)), None);
        assert_eq!(app.branches.mode, BranchMode::List);
        assert_eq!(
            app.branches.notice.as_ref().map(|n| n.text.as_str()),
            Some("The checkout has uncommitted changes. Commit or stash first.")
        );
    }
}
