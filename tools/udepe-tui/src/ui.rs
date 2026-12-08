//! How the trial is drawn: a status line; the settings beside the
//! endpoints; the results; output, commands or report below; and a line of
//! keys. Below [`NARROW`] columns the settings and endpoints are stacked.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};

use crate::app::{App, Entry, Outcome, Phase, Source, Status, View};
use crate::program::{self, LOOPBACK, Role, Summary};

/// Columns of a settings line before the value: a marker, then the label.
const MARKER: usize = 2;
const LABEL: usize = 9;

/// The width of the settings beside the endpoints.
const SETTINGS_WIDTH: u16 = 34;

/// Columns below which the settings and endpoints are stacked and the keys
/// line is shortened.
const NARROW: u16 = 72;

/// Lines the settings take, borders included.
const SETTINGS: u16 = 5;

/// Lines left at least to the lower view, borders included.
const MIN_VIEW: u16 = 3;

const DIM: Style = Style::new().add_modifier(Modifier::DIM);
const BOLD: Style = Style::new().add_modifier(Modifier::BOLD);
const GOOD: Style = Style::new().fg(Color::Green);
const WAIT: Style = Style::new().fg(Color::Yellow);
const BAD: Style = Style::new().fg(Color::Red);

/// Draws the whole screen.
pub(crate) fn draw(frame: &mut Frame, app: &App) {
    let area = frame.area();
    let narrow = area.width < NARROW;
    let settings_width = if narrow {
        area.width
    } else {
        SETTINGS_WIDTH.min(area.width / 2)
    };
    let endpoints = endpoint_lines(app);
    let endpoints_width = if narrow {
        area.width
    } else {
        area.width - settings_width
    };
    let endpoints_height = boxed(rows(&endpoints, endpoints_width));
    let top = if narrow {
        SETTINGS.saturating_add(endpoints_height)
    } else {
        SETTINGS.max(endpoints_height)
    };
    let summary = Summary::new(app.stats.as_deref(), app.report.as_deref());
    let results = result_lines(&summary);
    let results_height = boxed(rows(&results, area.width));
    let [status, top, results_area, view, keys] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(top),
        Constraint::Length(results_height),
        Constraint::Min(MIN_VIEW),
        Constraint::Length(1),
    ])
    .areas(area);
    let [settings_area, endpoints_area] = if narrow {
        Layout::vertical([Constraint::Length(SETTINGS), Constraint::Min(0)]).areas(top)
    } else {
        Layout::horizontal([Constraint::Length(settings_width), Constraint::Min(0)]).areas(top)
    };

    frame.render_widget(status_line(app), status);
    draw_settings(frame, app, settings_area);
    let block = Block::bordered().title(" endpoints ");
    frame.render_widget(wrapped(endpoints, block), endpoints_area);
    let block = Block::bordered().title(" results ");
    frame.render_widget(wrapped(results, block), results_area);
    draw_view(frame, app, view);
    frame.render_widget(key_line(narrow), keys);
}

/// About how many rows `lines` take once wrapped inside a box `width`
/// columns wide.
fn rows(lines: &[Line<'_>], width: u16) -> u16 {
    let width = usize::from(width.saturating_sub(2)).max(1);
    let rows: usize = lines
        .iter()
        .map(|line| line.width().div_ceil(width).max(1))
        .sum();
    u16::try_from(rows).unwrap_or(u16::MAX)
}

/// The height of a box around `rows` rows.
fn boxed(rows: u16) -> u16 {
    rows.saturating_add(2)
}

fn wrapped<'a>(lines: Vec<Line<'a>>, block: Block<'a>) -> Paragraph<'a> {
    Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .block(block)
}

/// What the trial is doing.
fn status_line(app: &App) -> Line<'_> {
    let (text, style) = match &app.phase {
        Phase::Idle => (
            format!("Enter runs echo, relay and load on {LOOPBACK}"),
            DIM,
        ),
        Phase::Starting(role) => (format!("starting {}", role.name()), WAIT),
        Phase::Loading => {
            let elapsed = app.elapsed().unwrap_or_default().as_secs();
            let of = app.trial.map_or(0.0, |trial| trial.duration);
            (format!("load running, {elapsed} s of {of} s"), GOOD)
        }
        Phase::Stopping(_) => ("stopping: Esc again ends them now".to_owned(), WAIT),
        Phase::Done(Outcome::Finished) => ("finished".to_owned(), GOOD),
        Phase::Done(Outcome::Cancelled) => ("cancelled".to_owned(), WAIT),
        Phase::Done(Outcome::Failed(why)) => (format!("failed: {why}"), BAD),
    };
    Line::from(vec![
        Span::styled(" udepe relay trial  ", BOLD),
        Span::styled(text, style),
    ])
}

