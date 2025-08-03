use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result};
use arboard::Clipboard;
use clap::Parser;
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute, terminal,
};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    prelude::*,
    widgets::{Block, Borders, List, ListItem, Paragraph, Wrap},
};
use similar::{ChangeTag, TextDiff};

/// Quad uniquely identifies a diff Op via its old/new ranges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct OpQuad {
    o_start: usize,
    o_end: usize,
    n_start: usize,
    n_end: usize,
}

#[derive(Debug, Clone)]
struct Hunk {
    idx: usize,
    op_quads: Vec<OpQuad>,
    apply: bool,
    // Optional: quick summary and counts
    changes: usize,
}

#[derive(Parser, Debug)]
#[command(
    name = "honmoon",
    about = "TUI to diff a file against clipboard and selectively apply hunks"
)]
struct Args {
    /// Path to the file to patch (e.g., main.rs)
    path: PathBuf,

    /// Disable creating a backup file <file>.honmoon.bak
    #[arg(long)]
    no_backup: bool,
}

struct App {
    file_path: PathBuf,
    old_text: String,
    new_text: String,
    hunks: Vec<Hunk>,
    selected: usize,
    show_full_diff: bool,
    diff_scroll: u16,
    make_backup: bool,
    status: String,
}

impl App {
    fn new(file_path: PathBuf, old_text: String, new_text: String, make_backup: bool) -> Self {
        let hunks = compute_hunks(&old_text, &new_text);
        Self {
            file_path,
            old_text,
            new_text,
            hunks,
            selected: 0,
            show_full_diff: true, // start by showing the full diff
            diff_scroll: 0,
            make_backup,
            status: String::new(),
        }
    }

    fn toggle_selected(&mut self) {
        if let Some(h) = self.hunks.get_mut(self.selected) {
            h.apply = !h.apply;
        }
    }

    fn toggle_all(&mut self) {
        // If any hunk is disabled, enable all; else disable all.
        let any_off = self.hunks.iter().any(|h| !h.apply);
        for h in &mut self.hunks {
            h.apply = any_off;
        }
    }

    fn select_prev(&mut self) {
        if self.selected > 0 {
            self.selected -= 1;
        }
    }

    fn select_next(&mut self) {
        if self.selected + 1 < self.hunks.len() {
            self.selected += 1;
        }
    }

    fn full_unified_diff(&self) -> String {
        let diff = TextDiff::from_lines(&self.old_text, &self.new_text);
        let udiff = diff
            .unified_diff()
            .context_radius(3)
            .header(&format!("{}", self.file_path.display()), "<clipboard>")
            .to_string();
        // prefixed with a 'diff -u' style line (for familiarity)
        format!("diff -u {} <clipboard>\n{udiff}", self.file_path.display())
    }

    fn selected_hunk_preview(&self) -> String {
        if self.hunks.is_empty() {
            return String::from("No differences.");
        }
        let h = &self.hunks[self.selected];

        // Build a map from OpQuad -> index in current diff to locate ops.
        let diff = TextDiff::from_lines(&self.old_text, &self.new_text);
        let index = build_op_index(&diff);

        let mut out = String::new();
        out.push_str(&format!(
            "@@ Hunk {} ({} changes) @@\n",
            h.idx + 1,
            h.changes
        ));

        for quad in &h.op_quads {
            if let Some(&i) = index.get(quad) {
                let op = &diff.ops()[i];
                for change in diff.iter_changes(op) {
                    match change.tag() {
                        ChangeTag::Delete => {
                            out.push_str("-");
                            out.push_str(change.value());
                        }
                        ChangeTag::Insert => {
                            out.push_str("+");
                            out.push_str(change.value());
                        }
                        ChangeTag::Equal => {
                            out.push_str(" ");
                            out.push_str(change.value());
                        }
                    }
                }
            }
        }
        out
    }

    fn apply_selected(&self) -> String {
        // Build set of op_quads that are in APPLIED hunks.
        let mut applied_quads = HashSet::new();
        for h in &self.hunks {
            if h.apply {
                for q in &h.op_quads {
                    applied_quads.insert(*q);
                }
            }
        }

        let diff = TextDiff::from_lines(&self.old_text, &self.new_text);
        let index = build_op_index(&diff);

        let mut result = String::new();

        for (i, op) in diff.ops().iter().enumerate() {
            let quad = op_to_quad(op);
            let apply = applied_quads.contains(&quad);

            for change in diff.iter_changes(op) {
                match change.tag() {
                    ChangeTag::Equal => {
                        result.push_str(change.value());
                    }
                    ChangeTag::Delete => {
                        if !apply {
                            // keep the old text
                            result.push_str(change.value());
                        }
                    }
                    ChangeTag::Insert => {
                        if apply {
                            // include the new text
                            result.push_str(change.value());
                        }
                    }
                }
            }

            // NOTE: 'index' is unused here except as a sanity check we built it;
            // you may remove it to silence warnings if your compiler version warns.
            let _ = index.get(&quad).map(|_| i);
        }

        result
    }
}

