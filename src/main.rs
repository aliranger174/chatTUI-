mod api;
mod app;
mod clipboard;
mod code;
mod config;
mod context;
mod paths;
mod sandbox;
mod session;
mod tools;
mod ui;

use anyhow::{Context, Result};
use app::App;
use config::Config;
use crossterm::{
    event::{
        self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
        MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};
use session::manager::SessionManager;
use std::env;
use std::io::{self, stdout};
use tokio::time::Duration;
use ui::selection::Selection;

#[tokio::main]
async fn main() -> Result<()> {
    let mut config = Config::load()?;
    apply_cli_args(&mut config)?;
    let sessions = SessionManager::load()?;
    let mut app = App::new(config, sessions);
    let mut terminal = setup_terminal()?;
    // A panic on the terminal's thread ends the app: restore the terminal
    // before the message prints. A panic in a background task unwinds into
    // a task error that the app shows as a failed request or tool; printing
    // it here as well would draw over the screen.
    let ui_thread = std::thread::current().id();
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == ui_thread {
            let _ = execute!(
                stdout(),
                event::DisableFocusChange,
                event::DisableMouseCapture,
                event::DisableBracketedPaste,
                LeaveAlternateScreen
            );
            let _ = disable_raw_mode();
            previous_hook(info);
        }
    }));
    let result = run(&mut terminal.terminal, &mut app).await;
    let restore = terminal.restore();
    if result.is_ok() {
        restore?;
    } else if let Err(error) = restore {
        eprintln!("terminal restoration also failed: {error}");
    }
    result
}

fn apply_cli_args(config: &mut Config) -> Result<()> {
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--sandbox" | "--target" | "--workspace" => {
                let path = args
                    .next()
                    .context("--sandbox / --target / --workspace requires a directory path")?;
                config.sandbox.workspace_root = path;
            }
            "--help" | "-h" => {
                eprintln!(
                    "chatTUI\n  --sandbox <dir>   Workspace required for all tools (Ask First by default)\n  --target <dir>    Same as --sandbox\n  --workspace <dir> Same as --sandbox\n"
                );
                std::process::exit(0);
            }
            other if other.starts_with('-') => {
                anyhow::bail!("unknown flag {other} — try --help");
            }
            _ => {}
        }
    }
    Ok(())
}

/// Transcript lines one mouse-wheel notch scrolls.
const MOUSE_SCROLL_LINES: i32 = 3;

async fn run(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>, app: &mut App) -> Result<()> {
    // Redraw only when something can have changed: after input, and every
    // tick while work or an animation is running (plus one tick after it
    // stops, to draw the final state). An idle app draws nothing.
    let mut selection = Selection::default();
    let mut dirty = true;
    let mut review_visible = false;
    let mut was_animating = false;
    loop {
        dirty |= app.poll_shell().await;
        app.receive_token().await;
        app.receive_models();
        dirty |= app.receive_clipboard().await;
        if std::mem::take(&mut app.work_reveal) {
            ui::transcript::reveal_work(app, selection.area());
        }
        let animating = app.is_animating();
        if dirty || animating || was_animating {
            let frame = terminal.draw(|frame| ui::render(frame, app, &mut selection))?;
            review_visible = app.overlay.is_none()
                && app.awaiting_approval()
                && ui::overlay::review_fits(frame.area);
            dirty = false;
        }
        was_animating = animating;

        if event::poll(Duration::from_millis(50))? {
            loop {
                match event::read()? {
                    Event::Key(key) if should_handle(&key) => {
                        // Never accept a positive answer on a resize notice or
                        // before the review has been drawn after an overlay.
                        if !review_visible
                            && app.awaiting_approval()
                            && matches!(key.code, KeyCode::Char('y' | 'f'))
                        {
                            break;
                        }
                        // Windows sends a Press *and* a Release event per keystroke; only the
                        // press may reach handle_key() or every key would act twice.
                        dirty = true;
                        let cancelled = selection.cancel();
                        if !(cancelled && key.code == KeyCode::Esc) && !handle_key(app, key) {
                            return Ok(());
                        }
                    }
                    Event::Mouse(mouse) => dirty |= handle_mouse(app, &mut selection, mouse),
                    Event::Paste(text) => {
                        selection.cancel();
                        app.paste(&text);
                        dirty = true;
                    }
                    Event::Resize(..) | Event::FocusLost => {
                        selection.cancel();
                        review_visible = false;
                        dirty = true;
                    }
                    _ => {}
                }
                if !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }
        if app.should_quit {
            // A spawned filesystem worker or shell still owns the tool's
            // outcome. Let cancellation finish and save that outcome before
            // dropping the runtime and exiting the process.
            if app.has_inflight_tool() {
                if !app.is_stopping_tool() {
                    app.interrupt();
                }
            } else {
                return Ok(());
            }
        }
    }
}

/// Only redraw for events that change the visible transcript or selection.
fn handle_mouse(app: &mut App, selection: &mut Selection, mouse: MouseEvent) -> bool {
    if app.overlay.is_some() || app.awaiting_approval() {
        return selection.cancel();
    }
    let (x, y) = (mouse.column, mouse.row);
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => selection.start(x, y),
        MouseEventKind::Drag(MouseButton::Left) => selection.drag(x, y),
        MouseEventKind::Up(MouseButton::Left) => {
            let work = selection.clicked_work(x, y);
            if let Some(text) = selection.finish(x, y) {
                app.copy_selection(text);
            } else if let Some(index) = work {
                ui::transcript::click_work(app, selection.area(), index);
            }
            true
        }
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            selection.cancel();
            let direction = if mouse.kind == MouseEventKind::ScrollUp {
                1
            } else {
                -1
            };
            app.scroll(direction * MOUSE_SCROLL_LINES);
            true
        }
        _ => false,
    }
}

