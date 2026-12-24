use std::path::Path;
use std::time::{Duration, SystemTime};

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Cell, Clear, Paragraph, Row, Table, TableState, Wrap};

use crate::app::{App, Button, Mode, SortKey, Tab};
use crate::fmt::{format_updated, human_size, shorten_path, truncate_end, truncate_middle};
use std::collections::BTreeMap;

use crate::app::CleanButton;
use crate::branch::Gh;
use crate::model::{BranchInfo, State, Worktree};
use crate::ui_branches::{pr_style, pr_text, state_text};

// spinner frames
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
// colors for repo names
const REPO_PALETTE: [Color; 6] = [
    Color::LightBlue,
    Color::LightGreen,
    Color::LightMagenta,
    Color::LightCyan,
    Color::LightYellow,
    Color::White,
];
const SIZE_W: usize = 10;
const UPDATED_W: usize = 23;
// spacing between columns and highlight symbol
const GAPS_W: usize = 9;
const GIB: u64 = 1 << 30;
const MIB100: u64 = 100 << 20;
const DAY: Duration = Duration::from_secs(86_400);

// full screen
pub fn render(app: &App, frame: &mut Frame) {
    if app.tab == Tab::Branches {
        crate::ui_branches::render(app, frame);
        return;
    }
    if app.tab == Tab::Repos {
        crate::ui_repos::render(app, frame);
        return;
    }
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
    match &app.mode {
        Mode::List => {}
        Mode::Confirm(button) => confirm_popup(app, *button, frame, area),
        Mode::Bulk(button) => clean_popup(app, *button, frame, area),
        Mode::Error(text) => error_popup(text, frame, area),
    }
}

// title with counts and busy text
fn title_line(app: &App) -> Line<'static> {
    let safe = app.rows.iter().filter(|r| r.cleanable()).count();
    let mut spans = vec![
        Span::styled(
            " gitidy ",
            Style::new().add_modifier(Modifier::BOLD | Modifier::REVERSED),
        ),
        Span::raw(format!(
            "  {} worktrees - {safe} safe to delete - total {}",
            app.rows.len(),
            total_text(app)
        )),
    ];
    spans.splice(1..1, tab_bar(Tab::Worktrees));
    if let Some(busy) = busy_text(app) {
        let frame = SPINNER[(app.tick as usize) % SPINNER.len()];
        spans.push(Span::styled(
            format!("  {frame} {busy}"),
            Style::new().fg(Color::Cyan),
        ));
    }
    Line::from(spans)
}

// total size or dots while sizing
fn total_text(app: &App) -> String {
    if app.rows.iter().any(|r| r.size.is_none()) {
        return "…".to_string();
    }
    human_size(app.rows.iter().filter_map(|r| r.size).sum())
}

// busy message, first active task
fn busy_text(app: &App) -> Option<String> {
    if app.scanning {
        return Some("Scanning...".to_string());
    }
    if let Some(count) = app.fetching {
        return Some(format!("Fetching {count} repos..."));
    }
    if app.bulk_total > 0 {
        let done = app.bulk_total.saturating_sub(app.deleting.len());
        return Some(format!("Removing {done}/{} worktrees...", app.bulk_total));
    }
    app.deleting.first().map(|path| {
        let name = app
            .find(path)
            .map(Worktree::name)
            .unwrap_or_else(|| path.display().to_string());
        if app.quit_pending {
            format!("Deleting {name}... quit after it finishes")
        } else {
            format!("Deleting {name}...")
        }
    })
}