fn build_op_index(diff: &TextDiff<'_, '_, '_, str>) -> HashMap<OpQuad, usize> {
    let mut m = HashMap::new();
    for (i, op) in diff.ops().iter().enumerate() {
        m.insert(op_to_quad(op), i);
    }
    m
}

fn op_to_quad(op: &similar::DiffOp) -> OpQuad {
    let o = op.old_range();
    let n = op.new_range();
    OpQuad {
        o_start: o.start,
        o_end: o.end,
        n_start: n.start,
        n_end: n.end,
    }
}

fn compute_hunks(old_text: &str, new_text: &str) -> Vec<Hunk> {
    let diff = TextDiff::from_lines(old_text, new_text);
    let groups = diff.grouped_ops(3); // 3 lines of context, like `diff -u`

    // We’ll record each group's op ranges as OpQuad values for stable identification.
    let mut hunks = Vec::new();
    for (gi, group) in groups.iter().enumerate() {
        if group.is_empty() {
            // empty group, no changes
            continue;
        }
        let mut op_quads = Vec::with_capacity(group.len());
        let mut changes = 0usize;

        for op in group {
            let quad = op_to_quad(op);
            op_quads.push(quad);

            // count non-equal changes for a quick summary
            for ch in diff.iter_changes(op) {
                if ch.tag() != ChangeTag::Equal {
                    changes += 1;
                }
            }
        }

        hunks.push(Hunk {
            idx: gi,
            op_quads,
            apply: true, // default to apply everything
            changes,
        });
    }
    hunks
}

fn read_clipboard_text() -> Result<String> {
    let mut cb = Clipboard::new().context("Failed to access system clipboard")?;
    let text = cb.get_text().context("Clipboard doesn't contain text")?;
    Ok(text)
}

fn backup_path(p: &Path) -> PathBuf {
    let fname = p.file_name().unwrap_or_default().to_string_lossy();
    p.with_file_name(format!("{fname}.honmoon.bak"))
}

fn write_with_backup(path: &Path, original: &str, new_text: &str, make_backup: bool) -> Result<()> {
    if make_backup {
        let bk = backup_path(path);
        fs::write(&bk, original)
            .with_context(|| format!("Failed writing backup: {}", bk.display()))?;
    }
    fs::write(path, new_text)
        .with_context(|| format!("Failed writing file: {}", path.display()))?;
    Ok(())
}

/* --------------------------- TUI RENDERING ---------------------------- */

fn draw_ui(frame: &mut Frame, app: &App) {
    let area = frame.size();
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(35), Constraint::Percentage(65)])
        .split(area);

    draw_left_panel(frame, chunks[0], app);
    draw_right_panel(frame, chunks[1], app);
    draw_footer(frame, area, app);
}

fn draw_left_panel(frame: &mut Frame, area: Rect, app: &App) {
    let title = format!(
        "Hunks ({} total) — Space/Enter toggle, A toggle all, ↑/↓ move",
        app.hunks.len()
    );
    let items: Vec<ListItem> = if app.hunks.is_empty() {
        vec![ListItem::new("No differences")]
    } else {
        app.hunks
            .iter()
            .map(|h| {
                let mark = if h.apply { "[x]" } else { "[ ]" };
                ListItem::new(format!("{} Hunk {} (Δ {})", mark, h.idx + 1, h.changes))
            })
            .collect()
    };

    let list = List::new(items)
        .block(Block::default().title(title).borders(Borders::ALL))
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));

    frame.render_stateful_widget(list, area, &mut list_state(app.selected));
}

fn list_state(selected: usize) -> ratatui::widgets::ListState {
    let mut state = ratatui::widgets::ListState::default();
    if selected > 0 || selected == 0 {
        state.select(Some(selected));
    }
    state
}

fn draw_right_panel(frame: &mut Frame, area: Rect, app: &App) {
    let (title, text) = if app.show_full_diff {
        (
            "Unified Diff (d to toggle view, j/k to scroll)",
            app.full_unified_diff(),
        )
    } else {
        (
            "Selected Hunk Preview (d to toggle view)",
            app.selected_hunk_preview(),
        )
    };

    let mut p = Paragraph::new(text)
        .block(Block::default().title(title).borders(Borders::ALL))
        .wrap(Wrap { trim: false });

    if app.show_full_diff {
        // apply vertical scroll for full diff
        p = p.scroll((app.diff_scroll, 0));
    }

    frame.render_widget(p, area);
}