/// Whether a key event may be forwarded to [`handle_key`].
///
/// crossterm's Windows console backend maps the console `key_down` flag straight onto
/// [`KeyEventKind`], so one physical keystroke arrives as **two** `Event::Key`s: a `Press` and a
/// `Release` (crossterm `src/event/sys/windows/parse.rs`). Handling both doubles every action on
/// Windows — typing `/` inserts `//`, backspace deletes two characters, arrows move twice,
/// ctrl+c quits on the first press. Unix backends only ever emit `Press` unless the kitty keyboard
/// protocol is turned on (`PushKeyboardEnhancementFlags` + `REPORT_EVENT_TYPES`), which this app
/// never does, so filtering here is a no-op on Linux/macOS.
///
/// `Repeat` is allowed through as well: no crossterm backend produces it today (Windows reports a
/// held key as a stream of `Press`es, plain Unix reports nothing), but it keeps auto-repeat working
/// if keyboard enhancement flags are ever enabled. `Release` is dropped outright — it carries no
/// character/code information that a press did not already deliver.
///
/// Do not "simplify" this check away: it looks redundant to anyone testing only on Linux.
fn should_handle(key: &KeyEvent) -> bool {
    matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
}

/// Returns `false` when the app should exit.
fn handle_key(app: &mut App, key: KeyEvent) -> bool {
    // ctrl+c: press twice within 2s to quit, from any state.
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        app.prime_quit();
        if app.should_quit && app.streaming && !app.is_stopping_tool() {
            app.interrupt();
        }
        return !app.should_quit || app.has_inflight_tool();
    }

    // Global keys.
    match key.code {
        KeyCode::Esc => {
            if app.awaiting_approval()
                && (key.kind != KeyEventKind::Press || !key.modifiers.is_empty())
            {
                return true;
            }
            app.escape();
            return true;
        }
        KeyCode::Char('g') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.toggle_code();
            return true;
        }
        KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.toggle_thinking();
            return true;
        }
        KeyCode::Char('o') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.toggle_work_nav();
            return true;
        }
        _ => {}
    }

    // Overlays consume every remaining key so an open popup and the transcript
    // (or the composer) can never fight over the same input.
    match app.overlay {
        Some(app::Overlay::Shortcuts) => {
            if matches!(key.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('?')) {
                app.overlay = None;
            }
            return true;
        }
        Some(app::Overlay::History { .. }) => {
            match key.code {
                KeyCode::Up => app.move_history_selection(-1),
                KeyCode::Down => app.move_history_selection(1),
                KeyCode::PageUp => app.move_history_selection(-(app::OVERLAY_ROWS as i32)),
                KeyCode::PageDown => app.move_history_selection(app::OVERLAY_ROWS as i32),
                KeyCode::Enter => app.load_selected_session(),
                KeyCode::Char('d') => app.delete_selected_session(),
                _ => {}
            }
            return true;
        }
        Some(app::Overlay::Code { .. }) => {
            match key.code {
                KeyCode::Up => app.move_code_selection(-1),
                KeyCode::Down => app.move_code_selection(1),
                KeyCode::PageUp => app.move_code_selection(-(app::OVERLAY_ROWS as i32)),
                KeyCode::PageDown => app.move_code_selection(app::OVERLAY_ROWS as i32),
                KeyCode::Enter => app.copy_selected_code(),
                _ => {}
            }
            return true;
        }
        Some(app::Overlay::Models { .. }) => {
            match key.code {
                KeyCode::Up => app.move_model_selection(-1),
                KeyCode::Down => app.move_model_selection(1),
                KeyCode::PageUp => app.move_model_selection(-(app::OVERLAY_ROWS as i32)),
                KeyCode::PageDown => app.move_model_selection(app::OVERLAY_ROWS as i32),
                KeyCode::Enter => app.apply_selected_model(),
                KeyCode::Char('r') | KeyCode::Char('R') => app.refresh_models(),
                _ => {}
            }
            return true;
        }
        Some(app::Overlay::Providers { .. }) => {
            match key.code {
                KeyCode::Up => app.move_provider_selection(-1),
                KeyCode::Down => app.move_provider_selection(1),
                KeyCode::PageUp => app.move_provider_selection(-(app::OVERLAY_ROWS as i32)),
                KeyCode::PageDown => app.move_provider_selection(app::OVERLAY_ROWS as i32),
                KeyCode::Enter => app.apply_selected_provider(),
                _ => {}
            }
            return true;
        }
        Some(app::Overlay::Effort { .. }) => {
            match key.code {
                KeyCode::Up => app.move_effort_selection(-1),
                KeyCode::Down => app.move_effort_selection(1),
                KeyCode::Enter => app.apply_selected_effort(),
                _ => {}
            }
            return true;
        }
        Some(app::Overlay::Permissions { .. }) => {
            match key.code {
                KeyCode::Up => app.move_permission_selection(-1),
                KeyCode::Down => app.move_permission_selection(1),
                KeyCode::Enter => app.apply_selected_permission(),
                _ => {}
            }
            return true;
        }
        None => {}
    }

    // Transcript scrolling (only when no overlay is open): pgup moves the
    // view up toward older messages, pgdn back down to the newest ones.
    match key.code {
        KeyCode::PageUp => {
            app.scroll(10);
            return true;
        }
        KeyCode::PageDown => {
            app.scroll(-10);
            return true;
        }
        _ => {}
    }

    // A tool call waiting for approval owns the answer keys: `y` runs it,
    // `n` denies it. Everything else is swallowed so nothing typed while the
    // prompt is up lands in the composer (esc still interrupts the run, and
    // pgup/pgdn scrolled above). Only a plain press answers — not a repeat
    // event (a held key, on backends that report one) and not a ctrl/alt
    // combination — so a stray key can't approve a call.
    if app.awaiting_approval() {
        let deliberate = key.kind == KeyEventKind::Press && key.modifiers.is_empty();
        if deliberate {
            match key.code {
                KeyCode::Tab => app.next_approval_page(),
                KeyCode::Char('y') => app.answer_approval(true),
                KeyCode::Char('f') => app.approve_file_edits(),
                KeyCode::Char('n') => app.answer_approval(false),
                _ => {}
            }
        }
        return true;
    }

    // Browsing finished work owns the arrows and Enter. The draft is left as
    // it is, and typing does nothing until esc returns to the composer.
    if app.work_nav_active() {
        match key.code {
            KeyCode::Up => app.move_work_selection(-1),
            KeyCode::Down => app.move_work_selection(1),
            KeyCode::Enter => app.toggle_selected_work(),
            _ => {}
        }
        return true;
    }

    // Nothing else claimed the key, so it belongs to the composer.
    match key.code {
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
            app.insert_newline();
            app.on_composer_changed();
        }
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => {
            app.insert_newline();
            app.on_composer_changed();
        }
        KeyCode::Enter => app.submit(),
        KeyCode::Tab => app.accept_slash(),
        // Legacy terminals send Ctrl+Backspace as Ctrl+H.
        KeyCode::Backspace | KeyCode::Char('h') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.backspace_word();
            app.on_composer_changed();
        }
        KeyCode::Backspace => {
            app.backspace();
            app.on_composer_changed();
        }
        KeyCode::Up if app.slash_open() => app.slash_up(),
        KeyCode::Down if app.slash_open() => app.slash_down(),
        KeyCode::Up => app.recall_prev(),
        KeyCode::Down => app.recall_next(),
        // Cursor navigation: left/right arrows move letter by letter;
        // ctrl+arrow and the classic alt+b / alt+f jump whole words.
        KeyCode::Left if key.modifiers.contains(KeyModifiers::CONTROL) => app.move_word_left(),
        KeyCode::Right if key.modifiers.contains(KeyModifiers::CONTROL) => app.move_word_right(),
        KeyCode::Left => app.move_cursor_left(),
        KeyCode::Right => app.move_cursor_right(),
        KeyCode::Home => app.move_cursor_home(),
        KeyCode::End => app.move_cursor_end(),
        KeyCode::Char('b') if key.modifiers.contains(KeyModifiers::ALT) => app.move_word_left(),
        KeyCode::Char('f') if key.modifiers.contains(KeyModifiers::ALT) => app.move_word_right(),
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.clear_composer();
        }
        KeyCode::Char('?') if app.composer.is_empty() => app.toggle_shortcuts(),
        KeyCode::Char(ch)
            if !key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT) =>
        {
            app.insert_char(ch);
            app.on_composer_changed();
        }
        _ => {}
    }
    true
}

