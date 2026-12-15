//! Application loop, terminal lifecycle, and event handling.

use crate::chart::IndicatorKind;
use crate::health::{HealthReport, HealthUrl, TelemetryCandleView, TelemetryReport};
use crate::ledger::ReadOnlyLedger;
use crate::operator::{OperatorPrompt, OperatorRequest, OperatorRunner, SetStrategyRequest};
use crate::render::{render_ui_with_layout, ClickAction, LayoutMap};
use crate::state::{ActiveView, ChartTimeframe, PollOutcome, ViewState};
use crate::theme::Theme;
use futures_util::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyCode, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::Terminal;
use std::io::stdout;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

/// One poll of the health endpoint and read-only ledger.
#[must_use]
pub fn poll_once(db: &Path, url: &HealthUrl) -> PollOutcome {
    let health = url.fetch().map_err(|e| e.to_string());
    let ledger = ReadOnlyLedger::open(db)
        .and_then(|ledger| ledger.load_snapshot())
        .map_err(|e| e.to_string());
    PollOutcome { ledger, health }
}

/// Poll `/telemetry` only when `/health` advertises `"telemetry": true`.
#[must_use]
pub fn poll_telemetry(
    url: &HealthUrl,
    health: &Result<HealthReport, String>,
) -> Option<TelemetryReport> {
    match health {
        Ok(report) if report.telemetry => url.fetch_telemetry().ok(),
        _ => None,
    }
}

/// Choose the plain-text dump when requested, when stdout is not a TTY, or
/// when the terminal type is unusable (for example SSH without `TERM`).
#[must_use]
pub fn use_plain_mode(force_plain: bool, stdout_is_tty: bool, term: Option<&str>) -> bool {
    if force_plain || !stdout_is_tty {
        return true;
    }
    match term {
        Some(value) => {
            let trimmed = value.trim();
            trimmed.is_empty() || trimmed.eq_ignore_ascii_case("dumb")
        }
        None => true,
    }
}

/// Restore the terminal after leaving raw mode / the alternate screen.
pub fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(stdout(), DisableMouseCapture, LeaveAlternateScreen);
}

/// Run `restore` exactly once on explicit restore or drop (normal exit, error,
/// or unwind).
pub struct RestoreGuard<F: FnMut()> {
    restore: F,
    done: bool,
}

impl<F: FnMut()> RestoreGuard<F> {
    pub fn new(restore: F) -> Self {
        Self {
            restore,
            done: false,
        }
    }

    pub fn restore(&mut self) {
        if !self.done {
            self.done = true;
            (self.restore)();
        }
    }
}

impl<F: FnMut()> Drop for RestoreGuard<F> {
    fn drop(&mut self) {
        self.restore();
    }
}

fn install_panic_hook() {
    let original = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        original(info);
    }));
}

pub struct App {
    pub state: ViewState,
    pub should_quit: bool,
    pub poll_interval: Duration,
    pub layout: LayoutMap,
    operator: Option<Box<dyn OperatorRunner>>,
}

impl App {
    #[must_use]
    pub fn new(state: ViewState, poll_interval: Duration) -> Self {
        Self {
            state,
            should_quit: false,
            poll_interval,
            layout: LayoutMap::default(),
            operator: None,
        }
    }

    #[must_use]
    pub fn with_operator(mut self, runner: Box<dyn OperatorRunner>) -> Self {
        self.operator = Some(runner);
        self
    }

