use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Gauge, List, ListItem, ListState, Paragraph, Wrap};

use crate::app::{App, Row, Screen};

pub fn draw(frame: &mut Frame, app: &mut App) {
    match &app.screen {
        Screen::Scanning => draw_scanning(frame, app),
        Screen::Results => draw_results(frame, app),
        Screen::Error(msg) => draw_error(frame, msg.clone()),
    }
}

fn draw_scanning(frame: &mut Frame, app: &App) {
    let area = centered(frame.area(), 70, 11);
    let block = Block::default()
        .title(" DupeFinder — scanning (read-only) ")
        .borders(Borders::ALL)
        .border_style(Style::new().fg(Color::Cyan));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let [info, gauge_area, current, hint] = Layout::vertical([
        Constraint::Length(4),
        Constraint::Length(1),
        Constraint::Length(2),
        Constraint::Length(1),
    ])
    .areas(inner);

    let phase = match app.progress.phase {
        0 => "Walking directory tree…".to_string(),
        1 => format!(
            "Comparing file starts… {}/{}",
            app.progress.done, app.progress.total
        ),
        _ => format!(
            "Verifying full contents… {}/{}",
            app.progress.done, app.progress.total
        ),
    };
    let info_text = vec![
        Line::from(vec![
            Span::styled("Root: ", Style::new().bold()),
            Span::raw(app.root.display().to_string()),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled(phase, Style::new().fg(Color::Yellow)),
            Span::raw(format!("   ({} files found)", app.progress.files_seen)),
        ]),
    ];
    frame.render_widget(Paragraph::new(info_text), info);

    if app.progress.phase > 0 && app.progress.total > 0 {
        let ratio = (app.progress.done as f64 / app.progress.total as f64).clamp(0.0, 1.0);
        frame.render_widget(
            Gauge::default()
                .gauge_style(Style::new().fg(Color::Cyan))
                .ratio(ratio),
            gauge_area,
        );
    }

    frame.render_widget(
        Paragraph::new(truncate_middle(&app.progress.current, current.width as usize))
            .style(Style::new().fg(Color::DarkGray)),
        current,
    );
    frame.render_widget(
        Paragraph::new("q / Esc: cancel and quit").style(Style::new().fg(Color::DarkGray)),
        hint,
    );
}

fn draw_results(frame: &mut Frame, app: &mut App) {
    let [header, list_area, footer] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    let wasted: u64 = app.groups.iter().map(|g| g.wasted()).sum();
    let dupe_files: usize = app.groups.iter().map(|g| g.files.len()).sum();
    let mut summary = format!(
        "{} duplicate groups · {} files · {} reclaimable · scanned {} files in {:.1}s",
        app.groups.len(),
        dupe_files,
        human_size(wasted),
        app.stats.files_seen,
        app.stats.elapsed.as_secs_f64(),
    );
    if app.stats.errors > 0 {
        summary.push_str(&format!(" · {} unreadable/skipped", app.stats.errors));
    }
    if app.stats.cloud_skipped > 0 {
        summary.push_str(&format!(
            " · {} cloud-only skipped (--cloud to scan)",
            app.stats.cloud_skipped
        ));
    }
    if app.stats.hardlinks_collapsed > 0 {
        summary.push_str(&format!(
            " · {} hardlink names collapsed",
            app.stats.hardlinks_collapsed
        ));
    }
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(
                " DupeFinder — results (read-only, nothing will be modified)",
                Style::new().fg(Color::Cyan).bold(),
            )),
            Line::from(Span::raw(format!(" {summary}"))),
        ]),
        header,
    );

    if app.groups.is_empty() {
        frame.render_widget(
            Paragraph::new("\nNo duplicate files found.")
                .style(Style::new().fg(Color::Green))
                .wrap(Wrap { trim: false }),
            list_area,
        );
    } else {
        let width = list_area.width as usize;
        let items: Vec<ListItem> = app
            .rows
            .iter()
            .map(|row| match row {
                Row::Group(gi) => {
                    let g = &app.groups[*gi];
                    let arrow = if app.expanded.contains(gi) { "▾" } else { "▸" };
                    let name = g
                        .files
                        .first()
                        .and_then(|p| p.file_name())
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    ListItem::new(Line::from(vec![
                        Span::styled(
                            format!("{arrow} {} × {}", g.files.len(), human_size(g.size)),
                            Style::new().fg(Color::Yellow).bold(),
                        ),
                        Span::styled(
                            format!("  ({} reclaimable)  ", human_size(g.wasted())),
                            Style::new().fg(Color::Magenta),
                        ),
                        Span::raw(name),
                    ]))
                }
                Row::File(gi, fi) => {
                    let path = app.groups[*gi].files[*fi].display().to_string();
                    ListItem::new(Line::from(Span::styled(
                        format!("    {}", truncate_middle(&path, width.saturating_sub(6))),
                        Style::new().fg(Color::Gray),
                    )))
                }
            })
            .collect();

        let list = List::new(items)
            .highlight_style(
                Style::new()
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("» ");
        let mut state = ListState::default().with_selected(Some(app.selected));
        frame.render_stateful_widget(list, list_area, &mut state);
    }

    frame.render_widget(
        Paragraph::new(
            " ↑/↓ or j/k: move · Enter/Space: expand group · e/c: expand/collapse all · q: quit",
        )
        .style(Style::new().fg(Color::DarkGray)),
        footer,
    );
}