// table of worktrees
fn render_table(app: &App, frame: &mut Frame, area: Rect, now: SystemTime) {
    if app.rows.is_empty() {
        let text = if app.scanning {
            "Scanning..."
        } else {
            "No linked worktrees found."
        };
        frame.render_widget(
            Paragraph::new(text).style(Style::new().fg(Color::DarkGray)),
            area,
        );
        return;
    }
    let fit = column_widths(app, area.width as usize);
    let widths = [
        Constraint::Length(1),
        Constraint::Length(fit.name as u16),
        Constraint::Length(fit.repo as u16),
        Constraint::Length(fit.path as u16),
        Constraint::Length(SIZE_W as u16),
        Constraint::Length(fit.status as u16),
        Constraint::Length(fit.pr as u16),
        Constraint::Length(UPDATED_W as u16),
    ];
    let header = Row::new([
        Cell::from(""),
        Cell::from(header_label("NAME", SortKey::Name, app.sort)),
        Cell::from(header_label("REPO", SortKey::Repo, app.sort)),
        Cell::from("PATH"),
        Cell::from(header_label("SIZE", SortKey::Size, app.sort)),
        Cell::from(header_label("STATUS", SortKey::Status, app.sort)),
        Cell::from("PR"),
        Cell::from(header_label("UPDATED", SortKey::Updated, app.sort)),
    ])
    .style(Style::new().add_modifier(Modifier::BOLD));
    let home = app.home.as_deref();
    let rows: Vec<Row> = app
        .rows
        .iter()
        .map(|wt| {
            let deleting = app.deleting.contains(&wt.path);
            let dim = if deleting {
                Style::new().fg(Color::DarkGray)
            } else {
                Style::new()
            };
            let status = if deleting {
                Line::from(Span::styled("deleting...", Style::new().fg(Color::Yellow)))
            } else {
                Line::from(status_spans(wt))
            };
            let gh = info_gh(wt);
            let mark = if wt.cleanable() {
                Span::styled("✓", Style::new().fg(Color::Green))
            } else {
                Span::raw(" ")
            };
            Row::new([
                Cell::from(Line::from(mark)),
                Cell::from(Span::styled(truncate_end(&wt.name(), fit.name), dim)),
                Cell::from(Span::styled(
                    truncate_end(&wt.repo_name, fit.repo),
                    Style::new().fg(repo_color(&wt.repo_name)),
                )),
                Cell::from(Span::styled(
                    truncate_middle(&shorten_path(&wt.path, home), fit.path),
                    dim,
                )),
                Cell::from(
                    Line::from(Span::styled(size_text(wt.size), size_style(wt.size)))
                        .right_aligned(),
                ),
                Cell::from(status),
                Cell::from(Span::styled(
                    truncate_end(&pr_text(&gh), fit.pr),
                    pr_style(&gh),
                )),
                Cell::from(Span::styled(
                    format_updated(wt.updated, now),
                    updated_style(wt.updated, now),
                )),
            ])
        })
        .collect();
    let table = Table::new(rows, widths)
        .header(header)
        .column_spacing(1)
        .highlight_symbol("▶ ")
        .row_highlight_style(
            Style::new()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        );
    let mut state = TableState::default().with_selected(Some(app.selected));
    frame.render_stateful_widget(table, area, &mut state);
}

// column widths fitted to the rows
struct Widths {
    name: usize,
    repo: usize,
    path: usize,
    status: usize,
    pr: usize,
}

// status cell width, dots for deleting rows
fn status_len(app: &App, wt: &Worktree) -> usize {
    if app.deleting.contains(&wt.path) {
        "deleting...".chars().count()
    } else {
        status_plain(wt).chars().count()
    }
}

// name and path share the space left by the other columns
fn column_widths(app: &App, width: usize) -> Widths {
    let home = app.home.as_deref();
    let repo = app
        .rows
        .iter()
        .map(|r| r.repo_name.chars().count())
        .max()
        .unwrap_or(0)
        .clamp(4, 24);
    let status = app
        .rows
        .iter()
        .map(|r| status_len(app, r))
        .max()
        .unwrap_or(0)
        .max(6);
    let pr = app
        .rows
        .iter()
        .map(|r| pr_text(&info_gh(r)).chars().count())
        .max()
        .unwrap_or(0)
        .clamp(2, 16);
    let name_natural = app
        .rows
        .iter()
        .map(|r| r.name().chars().count())
        .max()
        .unwrap_or(0);
    let path_natural = app
        .rows
        .iter()
        .map(|r| shorten_path(&r.path, home).chars().count())
        .max()
        .unwrap_or(0);
    let rest = width.saturating_sub(1 + repo + SIZE_W + status + pr + UPDATED_W + GAPS_W);
    let (name, path) = fit(rest, name_natural, path_natural);
    Widths {
        name,
        repo,
        path,
        status,
        pr,
    }
}