    pub fn handle_event(&mut self, event: Event) {
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                self.handle_key(key.code, key.modifiers);
            }
            Event::Mouse(mouse) => {
                self.handle_mouse(mouse);
            }
            Event::Resize(width, height) => {
                self.state.viewport = (width, height);
            }
            _ => {}
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        let col = mouse.column;
        let row = mouse.row;
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(action) = self.layout.hit_test(col, row).cloned() {
                    self.dispatch_click(action, col);
                }
            }
            MouseEventKind::Moved => {
                if self.state.active_view == ActiveView::FullscreenChart {
                    if let Some(inner) = self.layout.chart_plot_area {
                        if col >= inner.x
                            && col < inner.x.saturating_add(inner.width)
                            && row >= inner.y
                            && row < inner.y.saturating_add(inner.height)
                        {
                            self.state.chart_cursor_col = Some(usize::from(col - inner.x));
                        }
                    }
                }
            }
            MouseEventKind::ScrollUp => match self.state.active_view {
                ActiveView::FullscreenChart => self.state.zoom_chart(-10),
                ActiveView::StrategyLibrary => self.state.cycle_strategy(false),
                ActiveView::AgentBrain => {
                    if self
                        .layout
                        .decisions_area
                        .is_some_and(|r| row >= r.y && col >= r.x)
                    {
                        self.state.cycle_decision(false);
                    } else {
                        self.state.scroll_news(-1);
                    }
                }
                ActiveView::Dashboard => self.state.cycle_symbol(false),
            },
            MouseEventKind::ScrollDown => match self.state.active_view {
                ActiveView::FullscreenChart => self.state.zoom_chart(10),
                ActiveView::StrategyLibrary => self.state.cycle_strategy(true),
                ActiveView::AgentBrain => {
                    if self
                        .layout
                        .decisions_area
                        .is_some_and(|r| row >= r.y && col >= r.x)
                    {
                        self.state.cycle_decision(true);
                    } else {
                        self.state.scroll_news(1);
                    }
                }
                ActiveView::Dashboard => self.state.cycle_symbol(true),
            },
            _ => {}
        }
    }

    fn dispatch_click(&mut self, action: ClickAction, col: u16) {
        match action {
            ClickAction::ConfirmPrompt => self.confirm_active_prompt(),
            ClickAction::CancelPrompt => self.state.operator.cancel(),
            _ if self.state.operator.is_prompting() => {}
            ClickAction::SwitchView(view) => {
                self.state.active_view = view;
                self.state.chart_cursor_col = None;
            }
            ClickAction::SelectSymbol(idx) => {
                self.state.selected_symbol_idx = idx;
                self.state.chart_cursor_col = None;
            }
            ClickAction::SetTimeframe(tf) => self.state.set_timeframe(tf),
            ClickAction::ToggleIndicator(kind) => self.state.chart_indicators.toggle(kind),
            ClickAction::ChartPlotArea { inner } => {
                if col >= inner.x {
                    self.state.chart_cursor_col = Some(usize::from(col - inner.x));
                }
            }
            ClickAction::SelectStrategy(idx) => {
                self.state.selected_strategy_idx = idx;
            }
            ClickAction::ArmAssignStrategy(acct) => {
                if let Some(spec) = self.state.selected_strategy() {
                    self.state
                        .operator
                        .arm_set_strategy(acct, &spec.id, &spec.name);
                }
            }
            ClickAction::SelectDecision(idx) => {
                self.state.selected_decision_idx = idx;
            }
            ClickAction::ArmToggleAutonomy(enabled) => {
                self.state.operator.arm_set_autonomy(enabled);
            }
            ClickAction::ArmHalt => self.state.operator.arm_halt(),
            ClickAction::ArmClear => self.state.operator.arm_clear(),
        }
    }

    fn confirm_active_prompt(&mut self) {
        match self.state.operator.prompt.clone() {
            OperatorPrompt::ConfirmHalt { .. } | OperatorPrompt::ConfirmClear { .. } => {
                if let Some(request) = self.state.operator.confirm() {
                    self.execute_operator(request);
                }
            }
            OperatorPrompt::ConfirmSetStrategy { .. } => {
                if let Some(request) = self.state.operator.confirm_set_strategy() {
                    self.execute_set_strategy(request);
                }
            }
            OperatorPrompt::ConfirmSetAutonomy { .. } => {
                if let Some(enabled) = self.state.operator.confirm_set_autonomy() {
                    self.execute_set_autonomy(enabled);
                }
            }
            OperatorPrompt::Idle | OperatorPrompt::ClearReason { .. } => {}
        }
    }

    pub fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) {
        if code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL) {
            self.should_quit = true;
            return;
        }
        if self.state.operator.is_prompting() {
            match self.state.operator.prompt.clone() {
                OperatorPrompt::Idle => {}
                OperatorPrompt::ClearReason { .. } => match code {
                    KeyCode::Esc => self.state.operator.cancel(),
                    KeyCode::Enter => self.state.operator.submit_clear_reason(),
                    KeyCode::Backspace => self.state.operator.backspace(),
                    KeyCode::Char(ch) => self.state.operator.type_char(ch),
                    _ => {}
                },
                OperatorPrompt::ConfirmHalt { .. }
                | OperatorPrompt::ConfirmClear { .. }
                | OperatorPrompt::ConfirmSetStrategy { .. }
                | OperatorPrompt::ConfirmSetAutonomy { .. } => match code {
                    KeyCode::Char('y') | KeyCode::Char('Y') => self.confirm_active_prompt(),
                    KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                        self.state.operator.cancel();
                    }
                    _ => {}
                },
            }
            return;
        }
        match self.state.active_view {
            ActiveView::FullscreenChart => match code {
                KeyCode::Char('q') => self.should_quit = true,
                KeyCode::Esc | KeyCode::Char('f') => {
                    self.state.active_view = ActiveView::Dashboard;
                }
                KeyCode::Char('1') => self.state.chart_indicators.toggle(IndicatorKind::Ema),
                KeyCode::Char('2') => self.state.chart_indicators.toggle(IndicatorKind::Sma),
                KeyCode::Char('3') => self.state.chart_indicators.toggle(IndicatorKind::Bollinger),
                KeyCode::Char('4') => self.state.chart_indicators.toggle(IndicatorKind::Donchian),
                KeyCode::Char('5') => self.state.chart_indicators.toggle(IndicatorKind::Volume),
                KeyCode::Char('6') => self.state.chart_indicators.toggle(IndicatorKind::Rsi),
                KeyCode::Char('7') => self.state.chart_indicators.toggle(IndicatorKind::Macd),
                KeyCode::Char('t') => self.state.toggle_timeframe(),
                KeyCode::Up | KeyCode::Char('k') => self.state.cycle_symbol(false),
                KeyCode::Down | KeyCode::Char('j') => self.state.cycle_symbol(true),
                KeyCode::Left | KeyCode::Char('[') => {
                    let count = self
                        .state
                        .active_candles()
                        .len()
                        .min(self.state.chart_zoom_bars);
                    self.state.move_chart_cursor(-1, count, 0);
                }
                KeyCode::Right | KeyCode::Char(']') => {
                    let count = self
                        .state
                        .active_candles()
                        .len()
                        .min(self.state.chart_zoom_bars);
                    self.state.move_chart_cursor(1, count, 0);
                }
                KeyCode::Char('+') | KeyCode::Char('=') => self.state.zoom_chart(-10),
                KeyCode::Char('-') => self.state.zoom_chart(10),
                KeyCode::Char('s') => self.state.active_view = ActiveView::StrategyLibrary,
                KeyCode::Char('g') => self.state.active_view = ActiveView::AgentBrain,
                KeyCode::Char('h') => self.state.operator.arm_halt(),
                KeyCode::Char('c') => self.state.operator.arm_clear(),
                _ => {}
            },
            ActiveView::StrategyLibrary => match code {
                KeyCode::Char('q') => self.should_quit = true,
                KeyCode::Esc | KeyCode::Char('s') => self.state.close_strategy_library(),
                KeyCode::Up | KeyCode::Char('k') => self.state.cycle_strategy(false),
                KeyCode::Down | KeyCode::Char('j') => self.state.cycle_strategy(true),
                KeyCode::Char('a') => {
                    if let Some(spec) = self.state.selected_strategy() {
                        self.state
                            .operator
                            .arm_set_strategy("strategy_a", &spec.id, &spec.name);
                    }
                }
                KeyCode::Char('b') => {
                    if let Some(spec) = self.state.selected_strategy() {
                        self.state
                            .operator
                            .arm_set_strategy("strategy_b", &spec.id, &spec.name);
                    }
                }
                KeyCode::Char('f') => self.state.active_view = ActiveView::FullscreenChart,
                KeyCode::Char('g') => self.state.active_view = ActiveView::AgentBrain,
                KeyCode::Char('h') => self.state.operator.arm_halt(),
                KeyCode::Char('c') => self.state.operator.arm_clear(),
                _ => {}
            },
            ActiveView::AgentBrain => match code {
                KeyCode::Char('q') => self.should_quit = true,
                KeyCode::Esc | KeyCode::Char('g') => {
                    self.state.active_view = ActiveView::Dashboard;
                }
                KeyCode::Up | KeyCode::Char('k') => self.state.cycle_decision(false),
                KeyCode::Down | KeyCode::Char('j') => self.state.cycle_decision(true),
                KeyCode::Char('n') => self.state.scroll_news(1),
                KeyCode::Char('p') => self.state.scroll_news(-1),
                KeyCode::Char('e') => {
                    let enabled = self
                        .state
                        .agent_brain()
                        .is_some_and(|b| b.auto_steer_enabled);
                    self.state.operator.arm_set_autonomy(!enabled);
                }
                KeyCode::Char('f') => self.state.active_view = ActiveView::FullscreenChart,
                KeyCode::Char('s') => self.state.active_view = ActiveView::StrategyLibrary,
                KeyCode::Char('h') => self.state.operator.arm_halt(),
                KeyCode::Char('c') => self.state.operator.arm_clear(),
                _ => {}
            },
            ActiveView::Dashboard => match code {
                KeyCode::Char('q') | KeyCode::Esc => self.should_quit = true,
                KeyCode::Char('h') => self.state.operator.arm_halt(),
                KeyCode::Char('c') => self.state.operator.arm_clear(),
                KeyCode::Char('f') => self.state.active_view = ActiveView::FullscreenChart,
                KeyCode::Char('s') => self.state.toggle_strategy_library(),
                KeyCode::Char('g') => self.state.active_view = ActiveView::AgentBrain,
                KeyCode::Left => self.state.cycle_account(false),
                KeyCode::Right => self.state.cycle_account(true),
                KeyCode::Up | KeyCode::Char('k') => self.state.cycle_symbol(false),
                KeyCode::Down | KeyCode::Char('j') => self.state.cycle_symbol(true),
                KeyCode::Char('t') => self.state.toggle_timeframe(),
                _ => {}
            },
        }
    }

    fn execute_operator(&mut self, request: OperatorRequest) {
        let result = match &self.operator {
            Some(runner) => runner.run(request.action, &request.reason),
            None => Err("operator command runner not configured".to_owned()),
        };
        self.state
            .operator
            .record_result(request.action, &request.reason, &result);
    }

    fn execute_set_strategy(&mut self, request: SetStrategyRequest) {
        let result = match &self.operator {
            Some(runner) => runner.set_strategy(&request.account, &request.strategy_id),
            None => Err("operator command runner not configured".to_owned()),
        };
        self.state.operator.record_strategy_result(
            &request.account,
            &request.strategy_name,
            &result,
        );
    }

    fn execute_set_autonomy(&mut self, enabled: bool) {
        let result = match &self.operator {
            Some(runner) => runner.set_autonomy(enabled),
            None => Err("operator command runner not configured".to_owned()),
        };
        self.state.operator.record_autonomy_result(enabled, &result);
    }
}