fn draw_error(frame: &mut Frame, msg: String) {
    let area = centered(frame.area(), 60, 7);
    let block = Block::default()
        .title(" DupeFinder — error ")
        .borders(Borders::ALL)
        .border_style(Style::new().fg(Color::Red));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    frame.render_widget(
        Paragraph::new(format!("{msg}\n\nPress q or Esc to quit.")).wrap(Wrap { trim: false }),
        inner,
    );
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let [area] = Layout::horizontal([Constraint::Length(width.min(area.width))])
        .flex(ratatui::layout::Flex::Center)
        .areas(area);
    let [area] = Layout::vertical([Constraint::Length(height.min(area.height))])
        .flex(ratatui::layout::Flex::Center)
        .areas(area);
    area
}

pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Shorten long paths with a middle ellipsis so both the drive and the file
/// name stay visible.
fn truncate_middle(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max || max < 5 {
        return s.to_string();
    }
    let keep = max - 1;
    let head = keep / 2;
    let tail = keep - head;
    let mut out: String = chars[..head].iter().collect();
    out.push('…');
    out.extend(&chars[chars.len() - tail..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::{DupeGroup, ScanStats};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::path::PathBuf;

    fn render(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();
        terminal.draw(|f| draw(f, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn app_with_groups(groups: Vec<DupeGroup>) -> App {
        let mut app = App {
            root: PathBuf::from("C:/scan-root"),
            screen: Screen::Results,
            progress: Default::default(),
            groups,
            stats: ScanStats {
                files_seen: 123,
                ..Default::default()
            },
            expanded: Default::default(),
            rows: Vec::new(),
            selected: 0,
        };
        app.rebuild_rows();
        app
    }

    #[test]
    fn renders_scanning_screen() {
        let mut app = app_with_groups(Vec::new());
        app.screen = Screen::Scanning;
        app.progress.files_seen = 42;
        let out = render(&mut app);
        assert!(out.contains("scanning (read-only)"), "{out}");
        assert!(out.contains("42 files found"), "{out}");
    }

    #[test]
    fn renders_results_with_groups() {
        let group = DupeGroup {
            size: 2048,
            files: vec![
                PathBuf::from("C:/scan-root/a/photo.jpg"),
                PathBuf::from("C:/scan-root/b/photo.jpg"),
            ],
        };
        let mut app = app_with_groups(vec![group]);
        app.expanded.insert(0);
        app.rebuild_rows();
        let out = render(&mut app);
        assert!(out.contains("1 duplicate groups"), "{out}");
        assert!(out.contains("2 × 2.0 KiB"), "{out}");
        assert!(out.contains("photo.jpg"), "{out}");
        assert!(out.contains("2.0 KiB reclaimable"), "{out}");
    }

    #[test]
    fn renders_empty_results() {
        let mut app = app_with_groups(Vec::new());
        let out = render(&mut app);
        assert!(out.contains("No duplicate files found"), "{out}");
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(1023), "1023 B");
        assert_eq!(human_size(1024), "1.0 KiB");
        assert_eq!(human_size(1536), "1.5 KiB");
        assert_eq!(human_size(5 * 1024 * 1024), "5.0 MiB");
    }

    #[test]
    fn truncate_keeps_ends() {
        let s = "C:/Users/someone/Documents/very/long/path/file.txt";
        let t = truncate_middle(s, 20);
        assert!(t.chars().count() <= 20);
        assert!(t.starts_with("C:/User"));
        assert!(t.ends_with("file.txt"));
        assert_eq!(truncate_middle("short", 20), "short");
    }
}