// column label with sort arrow
fn header_label(label: &str, key: SortKey, sort: SortKey) -> String {
    if key != sort {
        return label.to_string();
    }
    let arrow = if key.descending() { "▼" } else { "▲" };
    format!("{label} {arrow}")
}

// size text, dots until known
pub(crate) fn size_text(size: Option<u64>) -> String {
    size.map_or_else(|| "…".to_string(), human_size)
}

// size color by threshold
pub(crate) fn size_style(size: Option<u64>) -> Style {
    match size {
        Some(bytes) if bytes >= GIB => Style::new().fg(Color::Red),
        Some(bytes) if bytes >= MIB100 => Style::new().fg(Color::Yellow),
        _ => Style::new(),
    }
}

// update color by age
pub(crate) fn updated_style(updated: Option<SystemTime>, now: SystemTime) -> Style {
    let age = updated.and_then(|t| now.duration_since(t).ok());
    match age {
        Some(age) if age < DAY => Style::new().fg(Color::Green),
        Some(age) if age > 30 * DAY => Style::new().fg(Color::DarkGray),
        _ => Style::new(),
    }
}

// stable color for a repo name
pub(crate) fn repo_color(name: &str) -> Color {
    let hash = name.bytes().fold(5381u32, |h, b| {
        h.wrapping_mul(33).wrapping_add(u32::from(b))
    });
    REPO_PALETTE[hash as usize % REPO_PALETTE.len()]
}

// colored status parts
pub fn status_spans(wt: &Worktree) -> Vec<Span<'static>> {
    let known = match (&wt.info, wt.state) {
        (_, State::Missing | State::Broken | State::New) => None,
        (
            BranchInfo::Known {
                state,
                gh,
                unpushed,
            },
            _,
        ) => Some(state_text(*state, gh, *unpushed)),
        _ => None,
    };
    let (text, color) = known.unwrap_or_else(|| match wt.state {
        State::Ahead => (format!("{} ahead", wt.ahead), Color::Yellow),
        State::Merged => ("merged".to_string(), Color::Green),
        State::Squashed => ("squashed".to_string(), Color::Green),
        State::New => ("new".to_string(), Color::Blue),
        State::RemoteGone => ("remote gone".to_string(), Color::Cyan),
        State::Missing => ("missing".to_string(), Color::Red),
        State::Broken => ("broken".to_string(), Color::Red),
        State::NoBase => ("no base".to_string(), Color::DarkGray),
    });
    let mut spans = vec![Span::styled(text, Style::new().fg(color))];
    if wt.dirty > 0 {
        spans.push(Span::styled(
            format!(" +{} dirty", wt.dirty),
            Style::new().fg(Color::LightRed),
        ));
    }
    if wt.locked.is_some() {
        spans.push(Span::styled(" locked", Style::new().fg(Color::Magenta)));
    }
    spans
}

// label and value line
pub(crate) fn field(label: &str, value: String) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{label:<8}"), Style::new().fg(Color::DarkGray)),
        Span::raw(value),
    ])
}

// details of the selected row
fn detail_panel(app: &App) -> Paragraph<'static> {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(" details ");
    let lines = match app.selected_row() {
        Some(wt) => detail_lines(wt),
        None => vec![Line::from("No worktree selected.")],
    };
    Paragraph::new(lines).block(block)
}