/// Tracks each setup step so early errors and ordinary exits unwind the
/// terminal. The panic hook above handles abort-profile panics on this thread.
#[derive(Default)]
struct TerminalState {
    raw: bool,
    alternate: bool,
    paste: bool,
    mouse: bool,
    focus: bool,
}

impl TerminalState {
    fn restore(&mut self) -> Result<()> {
        let mut first_error = None;
        if self.focus {
            if let Err(error) = execute!(stdout(), event::DisableFocusChange) {
                first_error = Some(error);
            }
            self.focus = false;
        }
        if self.mouse {
            if let Err(error) = execute!(stdout(), event::DisableMouseCapture) {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
            self.mouse = false;
        }
        if self.paste {
            if let Err(error) = execute!(stdout(), event::DisableBracketedPaste) {
                if first_error.is_none() { first_error = Some(error); }
            }
            self.paste = false;
        }
        if self.alternate {
            if let Err(error) = execute!(stdout(), LeaveAlternateScreen) {
                if first_error.is_none() { first_error = Some(error); }
            }
            self.alternate = false;
        }
        if self.raw {
            if let Err(error) = disable_raw_mode() {
                if first_error.is_none() { first_error = Some(error); }
            }
            self.raw = false;
        }
        match first_error {
            Some(error) => Err(error.into()),
            None => Ok(()),
        }
    }
}

impl Drop for TerminalState {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
    state: TerminalState,
}

impl TerminalGuard {
    fn restore(&mut self) -> Result<()> {
        let state = self.state.restore();
        let cursor = self.terminal.show_cursor();
        state?;
        cursor?;
        Ok(())
    }
}

fn setup_terminal() -> Result<TerminalGuard> {
    let mut state = TerminalState::default();
    enable_raw_mode()?;
    state.raw = true;
    execute!(stdout(), EnterAlternateScreen)?;
    state.alternate = true;
    execute!(stdout(), event::EnableBracketedPaste)?;
    state.paste = true;
    // Capture the mouse so the wheel scrolls the transcript. Without it many
    // terminals turn the wheel into Up/Down keys, which recall old prompts.
    // Left-drag selects transcript text and copies it on release.
    execute!(stdout(), event::EnableMouseCapture)?;
    state.mouse = true;
    execute!(stdout(), event::EnableFocusChange)?;
    state.focus = true;
    let terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
    Ok(TerminalGuard { terminal, state })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::ReasoningEffort;
    use crate::app::Cell;

    fn key(code: KeyCode, kind: KeyEventKind) -> KeyEvent {
        KeyEvent::new_with_kind(code, KeyModifiers::NONE, kind)
    }

    #[test]
    fn ctrl_backspace_and_legacy_bs_delete_words_without_opening_history() {
        for code in [KeyCode::Backspace, KeyCode::Char('h')] {
            let mut app = App::new(Config::default(), SessionManager::for_tests());
            app.set_composer_text("one 猫  ".into());
            let delete = KeyEvent::new(code, KeyModifiers::CONTROL);
            for expected in ["one ", "", ""] {
                handle_key(&mut app, delete);
                assert!(app.overlay.is_none());
                assert_eq!(app.composer, expected);
            }
        }
    }

    #[test]
    fn press_is_forwarded_and_release_is_dropped() {
        for code in [
            KeyCode::Char('/'),
            KeyCode::Backspace,
            KeyCode::Left,
            KeyCode::Enter,
            KeyCode::Char('c'),
        ] {
            assert!(
                should_handle(&key(code, KeyEventKind::Press)),
                "{code:?} press"
            );
            assert!(
                !should_handle(&key(code, KeyEventKind::Release)),
                "{code:?} release must never reach handle_key"
            );
        }
    }

    #[test]
    fn windows_press_release_pair_yields_a_single_forwarded_event() {
        // What the Windows console backend delivers for one physical "/" keystroke.
        let keystroke = [
            key(KeyCode::Char('/'), KeyEventKind::Press),
            key(KeyCode::Char('/'), KeyEventKind::Release),
        ];
        let forwarded: Vec<KeyEvent> = keystroke.into_iter().filter(should_handle).collect();
        assert_eq!(
            forwarded.len(),
            1,
            "a keystroke must be handled exactly once"
        );
        assert_eq!(forwarded[0].kind, KeyEventKind::Press);
    }

    #[test]
    fn unix_press_only_stream_is_untouched_by_the_filter() {
        // Unix backends emit Press for every keystroke, so nothing is dropped there.
        let typed = ['h', 'i'].map(|ch| key(KeyCode::Char(ch), KeyEventKind::Press));
        assert!(typed.iter().all(should_handle));
    }

    #[test]
    fn repeat_is_allowed_so_held_keys_still_auto_repeat() {
        assert!(should_handle(&key(
            KeyCode::Char('a'),
            KeyEventKind::Repeat
        )));
        assert!(should_handle(&key(KeyCode::Down, KeyEventKind::Repeat)));
    }

    #[test]
    fn ctrl_t_is_ignored_while_plain_t_still_types() {
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        let t = KeyCode::Char('t');
        assert!(handle_key(&mut app, KeyEvent::new(t, KeyModifiers::CONTROL)));
        assert!(app.overlay.is_none());
        assert!(app.cells.is_empty());
        assert!(app.composer.is_empty());
        assert!(handle_key(&mut app, key(t, KeyEventKind::Press)));
        assert_eq!(app.composer, "t");
    }

    #[test]
    fn permissions_picker_preselects_wraps_and_only_applies_on_enter() {
        use crate::sandbox::permissions::PermissionMode;

        let mut app = App::new(Config::default(), SessionManager::for_tests());
        app.sandbox.set_mode(PermissionMode::Auto);
        app.composer = "/permissions".into();
        handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press));
        handle_key(&mut app, key(KeyCode::Down, KeyEventKind::Press));
        handle_key(&mut app, key(KeyCode::Char('x'), KeyEventKind::Press));
        assert!(app.composer.is_empty());
        assert_eq!(app.sandbox.config.permission_mode, PermissionMode::Auto);
        handle_key(&mut app, key(KeyCode::Esc, KeyEventKind::Press));
        assert!(app.overlay.is_none());
        assert_eq!(app.sandbox.config.permission_mode, PermissionMode::Auto);
        assert!(app.cells.is_empty());