/// The keys, fewer of them on a narrow screen.
fn key_line(narrow: bool) -> Line<'static> {
    let keys: &[(&str, &str)] = if narrow {
        &[
            ("Enter", "run"),
            ("Esc", "stop"),
            ("Tab", "view"),
            ("^C", "quit"),
        ]
    } else {
        &[
            ("Enter", "run"),
            ("Esc", "stop"),
            ("↑↓", "setting"),
            ("Tab", "view"),
            ("PgUp/PgDn", "scroll"),
            ("^C", "quit"),
        ]
    };
    let mut spans = Vec::new();
    for (key, action) in keys {
        spans.push(Span::styled(format!(" {key}"), BOLD));
        spans.push(Span::styled(format!(" {action} "), DIM));
    }
    Line::from(spans)
}

/// Draws the settings, with the cursor at the end of the focused one while
/// they can be edited.
fn draw_settings(frame: &mut Frame, app: &App, area: Rect) {
    let locked = app.busy();
    let title = if locked {
        " trial (locked while running) "
    } else {
        " trial "
    };
    let block = Block::bordered().title(title);
    let inner = block.inner(area);
    let mut lines = Vec::new();
    for (row, field) in app.settings.fields.iter().enumerate() {
        let focused = row == app.focus && !locked;
        let (marker, style) = if focused {
            ("▸ ", BOLD.fg(Color::Cyan))
        } else {
            ("  ", Style::new())
        };
        let label = Span::styled(format!("{marker}{:<LABEL$} ", field.label), style);
        let value = Span::styled(
            field.value.as_str(),
            if locked { DIM } else { Style::new() },
        );
        if focused {
            let column = MARKER + LABEL + 1 + value.width();
            let x = u16::try_from(column).map_or(u16::MAX, |c| inner.x.saturating_add(c));
            let y = u16::try_from(row).map_or(u16::MAX, |r| inner.y.saturating_add(r));
            if x < inner.right() && y < inner.bottom() {
                frame.set_cursor_position(Position::new(x, y));
            }
        }
        let unit = Span::styled(format!(" {}", field.unit), DIM);
        lines.push(Line::from(vec![label, value, unit]));
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// Where each program listens or sends, in the order a datagram goes, and
/// what each is doing.
fn endpoint_lines(app: &App) -> Vec<Line<'static>> {
    let address = |role: Role| {
        let known = app.child(role).and_then(|child| child.address);
        known.map_or_else(|| format!("{LOOPBACK}:*"), |a| a.to_string())
    };
    let clients = app.trial.map_or_else(
        || app.settings.fields[1].value.clone(),
        |trial| trial.clients.to_string(),
    );
    let rows = [
        (
            Role::Load,
            format!("{clients} clients → {}", address(Role::Relay)),
        ),
        (
            Role::Relay,
            format!("{} → {}", address(Role::Relay), address(Role::Echo)),
        ),
        (Role::Echo, address(Role::Echo)),
    ];
    let line = |(role, path): (Role, String)| {
        let (state, style) = state(app, role);
        Line::from(vec![
            Span::styled(format!("{:<6}", role.name()), BOLD),
            Span::raw(path),
            Span::raw("  "),
            Span::styled(state, style),
        ])
    };
    rows.into_iter().map(line).collect()
}

/// What a program is doing, in words.
fn state(app: &App, role: Role) -> (String, Style) {
    let Some(child) = app.child(role) else {
        return ("not started".to_owned(), DIM);
    };
    match child.status(role) {
        Status::Starting => ("starting".to_owned(), WAIT),
        Status::Running if role == Role::Load => ("sending".to_owned(), GOOD),
        Status::Running => ("ready".to_owned(), GOOD),
        Status::Stopping => ("stopping".to_owned(), WAIT),
        Status::Ended(_, true) => ("ended".to_owned(), DIM),
        Status::Ended(how, false) => (format!("ended: {how}"), BAD),
    }
}

/// Loss, p99 and errors on one line; then a table of the datagrams each
/// way, as the load and the relay counted them; then the other latencies
/// and sessions; then the errors by name, if any.
fn result_lines(summary: &Summary) -> Vec<Line<'static>> {
    let count = |n: Option<u64>| n.map_or_else(|| "–".to_owned(), |n| n.to_string());
    let time = |us: Option<u64>| us.map_or_else(|| "–".to_owned(), program::latency);
    let errors = summary.error_count();

    let loss_style = match summary.lost {
        Some(0) => GOOD,
        Some(_) => WAIT,
        None => DIM,
    };
    let headline = Line::from(vec![
        Span::styled("loss ", DIM),
        Span::styled(summary.loss().unwrap_or_else(|| "–".to_owned()), loss_style),
        Span::styled("  p99 ", DIM),
        Span::styled(time(summary.p99_us), BOLD),
        Span::styled("  errors ", DIM),
        Span::styled(errors.to_string(), if errors > 0 { BAD } else { GOOD }),
    ]);

    // Columns are where the datagrams were counted: out, sent by the load,
    // taken by the relay, forwarded to echo; back, received by the load,
    // returned by the relay, answered by echo.
    let out = [summary.sent, summary.relay_in, summary.forwarded].map(count);
    let back = [summary.received, summary.returned, summary.replies].map(count);
    let header = ["load", "relay↔clt", "relay↔echo"].map(str::to_owned);
    let row = |label: &str, cells: &[String; 3], style: Style| {
        let mut spans = vec![Span::styled(format!("{label:<6}"), DIM)];
        for (index, cell) in cells.iter().enumerate() {
            let width = [&out, &back, &header]
                .map(|r| r[index].chars().count())
                .into_iter()
                .max()
                .unwrap_or(0);
            spans.push(Span::styled(format!("  {cell:>width$}"), style));
        }
        Line::from(spans)
    };

    let mut lines = vec![
        headline,
        row("", &header, DIM),
        row("out →", &out, BOLD),
        row("back ←", &back, BOLD),
        Line::from(vec![
            Span::styled("p50 ", DIM),
            Span::raw(time(summary.p50_us)),
            Span::styled("  max ", DIM),
            Span::raw(time(summary.max_us)),
            Span::styled("  sessions ", DIM),
            Span::raw(count(summary.sessions)),
            Span::styled(", peak ", DIM),
            Span::raw(count(summary.sessions_peak)),
        ]),
    ];
    if errors > 0 {
        let named: Vec<String> = summary
            .errors
            .iter()
            .map(|(name, count)| format!("{name} {count}"))
            .collect();
        lines.push(Line::styled(format!("errors: {}", named.join(", ")), BAD));
    }
    lines
}