// four detail lines
fn detail_lines(wt: &Worktree) -> Vec<Line<'static>> {
    let base = wt.base.as_deref().unwrap_or("none");
    let mut head = vec![
        Span::styled("HEAD    ", Style::new().fg(Color::DarkGray)),
        Span::raw(format!("{} {}", wt.head, wt.subject)),
    ];
    if let Some(reason) = &wt.locked {
        head.push(Span::styled(
            format!("   locked: {reason}"),
            Style::new().fg(Color::Magenta),
        ));
    }
    let pr_url = match &wt.info {
        BranchInfo::Known {
            gh: Gh::Known(facts),
            ..
        } => facts.pr.as_ref().map_or("-".to_string(), |p| p.url.clone()),
        _ => "-".to_string(),
    };
    vec![
        field("path", wt.path.display().to_string()),
        Line::from(vec![
            Span::styled("repo    ", Style::new().fg(Color::DarkGray)),
            Span::raw(format!("{}   branch {}", wt.repo_path.display(), wt.name())),
        ]),
        Line::from(vec![
            Span::styled("base    ", Style::new().fg(Color::DarkGray)),
            Span::raw(format!(
                "{base}  ahead {}  behind {}   files changed vs base {}   uncommitted {}",
                wt.ahead, wt.behind, wt.changed, wt.dirty
            )),
        ]),
        Line::from(head),
        Line::from(vec![
            Span::styled("pr      ", Style::new().fg(Color::DarkGray)),
            Span::raw(pr_url),
        ]),
    ]
}

// key hints and notice
fn footer_line(app: &App) -> Line<'static> {
    let mut spans = vec![Span::styled(
        "↑/↓ j/k move  enter delete  D clean all  s sort  r refresh  f fetch  q quit",
        Style::new().fg(Color::DarkGray),
    )];
    if let Some(notice) = &app.notice {
        let color = if notice.ok { Color::Green } else { Color::Red };
        spans.push(Span::raw("   "));
        spans.push(Span::styled(notice.text.clone(), Style::new().fg(color)));
    }
    Line::from(spans)
}

// rect centered in area
pub(crate) fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

// delete confirmation pop-up
fn confirm_popup(app: &App, button: Button, frame: &mut Frame, area: Rect) {
    let Some(wt) = app.selected_row() else {
        return;
    };
    let force = wt.needs_force();
    let red = Style::new().fg(Color::Red);
    let path_full = shorten_path(&wt.path, app.home.as_deref());
    let mut lines = vec![
        field("name", wt.name()),
        field("repo", wt.repo_name.clone()),
        field("path", path_full.clone()),
        field("size", size_text(wt.size)),
        Line::from(vec![
            Span::styled(format!("{:<8}", "status"), Style::new().fg(Color::DarkGray)),
            Span::raw(status_plain(wt)),
        ]),
        Line::raw(""),
    ];
    if wt.state == State::Broken {
        lines.push(Line::from(Span::styled(
            "The worktree link is broken. Git cannot check this directory for changes.",
            red,
        )));
        lines.push(Line::from(Span::styled(
            "All files in the directory will be DELETED.",
            red,
        )));
    }
    if wt.branch.is_none() && wt.ahead > 0 {
        lines.push(Line::from(Span::styled(
            format!(
                "Detached HEAD with {} commits. They stay reachable only via the reflog.",
                wt.ahead
            ),
            red,
        )));
    } else {
        lines.push(Line::raw("The branch is kept."));
    }
    if wt.dirty > 0 {
        lines.push(Line::from(Span::styled(
            format!("{} uncommitted changes will be LOST.", wt.dirty),
            red,
        )));
    }
    if let Some(reason) = &wt.locked {
        let text = if reason.is_empty() {
            "Locked.".to_string()
        } else {
            format!("Locked: {reason}")
        };
        lines.push(Line::from(Span::styled(
            text,
            Style::new().fg(Color::Magenta),
        )));
    }
    lines.push(Line::raw(""));
    if !wt.cleanable() && !force {
        lines.push(Line::from(Span::styled(
            "The branch has work that is only on this machine. The branch is kept.",
            Style::new().fg(Color::Yellow),
        )));
    }
    lines.push(buttons_line(button, force));
    let hint = if force {
        "n/Esc cancel   Y force delete   tab/arrows switch   enter confirm"
    } else {
        "n/Esc cancel   y delete   tab/arrows switch   enter confirm"
    };
    lines.push(Line::from(Span::styled(
        hint,
        Style::new().fg(Color::DarkGray),
    )));
    let longest = lines.iter().map(Line::width).max().unwrap_or(0);
    let max_width = area.width.saturating_sub(2) as usize;
    let width = (longest + 4).clamp(60.min(max_width), max_width);
    lines[2] = field(
        "path",
        truncate_middle(&path_full, width.saturating_sub(2 + 8)),
    );
    let rect = centered(area, width as u16, lines.len() as u16 + 2);
    frame.render_widget(Clear, rect);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(red)
        .title(" Delete worktree? ");
    frame.render_widget(Paragraph::new(lines).block(block), rect);
}