        for (arrow, mode) in [
            (KeyCode::Down, PermissionMode::ReadOnly),
            (KeyCode::Up, PermissionMode::Auto),
            (KeyCode::Up, PermissionMode::Ask),
        ] {
            app.composer = "/permissions".into();
            app.submit();
            handle_key(&mut app, key(arrow, KeyEventKind::Press));
            handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press));
            assert!(app.overlay.is_none());
            assert_eq!(app.sandbox.config.permission_mode, mode);
            assert!(
                matches!(app.cells.last(), Some(app::Cell::Notice(text)) if text.contains(mode.label()))
            );
        }
        let count = app.cells.len();
        app.composer = "/permissions".into();
        app.submit();
        handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press));
        assert!(app.overlay.is_none());
        assert_eq!(app.cells.len(), count);
        assert!(app.sessions.current().messages.is_empty());
    }

    #[test]
    fn effort_picker_keys_select_and_apply() {
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        app.open_effort();

        handle_key(&mut app, key(KeyCode::Down, KeyEventKind::Press));
        assert!(matches!(app.overlay, Some(app::Overlay::Effort { selected: 1 })));
        handle_key(&mut app, key(KeyCode::Esc, KeyEventKind::Press));

        assert_eq!(app.config.reasoning_effort, ReasoningEffort::Auto);
        assert!(app.overlay.is_none());

        app.open_effort();
        handle_key(&mut app, key(KeyCode::Down, KeyEventKind::Press));
        handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press));

        assert_eq!(app.config.reasoning_effort, ReasoningEffort::Off);
        assert!(app.overlay.is_none());
    }

    fn work_cells() -> Vec<Cell> {
        use crate::session::manager::WorkRecord;
        let record = WorkRecord {
            elapsed_ms: 61_000,
            finished_at: 0,
        };
        vec![
            Cell::User("a".into()),
            Cell::Work {
                record,
                expanded: false,
                children: 0,
            },
            Cell::Assistant("x".into()),
            Cell::Work {
                record,
                expanded: false,
                children: 0,
            },
            Cell::Assistant("y".into()),
        ]
    }

    /// Row of the first frame line containing `text`.
    fn screen_row(terminal: &Terminal<ratatui::backend::TestBackend>, text: &str, width: usize) -> u16 {
        terminal
            .backend()
            .buffer()
            .content
            .chunks(width)
            .position(|row| {
                row.iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>()
                    .contains(text)
            })
            .unwrap_or_else(|| panic!("missing {text:?}")) as u16
    }

    #[test]
    fn ctrl_o_browses_finished_work_and_esc_returns_without_touching_the_draft() {
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        app.cells = work_cells();
        app.composer = "draft".into();
        app.streaming = true;
        handle_key(&mut app, KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert_eq!(app.work_nav, Some(3));
        app.paste("unwanted");
        handle_key(&mut app, key(KeyCode::Up, KeyEventKind::Press));
        assert_eq!(app.work_nav, Some(1));
        handle_key(&mut app, key(KeyCode::Enter, KeyEventKind::Press));
        assert!(matches!(app.cells[1], Cell::Work { expanded: true, .. }));
        handle_key(&mut app, key(KeyCode::Char('z'), KeyEventKind::Press));
        assert_eq!(app.composer, "draft");
        assert_eq!(app.work_nav, Some(1));
        handle_key(&mut app, key(KeyCode::Esc, KeyEventKind::Press));
        assert_eq!(app.work_nav, None);
        assert!(app.streaming, "esc returns from browsing without interrupting");
        assert_eq!(app.composer, "draft");
    }

    #[test]
    fn ctrl_o_does_not_browse_under_an_open_overlay() {
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        app.cells = work_cells();
        app.overlay = Some(app::Overlay::Shortcuts);
        handle_key(&mut app, KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert_eq!(app.work_nav, None);
        assert!(app.overlay.is_some());
    }

    #[test]
    fn a_click_on_a_work_row_toggles_it_on_release_and_a_drag_never_does() {
        use ratatui::backend::TestBackend;
        let record = crate::session::manager::WorkRecord {
            elapsed_ms: 61_000,
            finished_at: 0,
        };
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        app.cells = vec![
            Cell::User("ask".into()),
            Cell::Work {
                record,
                expanded: false,
                children: 1,
            },
            Cell::Notice("step note".into()),
            Cell::Assistant("done".into()),
        ];
        let mut terminal = Terminal::new(TestBackend::new(60, 30)).unwrap();
        let mut selection = Selection::default();
        terminal
            .draw(|frame| ui::render(frame, &app, &mut selection))
            .unwrap();
        let y = screen_row(&terminal, "Worked for 1m 01s", 60);

        let press = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: y,
            modifiers: KeyModifiers::NONE,
        };
        assert!(handle_mouse(&mut app, &mut selection, press));
        assert!(handle_mouse(
            &mut app,
            &mut selection,
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                ..press
            }
        ));
        assert!(matches!(app.cells[1], Cell::Work { expanded: true, .. }));
        terminal
            .draw(|frame| ui::render(frame, &app, &mut selection))
            .unwrap();
        assert_eq!(screen_row(&terminal, "Worked for 1m 01s", 60), y);
        assert!(terminal
            .backend()
            .buffer()
            .content
            .iter()
            .any(|cell| cell.symbol() == "⌄"));

        let before = app.scroll_from_bottom;
        handle_mouse(&mut app, &mut selection, press);
        assert!(handle_mouse(
            &mut app,
            &mut selection,
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 6,
                ..press
            }
        ));
        assert!(matches!(app.cells[1], Cell::Work { expanded: true, .. }));
        handle_mouse(&mut app, &mut selection, wheel(MouseEventKind::ScrollUp));
        assert!(app.scroll_from_bottom > before, "wheel still scrolls");
    }

    fn wheel(kind: MouseEventKind) -> MouseEvent {
        MouseEvent { kind, column: 0, row: 0, modifiers: KeyModifiers::NONE }
    }

    #[test]
    fn the_mouse_wheel_scrolls_the_transcript_but_not_an_open_overlay() {
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        let mut selection = Selection::default();
        handle_mouse(&mut app, &mut selection, wheel(MouseEventKind::ScrollUp));
        handle_mouse(&mut app, &mut selection, wheel(MouseEventKind::ScrollUp));
        assert_eq!(app.scroll_from_bottom, 2 * MOUSE_SCROLL_LINES as usize);
        handle_mouse(&mut app, &mut selection, wheel(MouseEventKind::ScrollDown));
        assert_eq!(app.scroll_from_bottom, MOUSE_SCROLL_LINES as usize);
        // The wheel never moves the prompt-recall history.
        assert!(app.composer.is_empty());

        app.overlay = Some(app::Overlay::Shortcuts);
        handle_mouse(&mut app, &mut selection, wheel(MouseEventKind::ScrollUp));
        assert_eq!(app.scroll_from_bottom, MOUSE_SCROLL_LINES as usize);
    }

    #[test]
    fn wheel_and_popups_cancel_mouse_selection_and_plain_motion_is_idle() {
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        let mut selection = Selection::default();
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(60, 20)).unwrap();
        terminal
            .draw(|f| ui::render(f, &app, &mut selection))
            .unwrap();
        let down = wheel(MouseEventKind::Down(MouseButton::Left));
        let drag = MouseEvent {
            column: 12,
            row: 1,
            ..wheel(MouseEventKind::Drag(MouseButton::Left))
        };
        assert!(!handle_mouse(
            &mut app,
            &mut selection,
            wheel(MouseEventKind::Moved)
        ));
        assert!(handle_mouse(&mut app, &mut selection, down));
        assert!(handle_mouse(&mut app, &mut selection, drag));
        assert!(!handle_mouse(&mut app, &mut selection, drag));
        handle_mouse(&mut app, &mut selection, wheel(MouseEventKind::ScrollUp));
        assert_eq!(selection.finish(12, 1), None);
        handle_mouse(&mut app, &mut selection, down);
        app.open_history();
        handle_mouse(&mut app, &mut selection, drag);
        assert!(!handle_mouse(&mut app, &mut selection, down));
        assert_eq!(selection.finish(12, 1), None);
    }
}