/// Draws the view Tab selected, under a title that names every view.
fn draw_view(frame: &mut Frame, app: &App, area: Rect) {
    let mut title = vec![Span::raw(" ")];
    for (index, view) in View::ALL.into_iter().enumerate() {
        if index > 0 {
            title.push(Span::styled(" │ ", DIM));
        }
        let style = if view == app.view {
            BOLD.add_modifier(Modifier::REVERSED)
        } else {
            DIM
        };
        title.push(Span::styled(view.name(), style));
    }
    title.push(Span::raw(" "));
    let mut block = Block::bordered().title(Line::from(title));
    let height = usize::from(block.inner(area).height);
    let text = match app.view {
        View::Output => {
            let below = app.log.below(height);
            if below > 0 {
                let newer = format!(" {below} newer below: End follows ");
                block = block.title(Line::styled(newer, WAIT).right_aligned());
            }
            let lines: Vec<_> = app.log.window(height).map(entry_line).collect();
            Paragraph::new(lines)
        }
        View::Commands => scrolled(command_lines(app), app.view_scroll),
        View::Report => scrolled(report_lines(app), app.view_scroll),
    };
    frame.render_widget(text.block(block), area);
}

fn scrolled(lines: Vec<Line<'_>>, scroll: u16) -> Paragraph<'_> {
    Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((scroll, 0))
}

/// The command line of each program, so that the trial can be repeated in
/// a shell.
fn command_lines(app: &App) -> Vec<Line<'_>> {
    let mut lines = Vec::new();
    for role in Role::ALL {
        lines.push(Line::styled(format!("# {}", role.name()), DIM));
        let line = match (app.child(role), role) {
            (Some(child), _) => Line::raw(format!("$ {}", child.command)),
            (None, Role::Echo) => {
                let command = program::command_line(role.binary(), &program::echo_args());
                Line::raw(format!("$ {command}"))
            }
            (None, Role::Relay) => Line::styled("(starts once echo is listening)", DIM),
            (None, Role::Load) => Line::styled("(starts once the relay is listening)", DIM),
        };
        lines.push(line);
        if let Some(addr) = app.child(role).and_then(|child| child.address) {
            lines.push(Line::styled(
                format!("# To replay, replace port 0 with {}.", addr.port()),
                DIM,
            ));
        }
    }
    lines
}