fn draw_footer(frame: &mut Frame, area: Rect, app: &App) {
    let footer = format!(
        "File: {} | Keys: q quit, w write, d toggle-view, j/k scroll, A toggle-all | {}",
        app.file_path.display(),
        app.status
    );
    let footer_area = Rect {
        x: area.x,
        y: area.y + area.height.saturating_sub(1),
        width: area.width,
        height: 1,
    };
    let p = Paragraph::new(footer)
        .style(Style::default().fg(Color::Gray))
        .block(Block::default());
    frame.render_widget(p, footer_area);
}

fn run_tui(mut app: App) -> Result<()> {
    terminal::enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, crossterm::terminal::EnterAlternateScreen)?;
    let backend = ratatui::backend::CrosstermBackend::new(stdout);
    let mut terminal = ratatui::Terminal::new(backend)?;
    terminal.clear()?;

    // event loop
    let tick_rate = Duration::from_millis(100);
    'outer: loop {
        terminal.draw(|f| draw_ui(f, &app))?;

        if crossterm::event::poll(tick_rate)? {
            match event::read()? {
                Event::Key(KeyEvent {
                    code, modifiers, ..
                }) => {
                    match (code, modifiers) {
                        (KeyCode::Char('q'), _) => break 'outer,
                        (KeyCode::Esc, _) => break 'outer,

                        (KeyCode::Down, _) | (KeyCode::Char('j'), _) => {
                            if app.show_full_diff {
                                // scroll down
                                app.diff_scroll = app.diff_scroll.saturating_add(1);
                            } else {
                                app.select_next();
                            }
                        }
                        (KeyCode::Up, _) | (KeyCode::Char('k'), _) => {
                            if app.show_full_diff {
                                // scroll up
                                app.diff_scroll = app.diff_scroll.saturating_sub(1);
                            } else if app.selected > 0 {
                                app.select_prev();
                            }
                        }

                        (KeyCode::Tab, _) => {
                            app.show_full_diff = !app.show_full_diff;
                        }
                        (KeyCode::Char('d'), _) => {
                            app.show_full_diff = !app.show_full_diff;
                        }

                        (KeyCode::Char('a'), KeyModifiers::NONE) => {
                            app.toggle_all();
                        }

                        (KeyCode::Enter, _) | (KeyCode::Char(' '), _) => {
                            app.toggle_selected();
                        }

                        (KeyCode::Char('w'), _) => {
                            let applied = app.apply_selected();
                            if applied == app.old_text {
                                app.status = "No changes to write (result equals original)".into();
                            } else {
                                match write_with_backup(
                                    &app.file_path,
                                    &app.old_text,
                                    &applied,
                                    app.make_backup,
                                ) {
                                    Ok(()) => {
                                        app.status = format!(
                                            "Wrote {}, backup: {}",
                                            app.file_path.display(),
                                            if app.make_backup {
                                                backup_path(&app.file_path)
                                                    .file_name()
                                                    .unwrap()
                                                    .to_string_lossy()
                                                    .into_owned()
                                            } else {
                                                "disabled".into()
                                            }
                                        );
                                        // Exit after write; if you'd rather keep open, comment:
                                        break 'outer;
                                    }
                                    Err(e) => {
                                        app.status = format!("Write failed: {e:#}");
                                    }
                                }
                            }
                        }

                        _ => {}
                    }
                }
                Event::Resize(_, _) => {
                    // redraw
                }
                _ => {}
            }
        }
    }

    // restore terminal
    terminal::disable_raw_mode()?;
    execute!(std::io::stdout(), crossterm::terminal::LeaveAlternateScreen)?;
    Ok(())
}

/* ------------------------------ main() ------------------------------- */

fn main() -> Result<()> {
    let args = Args::parse();
    let file_path = args.path.clone();
    let old_text = fs::read_to_string(&args.path)
        .with_context(|| format!("Failed to read {}", args.path.display()))?;

    let new_text =
        read_clipboard_text().context("Copy the NEW file contents to your clipboard first.")?;

    // Quick no-op exit:
    if old_text == new_text {
        println!("No differences: clipboard matches {}", file_path.display());
        return Ok(());
    }

    let app = App::new(args.path, old_text, new_text, !args.no_backup);
    run_tui(app)
}