/// Resolve when the shutdown watch flips to `true`.
pub async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// Spawn a task that flips `tx` on SIGTERM or Ctrl-C.
pub fn spawn_shutdown_listener(tx: watch::Sender<bool>) {
    tokio::spawn(async move {
        wait_for_os_shutdown().await;
        let _ = tx.send(true);
    });
}

async fn wait_for_os_shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// Run the alternate-screen TUI event loop until quit, signal, or error.
pub async fn run_tui(mut app: App, db_path: PathBuf, health_url: HealthUrl) -> Result<(), String> {
    {
        let _guard = RestoreGuard::new(restore_terminal);
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        spawn_shutdown_listener(shutdown_tx);
        install_panic_hook();
        enable_raw_mode().map_err(|e| format!("enable raw mode failed: {e}"))?;
        execute!(stdout(), EnterAlternateScreen, EnableMouseCapture)
            .map_err(|e| format!("enter alternate screen failed: {e}"))?;
        let backend = CrosstermBackend::new(stdout());
        let mut terminal =
            Terminal::new(backend).map_err(|e| format!("terminal setup failed: {e}"))?;

        let theme = Theme::detect();
        let mut events = EventStream::new();
        let interval = app.poll_interval.max(Duration::from_millis(50));
        let start = tokio::time::Instant::now() + interval;
        let mut tick = tokio::time::interval_at(start, interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let (poll_tx, mut poll_rx) = mpsc::channel::<(
            PollOutcome,
            Option<TelemetryReport>,
            Option<(String, ChartTimeframe, Vec<TelemetryCandleView>)>,
        )>(4);
        let mut poll_in_flight = false;

        loop {
            terminal
                .draw(|frame| {
                    app.layout = render_ui_with_layout(frame, &app.state, &theme);
                })
                .map_err(|e| format!("draw failed: {e}"))?;
            if app.should_quit {
                break;
            }
            tokio::select! {
                _ = tick.tick() => {
                    if !poll_in_flight {
                        poll_in_flight = true;
                        let db = db_path.clone();
                        let url = health_url.clone();
                        let tx = poll_tx.clone();
                        let wanted_candles = if app.state.active_view == ActiveView::FullscreenChart
                            || !matches!(app.state.chart_timeframe, ChartTimeframe::M5 | ChartTimeframe::H1)
                        {
                            app.state
                                .selected_market()
                                .map(|m| (m.symbol.clone(), app.state.chart_timeframe))
                        } else {
                            None
                        };
                        tokio::spawn(async move {
                            let res = tokio::task::spawn_blocking(move || {
                                let outcome = poll_once(&db, &url);
                                let telemetry = poll_telemetry(&url, &outcome.health);
                                let candles = wanted_candles.and_then(|(sym, tf)| {
                                    url.fetch_candles(&sym, tf.label())
                                        .ok()
                                        .map(|c| (sym, tf, c))
                                });
                                (outcome, telemetry, candles)
                            })
                                .await
                                .unwrap_or_else(|e| (
                                    PollOutcome {
                                        ledger: Err(format!("ledger poll task failed: {e}")),
                                        health: Err(format!("health poll task failed: {e}")),
                                    },
                                    None,
                                    None,
                                ));
                            let _ = tx.send(res).await;
                        });
                    }
                }
                Some((outcome, telemetry, candles)) = poll_rx.recv() => {
                    poll_in_flight = false;
                    app.state.apply_poll(&outcome);
                    app.state.apply_telemetry(telemetry);
                    if let Some((sym, tf, c)) = candles {
                        app.state.apply_candles(sym, tf, c);
                    }
                }
                maybe_event = events.next() => {
                    match maybe_event {
                        Some(Ok(event)) => app.handle_event(event),
                        Some(Err(err)) => {
                            return Err(format!("event stream failed: {err}"));
                        }
                        None => break,
                    }
                }
                _ = wait_for_shutdown(&mut shutdown_rx) => break,
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyEvent;
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn plain_mode_selection_covers_force_non_tty_and_missing_term() {
        assert!(use_plain_mode(true, true, Some("xterm-256color")));
        assert!(use_plain_mode(false, false, Some("xterm-256color")));
        assert!(use_plain_mode(false, true, None));
        assert!(use_plain_mode(false, true, Some("")));
        assert!(use_plain_mode(false, true, Some("dumb")));
        assert!(!use_plain_mode(false, true, Some("xterm-256color")));
    }

    #[test]
    fn quit_keys_and_resize_events_update_app_state() {
        let mut app = App::new(ViewState::new(), Duration::from_millis(1000));
        assert!(!app.should_quit);
        app.handle_event(Event::Resize(120, 40));
        assert_eq!(app.state.viewport, (120, 40));

        app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
        )));
        assert!(!app.should_quit);

        app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('q'),
            KeyModifiers::NONE,
        )));
        assert!(app.should_quit);

        let mut ctrl_c = App::new(ViewState::new(), Duration::from_millis(1000));
        ctrl_c.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        )));
        assert!(ctrl_c.should_quit);

        let mut esc = App::new(ViewState::new(), Duration::from_millis(1000));
        esc.handle_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(esc.should_quit);
    }

    #[test]
    fn restore_guard_runs_once_on_drop_or_explicit_restore() {
        let calls = Rc::new(Cell::new(0usize));
        {
            let mut guard = RestoreGuard::new({
                let calls = Rc::clone(&calls);
                move || calls.set(calls.get() + 1)
            });
            guard.restore();
            guard.restore();
            assert_eq!(calls.get(), 1);
        }
        assert_eq!(calls.get(), 1);

        let drop_calls = Rc::new(Cell::new(0usize));
        {
            let _guard = RestoreGuard::new({
                let drop_calls = Rc::clone(&drop_calls);
                move || drop_calls.set(drop_calls.get() + 1)
            });
        }
        assert_eq!(drop_calls.get(), 1);
    }

    #[tokio::test]
    async fn shutdown_watch_wakes_blocked_loop() {
        let (tx, mut rx) = watch::channel(false);
        let waiter = tokio::spawn(async move {
            wait_for_shutdown(&mut rx).await;
            true
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        tx.send(true).unwrap();
        let done = tokio::time::timeout(Duration::from_millis(500), waiter)
            .await
            .expect("shutdown wait completed")
            .unwrap();
        assert!(done);
    }
}