/// The load's report and the relay's last stats line, as they wrote them.
fn report_lines(app: &App) -> Vec<Line<'_>> {
    fn raw<'a>(line: Option<&'a String>, missing: &'static str) -> Line<'a> {
        match line {
            Some(line) => Line::raw(line.as_str()),
            None => Line::styled(missing, DIM),
        }
    }
    vec![
        Line::styled("# load report", DIM),
        raw(app.report.as_ref(), "(written when the load ends)"),
        Line::styled("# relay stats", DIM),
        raw(
            app.stats.as_ref(),
            "(written every second while the relay runs)",
        ),
    ]
}

/// A line of output, after the program it is from, coloured by who wrote
/// it and how serious it is.
fn entry_line(entry: &Entry) -> Line<'_> {
    let level = |prefix| entry.text.starts_with(prefix);
    let style = match entry.source {
        Source::Err if level("error:") || level("panic:") => BAD,
        Source::Err if level("warn:") => WAIT,
        Source::Err if level("debug:") => DIM,
        Source::Out | Source::Err => Style::new(),
        Source::Note => Style::new().fg(Color::Cyan),
        Source::Problem => BOLD.fg(Color::Red),
    };
    let role = entry.role.map_or("", Role::name);
    Line::from(vec![
        Span::styled(format!("{role:<6}"), DIM),
        Span::styled(entry.text.as_str(), style),
    ])
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::*;
    use crate::app::Launcher;
    use crate::app::tests::{FAKE, done, wait};

    fn press(app: &mut App, code: KeyCode) {
        app.key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    /// The screen as text, and where the cursor is if it shows.
    fn screen(app: &App, width: u16, height: u16) -> (Vec<String>, Option<(u16, u16)>) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let frame = terminal.draw(|frame| draw(frame, app)).unwrap();
        let symbols = frame
            .buffer
            .content
            .iter()
            .map(ratatui::buffer::Cell::symbol);
        let symbols: Vec<&str> = symbols.collect();
        let lines = symbols.chunks(usize::from(width).max(1));
        let lines = lines.map(|line| line.concat().trim_end().to_owned());
        let lines = lines.collect();
        let backend = terminal.backend_mut();
        let cursor = backend.cursor_visible().then(|| backend.cursor_position());
        (lines, cursor.map(|at| (at.x, at.y)))
    }

    fn has(lines: &[String], text: &str) -> bool {
        lines.iter().any(|line| line.contains(text))
    }

    fn finished() -> App {
        let mut app = App::new(Launcher::Script(FAKE));
        press(&mut app, KeyCode::Enter);
        wait(&mut app, "end", done);
        app
    }

    /// The words of the line in a box that starts with `first`.
    fn row(lines: &[String], first: &str) -> Vec<String> {
        let inside = lines.iter().map(|line| line.trim_matches('│'));
        let found = inside.clone().find(|line| line.starts_with(first));
        let line = found.unwrap_or_else(|| panic!("no {first}: {lines:#?}"));
        line.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn draws_a_trial_that_has_not_run() {
        let app = App::new(Launcher::Script(FAKE));
        let (lines, cursor) = screen(&app, 90, 18);
        let has = |text| has(&lines, text);
        assert!(has(
            " udepe relay trial  Enter runs echo, relay and load on 127.0.0.1"
        ));
        assert!(has("┌ trial ─"), "{lines:#?}");
        assert!(has("│▸ rate      1000 datagrams/s"), "{lines:#?}");
        assert!(has("│  clients   4 sockets"), "{lines:#?}");
        assert!(has("│  duration  10 s"), "{lines:#?}");
        assert!(
            has("│load  4 clients → 127.0.0.1:*  not started"),
            "{lines:#?}"
        );
        assert!(
            has("│relay 127.0.0.1:* → 127.0.0.1:*  not started"),
            "{lines:#?}"
        );
        assert!(has("│echo  127.0.0.1:*  not started"), "{lines:#?}");
        assert!(has("│loss –  p99 –  errors 0"), "{lines:#?}");
        assert_eq!(row(&lines, "out"), ["out", "→", "–", "–", "–"]);
        assert!(has("┌ output │ commands │ report ─"), "{lines:#?}");
        assert!(
            has(" Enter run  Esc stop  ↑↓ setting  Tab view  PgUp/PgDn scroll  ^C quit"),
            "{lines:#?}"
        );
        assert_eq!(cursor, Some((17, 2)), "after the rate");
    }

    #[test]
    fn draws_the_results_of_a_finished_trial() {
        let app = finished();
        let (lines, cursor) = screen(&app, 100, 30);
        let has = |text| has(&lines, text);
        assert!(has(" udepe relay trial  finished"), "{lines:#?}");
        assert!(has("│loss 2.50%  p99 250 µs  errors 0"), "{lines:#?}");
        assert!(has("load  relay↔clt  relay↔echo"), "{lines:#?}");
        assert_eq!(row(&lines, "out"), ["out", "→", "40", "40", "40"]);
        assert_eq!(row(&lines, "back"), ["back", "←", "39", "40", "40"]);
        assert!(
            has("│p50 80 µs  max 900 µs  sessions 0, peak 4"),
            "{lines:#?}"
        );
        assert!(
            has("│load  4 clients → 127.0.0.1:40002  ended"),
            "{lines:#?}"
        );
        assert!(has("│relay 127.0.0.1:40002 → 127.0.0.1:40001  ended"));
        assert!(has("│echo  127.0.0.1:40001  ended"));
        assert!(has("│      trial finished"), "{lines:#?}");
        assert!(
            has("│relay info: forwarding to 127.0.0.1:40001"),
            "{lines:#?}"
        );
        assert!(has("┌ trial ─"));
        assert_eq!(cursor, Some((17, 2)), "editable again");
    }

    #[test]
    fn errors_show_by_name_beside_loss_and_p99() {
        let mut app = App::new(Launcher::Script(FAKE));
        app.stats = Some("stats: forward_dropped=2 return_refused=1".to_owned());
        app.report = Some("sent=10 lost=3 p99_us=1500 misrouted=1".to_owned());
        let (lines, _) = screen(&app, 80, 24);
        assert!(
            has(&lines, "│loss 30.00%  p99 1.5 ms  errors 4"),
            "{lines:#?}"
        );
        assert!(
            has(
                &lines,
                "│errors: misrouted 1, forward_dropped 2, return_refused 1"
            ),
            "{lines:#?}"
        );
    }

    #[test]
    fn a_running_trial_locks_its_settings() {
        let mut app = App::new(Launcher::Script(
            "echo 'listening on 127.0.0.1:1' >&2; while :; do sleep 0.02; done",
        ));
        press(&mut app, KeyCode::Enter);
        wait(&mut app, "relay", |app| app.child(Role::Relay).is_some());
        let (lines, cursor) = screen(&app, 90, 20);
        assert!(
            has(&lines, "┌ trial (locked while running) ─"),
            "{lines:#?}"
        );
        assert!(
            has(&lines, "udepe relay trial  starting relay"),
            "{lines:#?}"
        );
        assert!(has(&lines, "│echo  127.0.0.1:1  ready"), "{lines:#?}");
        assert!(
            has(&lines, "│relay 127.0.0.1:* → 127.0.0.1:1  starting"),
            "{lines:#?}"
        );
        assert_eq!(cursor, None);
        app.shutdown(std::time::Duration::from_secs(5));
    }

    #[test]
    fn commands_and_report_are_a_tab_away_on_a_narrow_screen() {
        let mut app = finished();
        let (lines, _) = screen(&app, 40, 40);
        assert!(
            has(&lines, " Enter run  Esc stop  Tab view  ^C quit"),
            "{lines:#?}"
        );
        assert!(
            has(&lines, "│loss 2.50%  p99 250 µs  errors 0"),
            "{lines:#?}"
        );
        assert_eq!(row(&lines, "back"), ["back", "←", "39", "40", "40"]);
        assert!(has(&lines, "│echo  127.0.0.1:40001  ended"), "{lines:#?}");

        press(&mut app, KeyCode::Tab);
        let (lines, _) = screen(&app, 40, 40);
        let text = lines.concat();
        for command in [
            "$ udepe-bench echo 0 --bind 127.0.0.1",
            "--forward 127.0.0.1 40001",
            "--rate 1000 --clients 4 --duration 10",
        ] {
            let words = command.split(' ').all(|word| text.contains(word));
            assert!(words, "{command}: {lines:#?}");
        }
        assert!(
            has(&lines, "│$ udepe-bench load 127.0.0.1 40002"),
            "wrapped: {lines:#?}"
        );

        press(&mut app, KeyCode::Tab);
        let (lines, _) = screen(&app, 40, 40);
        assert!(has(&lines, "│# load report"), "{lines:#?}");
        assert!(has(&lines, "│offered_pps=10 sent=40"), "{lines:#?}");
        assert!(has(&lines, "│# relay stats"), "{lines:#?}");
        assert!(has(&lines, "│stats: client_datagrams=40"), "{lines:#?}");
        press(&mut app, KeyCode::PageDown);
        let (lines, _) = screen(&app, 40, 40);
        assert!(!has(&lines, "# load report"), "scrolled: {lines:#?}");
    }

    #[test]
    fn commands_before_a_run_say_what_starts_when() {
        let mut app = App::new(Launcher::Script(FAKE));
        press(&mut app, KeyCode::Tab);
        let (lines, _) = screen(&app, 80, 24);
        assert!(
            has(&lines, "│$ udepe-bench echo 0 --bind 127.0.0.1"),
            "{lines:#?}"
        );
        assert!(
            has(&lines, "│(starts once echo is listening)"),
            "{lines:#?}"
        );
        assert!(
            has(&lines, "│(starts once the relay is listening)"),
            "{lines:#?}"
        );
    }

    #[test]
    fn a_scrolled_log_says_how_much_is_below() {
        let mut app = finished();
        let (lines, _) = screen(&app, 80, 24);
        let total = app.log.window(usize::MAX).count();
        assert!(total > 10, "{lines:#?}");
        press(&mut app, KeyCode::PageUp);
        let (lines, _) = screen(&app, 80, 24);
        assert!(has(&lines, " newer below: End follows ┐"), "{lines:#?}");
        press(&mut app, KeyCode::End);
        let (lines, _) = screen(&app, 80, 24);
        assert!(!has(&lines, "newer below"), "{lines:#?}");
    }

    #[test]
    fn every_size_draws() {
        let mut app = finished();
        for view in 0..3 {
            for (width, height) in [(0, 0), (1, 1), (10, 3), (30, 8), (40, 12), (200, 60)] {
                screen(&app, width, height);
            }
            assert_eq!(app.view, View::ALL[view]);
            press(&mut app, KeyCode::Tab);
        }
    }
}