// status text without colors
fn status_plain(wt: &Worktree) -> String {
    status_spans(wt)
        .into_iter()
        .map(|span| span.content.into_owned())
        .collect()
}

// cancel and delete buttons
fn buttons_line(button: Button, force: bool) -> Line<'static> {
    let selected = Modifier::REVERSED | Modifier::BOLD;
    let cancel_style = if button == Button::Cancel {
        Style::new().add_modifier(selected)
    } else {
        Style::new()
    };
    let delete_label = if force {
        "[ Force delete ]"
    } else {
        "[ Delete ]"
    };
    let delete_style = if button == Button::Delete {
        Style::new().fg(Color::Red).add_modifier(selected)
    } else {
        Style::new().fg(Color::Red)
    };
    Line::from(vec![
        Span::styled("[ Cancel ]", cancel_style),
        Span::raw("   "),
        Span::styled(delete_label, delete_style),
    ])
    .centered()
}

// error pop-up, any key closes
pub(crate) fn error_popup(text: &str, frame: &mut Frame, area: Rect) {
    let red = Style::new().fg(Color::Red);
    let mut lines: Vec<Line> = text
        .lines()
        .map(|line| Line::from(Span::styled(line.to_string(), red)))
        .collect();
    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        "Press any key to close",
        Style::new().fg(Color::DarkGray),
    )));
    let rect = centered(area, 80, lines.len() as u16 + 2);
    frame.render_widget(Clear, rect);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(red)
        .title(" Error ");
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block),
        rect,
    );
}

// plain text table for --list
pub fn plain_table(rows: &[Worktree], home: Option<&Path>, now: SystemTime) -> String {
    let header = [
        "SAFE", "NAME", "REPO", "PATH", "SIZE", "STATUS", "PR", "UPDATED",
    ];
    let data: Vec<[String; 8]> = rows
        .iter()
        .map(|wt| {
            [
                if wt.cleanable() { "yes" } else { "-" }.to_string(),
                wt.name(),
                wt.repo_name.clone(),
                shorten_path(&wt.path, home),
                size_text(wt.size),
                status_plain(wt),
                pr_text(&info_gh(wt)),
                format_updated(wt.updated, now),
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
    let mut push_line = |cells: [&str; 8]| {
        let line: Vec<String> = cells
            .iter()
            .enumerate()
            .map(|(i, cell)| {
                let width = widths[i];
                if i == 4 {
                    format!("{cell:>width$}")
                } else {
                    format!("{cell:<width$}")
                }
            })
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

// tab bar with the active tab highlighted
pub(crate) fn tab_bar(tab: Tab) -> Vec<Span<'static>> {
    let active = Style::new().add_modifier(Modifier::BOLD | Modifier::REVERSED);
    let idle = Style::new().fg(Color::DarkGray);
    vec![
        Span::styled(
            " Worktrees ",
            if tab == Tab::Worktrees { active } else { idle },
        ),
        Span::raw(" "),
        Span::styled(
            " Branches ",
            if tab == Tab::Branches { active } else { idle },
        ),
        Span::raw(" "),
        Span::styled(" Repos ", if tab == Tab::Repos { active } else { idle }),
    ]
}

// name and path widths from the space left
pub(crate) fn fit(rest: usize, name_natural: usize, path_natural: usize) -> (usize, usize) {
    if name_natural + path_natural <= rest {
        return (name_natural, rest - name_natural);
    }
    let name = (rest * 45 / 100).min(name_natural).max(8);
    (name, rest.saturating_sub(name).max(8))
}

// centered pop-up sized to its lines
pub(crate) fn popup(
    frame: &mut Frame,
    area: Rect,
    lines: Vec<Line<'static>>,
    title: &str,
    border: Style,
) {
    let longest = lines.iter().map(Line::width).max().unwrap_or(0);
    let max_width = area.width.saturating_sub(2) as usize;
    let width = (longest + 4).clamp(60.min(max_width), max_width);
    let rect = centered(area, width as u16, lines.len() as u16 + 2);
    frame.render_widget(Clear, rect);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(border)
        .title(title);
    frame.render_widget(Paragraph::new(lines).block(block), rect);
}

// row of buttons, selected ones reversed
pub(crate) fn button_line(buttons: Vec<(String, bool)>) -> Line<'static> {
    let mut spans = Vec::new();
    for (i, (label, selected)) in buttons.into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("   "));
        }
        let style = if selected {
            Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::new()
        };
        spans.push(Span::styled(label, style));
    }
    Line::from(spans).centered()
}

