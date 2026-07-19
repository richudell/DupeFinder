use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};

use crate::scanner::{DupeGroup, ScanEvent, ScanOptions, ScanStats, spawn_scan};
use crate::ui;

pub enum Screen {
    Scanning,
    Results,
    Error(String),
}

#[derive(Default)]
pub struct Progress {
    pub files_seen: u64,
    /// 0 = walking, 1 = prefix hash, 2 = full hash
    pub phase: u8,
    pub done: u64,
    pub total: u64,
    pub current: String,
}

/// One visible line in the results list.
pub enum Row {
    Group(usize),
    File(usize, usize),
}

pub struct App {
    pub root: PathBuf,
    pub screen: Screen,
    pub progress: Progress,
    pub groups: Vec<DupeGroup>,
    pub stats: ScanStats,
    pub expanded: HashSet<usize>,
    pub rows: Vec<Row>,
    pub selected: usize,
}

impl App {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            screen: Screen::Scanning,
            progress: Progress::default(),
            groups: Vec::new(),
            stats: ScanStats::default(),
            expanded: HashSet::new(),
            rows: Vec::new(),
            selected: 0,
        }
    }

    pub fn rebuild_rows(&mut self) {
        self.rows.clear();
        for (gi, group) in self.groups.iter().enumerate() {
            self.rows.push(Row::Group(gi));
            if self.expanded.contains(&gi) {
                for fi in 0..group.files.len() {
                    self.rows.push(Row::File(gi, fi));
                }
            }
        }
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
    }

    /// Group index the selection currently sits on or inside.
    fn selected_group(&self) -> Option<usize> {
        match self.rows.get(self.selected)? {
            Row::Group(gi) | Row::File(gi, _) => Some(*gi),
        }
    }

    fn toggle_selected(&mut self) {
        if let Some(gi) = self.selected_group() {
            if !self.expanded.remove(&gi) {
                self.expanded.insert(gi);
            }
            // Keep the selection on the group header after collapsing.
            self.rebuild_rows();
            if let Some(pos) = self
                .rows
                .iter()
                .position(|r| matches!(r, Row::Group(g) if *g == gi))
            {
                self.selected = pos;
            }
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let max = self.rows.len() as isize - 1;
        self.selected = (self.selected as isize + delta).clamp(0, max) as usize;
    }
}

pub fn run(
    terminal: &mut DefaultTerminal,
    root: PathBuf,
    options: ScanOptions,
) -> std::io::Result<()> {
    let mut app = App::new(root.clone());
    let (tx, rx) = channel();
    let cancel = Arc::new(AtomicBool::new(false));
    spawn_scan(root, options, tx, cancel.clone());

    loop {
        drain_scan_events(&mut app, &rx);
        terminal.draw(|frame| ui::draw(frame, &mut app))?;

        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }

        let ctrl_c =
            key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl_c || matches!(key.code, KeyCode::Char('q') | KeyCode::Esc) {
            cancel.store(true, Ordering::Relaxed);
            return Ok(());
        }

        if matches!(app.screen, Screen::Results) {
            let page = terminal.size().map(|s| s.height as isize - 6).unwrap_or(10);
            match key.code {
                KeyCode::Down | KeyCode::Char('j') => app.move_selection(1),
                KeyCode::Up | KeyCode::Char('k') => app.move_selection(-1),
                KeyCode::PageDown => app.move_selection(page.max(1)),
                KeyCode::PageUp => app.move_selection(-page.max(1)),
                KeyCode::Home => app.selected = 0,
                KeyCode::End => app.selected = app.rows.len().saturating_sub(1),
                KeyCode::Enter | KeyCode::Char(' ') => app.toggle_selected(),
                KeyCode::Char('e') => {
                    app.expanded = (0..app.groups.len()).collect();
                    app.rebuild_rows();
                }
                KeyCode::Char('c') => {
                    app.expanded.clear();
                    app.rebuild_rows();
                }
                _ => {}
            }
        }
    }
}

fn drain_scan_events(app: &mut App, rx: &Receiver<ScanEvent>) {
    while let Ok(ev) = rx.try_recv() {
        match ev {
            ScanEvent::Walking { files_seen, current } => {
                app.progress.phase = 0;
                app.progress.files_seen = files_seen;
                app.progress.current = current;
            }
            ScanEvent::Hashing {
                phase,
                done,
                total,
                current,
            } => {
                app.progress.phase = phase;
                app.progress.done = done;
                app.progress.total = total;
                app.progress.current = current;
            }
            ScanEvent::Done { groups, stats } => {
                app.groups = groups;
                app.stats = stats;
                app.screen = Screen::Results;
                app.rebuild_rows();
            }
            ScanEvent::Error(msg) => {
                app.screen = Screen::Error(msg);
            }
        }
    }
}