// GitHub facts of a worktree row
fn info_gh(wt: &Worktree) -> Gh {
    match &wt.info {
        BranchInfo::Known { gh, .. } => gh.clone(),
        BranchInfo::Loading => Gh::Loading,
        BranchInfo::Unknown => Gh::Unavailable,
    }
}

// bulk remove pop-up for worktrees
fn clean_popup(app: &App, button: CleanButton, frame: &mut Frame, area: Rect) {
    let cleanable: Vec<&Worktree> = app.rows.iter().filter(|r| r.cleanable()).collect();
    let total = if cleanable.iter().any(|r| r.size.is_none()) {
        "…".to_string()
    } else {
        human_size(cleanable.iter().filter_map(|r| r.size).sum())
    };
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for wt in &cleanable {
        *counts.entry(status_plain(wt)).or_default() += 1;
    }
    let breakdown = counts
        .iter()
        .map(|(status, n)| format!("{status} {n}"))
        .collect::<Vec<_>>()
        .join(", ");
    let red = Style::new().fg(Color::Red);
    let dim = Style::new().fg(Color::DarkGray);
    let mut lines = vec![
        Line::raw(format!("{} worktrees, {total} in total", cleanable.len())),
        Line::raw(breakdown),
        Line::from(Span::styled(
            "Branches are kept. Clean them in the Branches tab.",
            dim,
        )),
    ];
    if app
        .rows
        .iter()
        .any(|r| matches!(r.info, BranchInfo::Loading))
    {
        lines.push(Line::from(Span::styled(
            "Remote status is still loading.",
            Style::new().fg(Color::Yellow),
        )));
    }
    lines.push(Line::raw(""));
    lines.push(button_line(vec![
        ("[ Cancel ]".to_string(), button == CleanButton::Cancel),
        (
            format!("[ Remove all ({}) ]", cleanable.len()),
            button == CleanButton::Remove,
        ),
    ]));
    lines.push(Line::from(Span::styled(
        "n/Esc cancel   A remove   tab/arrows switch   enter confirm",
        dim,
    )));
    popup(frame, area, lines, " Remove safe worktrees? ", red);
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::*;
    use crate::app::{Action, App};
    use crate::model::sample_row;

    fn row(name: &str, dirty: usize, locked: Option<&str>) -> Worktree {
        sample_row(name, dirty, locked)
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    // text of the whole screen
    fn screen(app: &App) -> String {
        screen_sized(app, 140, 35)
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

    #[test]
    fn list_shows_headers_and_row() {
        let app = App::new(vec![row("feat", 0, None)], None);
        let text = screen(&app);
        for header in ["NAME", "REPO", "PATH", "SIZE", "STATUS", "UPDATED"] {
            assert!(text.contains(header), "missing header {header}");
        }
        assert!(text.contains("feat"));
    }

    #[test]
    fn enter_opens_confirm_and_n_cancels() {
        let mut app = App::new(vec![row("feat", 0, None)], None);
        assert_eq!(app.on_key(key(KeyCode::Enter)), None);
        assert!(screen(&app).contains("Delete worktree?"));
        assert_eq!(app.on_key(key(KeyCode::Char('n'))), None);
        assert_eq!(app.mode, Mode::List);
    }

    #[test]
    fn default_enter_cancels() {
        let mut app = App::new(vec![row("feat", 0, None)], None);
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.on_key(key(KeyCode::Enter)), None);
        assert_eq!(app.mode, Mode::List);
    }

    #[test]
    fn clean_row_y_deletes_without_force() {
        let mut app = App::new(vec![row("feat", 0, None)], None);
        app.on_key(key(KeyCode::Enter));
        assert_eq!(
            app.on_key(key(KeyCode::Char('y'))),
            Some(Action::Delete {
                path: PathBuf::from("/w/feat"),
                force: false
            })
        );
    }

    #[test]
    fn dirty_row_needs_capital_y() {
        let mut app = App::new(vec![row("feat", 2, None)], None);
        app.on_key(key(KeyCode::Enter));
        assert!(screen(&app).contains("will be LOST"));
        assert_eq!(app.on_key(key(KeyCode::Char('y'))), None);
        assert_eq!(
            app.on_key(key(KeyCode::Char('Y'))),
            Some(Action::Delete {
                path: PathBuf::from("/w/feat"),
                force: true
            })
        );
    }

    #[test]
    fn tab_then_enter_deletes() {
        let mut app = App::new(vec![row("feat", 0, None)], None);
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.on_key(key(KeyCode::Tab)), None);
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Some(Action::Delete {
                path: PathBuf::from("/w/feat"),
                force: false
            })
        );
    }

    #[test]
    fn plain_table_has_header_and_row() {
        let rows = vec![row("feat", 0, None)];
        let text = plain_table(&rows, None, SystemTime::now());
        assert!(text.starts_with("SAFE"));
        assert!(text.contains("feat"));
        assert!(text.contains("merged"));
    }

    #[test]
    fn wide_screen_keeps_long_name_and_path() {
        let name = format!("feature/{}", "n".repeat(37));
        let path = format!("/w/{}", "p".repeat(59));
        assert_eq!((name.len(), path.len()), (45, 62));
        let mut wt = row(&name, 0, None);
        wt.path = PathBuf::from(&path);
        let app = App::new(vec![wt], None);
        let text = screen_sized(&app, 160, 35);
        assert!(text.contains(&name));
        assert!(text.contains(&path));
    }

    #[test]
    fn broken_row_needs_capital_y_and_warns() {
        let mut wt = row("feat", 0, None);
        wt.state = State::Broken;
        let mut app = App::new(vec![wt], None);
        app.on_key(key(KeyCode::Enter));
        let text = screen(&app);
        assert!(text.contains("Force delete"));
        assert!(text.contains("DELETED"));
        assert_eq!(app.on_key(key(KeyCode::Char('y'))), None);
        assert_eq!(
            app.on_key(key(KeyCode::Char('Y'))),
            Some(Action::Delete {
                path: PathBuf::from("/w/feat"),
                force: true
            })
        );
    }

    #[test]
    fn cleanable_row_shows_check_mark() {
        let mut wt = row("feat", 0, None);
        wt.info = BranchInfo::Known {
            state: crate::branch::BranchState::Merged,
            gh: crate::branch::Gh::Unavailable,
            unpushed: 0,
        };
        let app = App::new(vec![wt], None);
        assert!(screen(&app).contains("✓"));
    }
}
