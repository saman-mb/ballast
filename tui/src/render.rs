//! TUI frame rendering and the plain-text status dump.

use crate::chart::{
    render_candlestick_lines, render_equity_chart_lines, render_full_chart, IndicatorKind,
};
use crate::dashboard::{self, sparkline_glyphs};
use crate::health::{DecisionCoverage, DecisionInterval};
use crate::operator::{OperatorPrompt, OperatorUi};
use crate::regime::RegimeState;
use crate::state::{ActiveView, ChartTimeframe, ViewState};
use crate::theme::{ColorDepth, Theme, Tone};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use rust_decimal::Decimal;
use std::str::FromStr;

const TWO_COLUMN_MIN_WIDTH: u16 = 120;
const MAX_POSITION_ROWS: usize = 4;
const MAX_WORKING_ORDER_ROWS: usize = 3;
const MAX_FILL_ROWS: usize = 4;
const MAX_ORDER_ROWS: usize = 4;
const MAX_AUDIT_ROWS: usize = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClickAction {
    SwitchView(ActiveView),
    SelectSymbol(usize),
    SetTimeframe(ChartTimeframe),
    ToggleIndicator(IndicatorKind),
    ChartPlotArea { inner: Rect },
    SelectStrategy(usize),
    ArmAssignStrategy(&'static str),
    SelectDecision(usize),
    ArmToggleAutonomy(bool),
    ArmHalt,
    ArmClear,
    ConfirmPrompt,
    CancelPrompt,
}

#[derive(Debug, Default, Clone)]
pub struct LayoutMap {
    pub regions: Vec<(Rect, ClickAction)>,
    pub markets_area: Option<Rect>,
    pub strategy_area: Option<Rect>,
    pub news_area: Option<Rect>,
    pub decisions_area: Option<Rect>,
    pub chart_plot_area: Option<Rect>,
}

impl LayoutMap {
    pub fn push(&mut self, rect: Rect, action: ClickAction) {
        if rect.width > 0 && rect.height > 0 {
            self.regions.push((rect, action));
        }
    }

    #[must_use]
    pub fn hit_test(&self, col: u16, row: u16) -> Option<&ClickAction> {
        self.regions.iter().rev().find_map(|(r, act)| {
            if col >= r.x
                && col < r.x.saturating_add(r.width)
                && row >= r.y
                && row < r.y.saturating_add(r.height)
            {
                Some(act)
            } else {
                None
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanelTag {
    None,
    Markets,
    Candles,
    ActiveStrategies,
    AgentSummary,
    StrategyList,
    ActiveSlots,
}

struct Panel {
    title: String,
    lines: Vec<Line<'static>>,
    tag: PanelTag,
}

impl Panel {
    fn plain(title: impl Into<String>, lines: Vec<Line<'static>>) -> Self {
        Self {
            title: title.into(),
            lines,
            tag: PanelTag::None,
        }
    }

    fn desired_height(&self) -> u16 {
        u16::try_from(self.lines.len())
            .unwrap_or(u16::MAX)
            .saturating_add(2)
    }
}

/// Render the alternate-screen shell into the current frame.
pub fn render_ui(frame: &mut Frame, state: &ViewState, theme: &Theme) {
    let _ = render_ui_with_layout(frame, state, theme);
}

/// Render the alternate-screen shell and return clickable regions for mouse handling.
pub fn render_ui_with_layout(frame: &mut Frame, state: &ViewState, theme: &Theme) -> LayoutMap {
    let mut layout = LayoutMap::default();
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return layout;
    }

    // Paint the deep abyssal navy canvas across the full viewport.
    frame.render_widget(Block::default().style(theme.canvas()), area);

    let use_badge_header = area.height >= 24 && area.width >= 90;
    let header_height = if use_badge_header { 3 } else { 1 }.min(area.height);
    let remaining = area.height.saturating_sub(header_height);
    let footer_height = remaining.min(2);
    let body_height = remaining.saturating_sub(footer_height);

    render_header(
        frame,
        Rect::new(area.x, area.y, area.width, header_height),
        state,
        theme,
        &mut layout,
    );

    if body_height > 0 {
        let body = Rect::new(area.x, area.y + header_height, area.width, body_height);
        match state.active_view {
            ActiveView::FullscreenChart => {
                render_fullscreen_chart_body(frame, body, state, theme, &mut layout);
            }
            ActiveView::StrategyLibrary => {
                render_strategy_library_body(frame, body, state, theme, &mut layout);
            }
            ActiveView::AgentBrain => {
                render_agent_brain_body(frame, body, state, theme, &mut layout);
            }
            ActiveView::Dashboard => {
                if area.width >= TWO_COLUMN_MIN_WIDTH {
                    let left_width = area.width / 2;
                    let right_width = area.width - left_width;
                    let left = build_left_panels(state, theme, display_width(left_width));
                    let right = build_right_panels(state, theme, display_width(right_width));
                    render_column(
                        frame,
                        Rect::new(body.x, body.y, left_width, body.height),
                        &left,
                        theme,
                        state,
                        &mut layout,
                    );
                    render_column(
                        frame,
                        Rect::new(body.x + left_width, body.y, right_width, body.height),
                        &right,
                        theme,
                        state,
                        &mut layout,
                    );
                } else {
                    let mut panels = build_left_panels(state, theme, display_width(area.width));
                    panels.extend(build_right_panels(state, theme, display_width(area.width)));
                    render_column(frame, body, &panels, theme, state, &mut layout);
                }
            }
        }
    }

    if footer_height > 0 {
        render_footer(
            frame,
            Rect::new(
                area.x,
                area.y + area.height - footer_height,
                area.width,
                footer_height,
            ),
            &state.operator,
            state.active_view,
            theme,
            &mut layout,
        );
    }
    layout
}

fn display_width(panel_width: u16) -> usize {
    usize::from(panel_width.saturating_sub(2)).max(1)
}

fn build_left_panels(state: &ViewState, theme: &Theme, width: usize) -> Vec<Panel> {
    let market_panel = if state.telemetry.is_some() {
        markets_panel(state, theme, width)
    } else {
        regimes_panel(state, theme)
    };
    vec![
        status_panel(state, theme, width),
        kill_switch_panel(state, theme, width),
        market_panel,
        accounts_panel(state, theme, width),
        active_strategies_panel(state, theme, width),
    ]
}

fn build_right_panels(state: &ViewState, theme: &Theme, width: usize) -> Vec<Panel> {
    let mut panels = Vec::new();
    if state.telemetry.is_some() {
        panels.push(chart_panel(state, theme, width));
        panels.push(agent_summary_panel(state, theme, width));
    }
    panels.push(positions_panel(state, theme, width));
    panels.push(working_orders_panel(state, theme, width));
    panels.push(fills_panel(state, theme, width));
    panels.push(recent_orders_panel(state, theme, width));
    panels.push(audit_panel(state, theme, width));
    panels
}

/// 6x11 pixel-art Ballast emblem echoing `docs/assets/readme-header.jpg`:
/// compass star, brass ship hull, weighted ballast keel, and slate waves.
const BALLAST_EMBLEM_PIXELS: [&str; 6] = [
    "....S......",
    "...SBS.....",
    ".BBBBBBBB..",
    "..HHHHHHH..",
    "WWWWKKWWWWW",
    "wwwwKKwwwww",
];

fn pixel_badge_lines(theme: &Theme) -> Vec<Line<'static>> {
    let mut out = Vec::with_capacity(3);
    for [top, bot] in BALLAST_EMBLEM_PIXELS.as_chunks::<2>().0 {
        let mut spans = Vec::with_capacity(top.len());
        for (t, b) in top.chars().zip(bot.chars()) {
            if theme.depth() == ColorDepth::Mono {
                let ch = match (t != '.', b != '.') {
                    (true, true) => '█',
                    (true, false) => '▀',
                    (false, true) => '▄',
                    (false, false) => ' ',
                };
                spans.push(Span::raw(ch.to_string()));
            } else {
                spans.push(Span::styled(
                    "▀",
                    Style::default()
                        .fg(theme.pixel_color(t))
                        .bg(theme.pixel_color(b)),
                ));
            }
        }
        out.push(Line::from(spans));
    }
    out
}

// Keep IDs and timestamps complete, especially on narrow terminals.
fn append_detail(line: &mut Line<'static>, text: String, width: usize, theme: &Theme) {
    let span = Span::styled(text, theme.style(Tone::Muted));
    if line.width() + span.width() <= width {
        line.push_span(span);
    }
}

fn render_header(
    frame: &mut Frame,
    area: Rect,
    state: &ViewState,
    theme: &Theme,
    layout: &mut LayoutMap,
) {
    let scope = state
        .selected_account
        .clone()
        .unwrap_or_else(|| "controls".to_owned());
    let ks_label = state.kill_switch_label();
    let ks_tone = kill_switch_tone(state);
    if area.height < 3 || area.width < 90 {
        let mut header = Line::from(vec![
            Span::styled(format!("Kill switch: {ks_label}"), theme.bold(ks_tone)),
            Span::styled("  ballast", theme.bold(Tone::Accent)),
            Span::styled("  paper", theme.style(Tone::Text)),
        ]);
        let width = usize::from(area.width);
        append_detail(&mut header, format!("  account: {scope}"), width, theme);
        if let Some(t) = &state.telemetry {
            append_detail(
                &mut header,
                format!("  {}  {} pairs in scope", t.venue, t.markets.len()),
                width,
                theme,
            );
        }
        frame.render_widget(Paragraph::new(header), area);
        return;
    }

    let badge = pixel_badge_lines(theme);
    let badge_width = 11u16;
    let gap = 2u16;
    let text_x = area.x.saturating_add(badge_width + gap);
    let text_w = area.width.saturating_sub(badge_width + gap);

    frame.render_widget(
        Paragraph::new(badge),
        Rect::new(area.x, area.y, badge_width, 3),
    );

    let mut row0 = vec![
        Span::styled("ballast", theme.bold(Tone::Text)),
        Span::styled("  paper operator shell", theme.style(Tone::Muted)),
    ];
    if let Some(t) = &state.telemetry {
        row0.push(Span::raw("  "));
        row0.push(Span::styled(
            format!(" {}  {} pairs in scope ", t.venue, t.markets.len()),
            theme.pill(Tone::Accent),
        ));
    }

    // Clickable navigation tabs on row 0 (right side).
    let tabs = [
        (" 1 Dashboard ", ActiveView::Dashboard),
        (" 2 Chart ", ActiveView::FullscreenChart),
        (" 3 Strategies ", ActiveView::StrategyLibrary),
        (" 4 Agent ", ActiveView::AgentBrain),
    ];
    let used_row0: usize = row0.iter().map(|s| s.content.chars().count()).sum();
    let tabs_len: usize = tabs.iter().map(|(l, _)| l.chars().count() + 1).sum();
    if usize::from(text_w) >= used_row0 + tabs_len + 2 {
        let spacer = usize::from(text_w) - used_row0 - tabs_len;
        row0.push(Span::raw(" ".repeat(spacer)));
        let mut cur_x = text_x.saturating_add(u16::try_from(used_row0 + spacer).unwrap_or(0));
        for (label, view) in tabs {
            let w = u16::try_from(label.chars().count()).unwrap_or(0);
            let style = if state.active_view == view {
                theme.pill(Tone::Accent)
            } else {
                theme.style(Tone::Muted)
            };
            row0.push(Span::styled(label, style));
            row0.push(Span::raw(" "));
            layout.push(
                Rect::new(cur_x, area.y, w, 1),
                ClickAction::SwitchView(view),
            );
            cur_x = cur_x.saturating_add(w + 1);
        }
    }

    let feed_tone = match state.feed {
        crate::state::FeedState::Fresh => Tone::Ok,
        crate::state::FeedState::Stale(_) => Tone::Danger,
        crate::state::FeedState::Unknown(_) => Tone::Warn,
    };
    let mut row1 = vec![
        Span::styled(format!("account: {scope}"), theme.style(Tone::Muted)),
        Span::raw("  "),
        Span::styled(
            format!(" Feed: {} ", state.feed.label()),
            theme.pill(feed_tone),
        ),
        Span::raw(" "),
        Span::styled(format!(" Kill switch: {ks_label} "), theme.pill(ks_tone)),
    ];
    if let Some(brain) = state.agent_brain() {
        row1.push(Span::raw(" "));
        let (lbl, tone) = if brain.auto_steer_enabled {
            (" Agent: SHADOWS ", Tone::Ok)
        } else {
            (" Agent: ADVISORY ", Tone::Warn)
        };
        let used: usize = row1.iter().map(|s| s.content.chars().count()).sum();
        let pill_w = u16::try_from(lbl.chars().count()).unwrap_or(0);
        let pill_x = text_x.saturating_add(u16::try_from(used).unwrap_or(0));
        row1.push(Span::styled(lbl, theme.pill(tone)));
        layout.push(
            Rect::new(pill_x, area.y + 1, pill_w, 1),
            ClickAction::SwitchView(ActiveView::AgentBrain),
        );
    }

    let rule = "─".repeat(usize::from(text_w));
    let header_lines = vec![
        Line::from(row0),
        Line::from(row1),
        Line::from(Span::styled(rule, theme.border_style())),
    ];
    frame.render_widget(
        Paragraph::new(header_lines),
        Rect::new(text_x, area.y, text_w, 3),
    );
}

fn render_column(
    frame: &mut Frame,
    area: Rect,
    panels: &[Panel],
    theme: &Theme,
    state: &ViewState,
    layout: &mut LayoutMap,
) {
    let mut y = area.y;
    let bottom = area.y.saturating_add(area.height);
    for panel in panels {
        if y >= bottom || area.width < 2 {
            break;
        }
        let remaining = bottom - y;
        if remaining < 3 {
            break;
        }
        let height = panel.desired_height().min(remaining);
        let rect = Rect::new(area.x, y, area.width, height);
        frame.render_widget(
            Paragraph::new(panel.lines.clone()).block(panel_block(&panel.title, theme)),
            rect,
        );
        match panel.tag {
            PanelTag::Markets => {
                layout.markets_area = Some(rect);
                let count = state.telemetry.as_ref().map_or(0, |t| t.markets.len());
                for idx in 0..count {
                    let row_y = rect.y + 2 + u16::try_from(idx).unwrap_or(u16::MAX);
                    if row_y < rect.y + height.saturating_sub(1) {
                        layout.push(
                            Rect::new(rect.x + 1, row_y, rect.width.saturating_sub(2), 1),
                            ClickAction::SelectSymbol(idx),
                        );
                    }
                }
            }
            PanelTag::Candles => {
                layout.push(
                    Rect::new(rect.x + 1, rect.y, rect.width.saturating_sub(2), 1),
                    ClickAction::SwitchView(ActiveView::FullscreenChart),
                );
            }
            PanelTag::ActiveStrategies => {
                layout.push(rect, ClickAction::SwitchView(ActiveView::StrategyLibrary));
            }
            PanelTag::AgentSummary => {
                layout.push(rect, ClickAction::SwitchView(ActiveView::AgentBrain));
            }
            PanelTag::StrategyList => {
                layout.strategy_area = Some(rect);
                let count = state.strategy_library().len();
                for idx in 0..count {
                    let row_y = rect.y + 1 + u16::try_from(idx).unwrap_or(u16::MAX);
                    if row_y < rect.y + height.saturating_sub(1) {
                        layout.push(
                            Rect::new(rect.x + 1, row_y, rect.width.saturating_sub(2), 1),
                            ClickAction::SelectStrategy(idx),
                        );
                    }
                }
            }
            PanelTag::ActiveSlots => {
                let r1 = rect.y + 1;
                let r2 = rect.y + 2;
                if r1 < rect.y + height.saturating_sub(1) {
                    layout.push(
                        Rect::new(rect.x + 1, r1, rect.width.saturating_sub(2), 1),
                        ClickAction::ArmAssignStrategy("strategy_a"),
                    );
                }
                if r2 < rect.y + height.saturating_sub(1) {
                    layout.push(
                        Rect::new(rect.x + 1, r2, rect.width.saturating_sub(2), 1),
                        ClickAction::ArmAssignStrategy("strategy_b"),
                    );
                }
            }
            PanelTag::None => {}
        }
        y = y.saturating_add(height);
    }
}

fn panel_block<'a>(title: &'a str, theme: &Theme) -> Block<'a> {
    Block::default()
        .title(Line::from(Span::styled(
            format!(" {title} "),
            theme.bold(Tone::Accent),
        )))
        .borders(Borders::ALL)
        .border_style(theme.border_style())
}

fn render_footer(
    frame: &mut Frame,
    area: Rect,
    operator: &OperatorUi,
    active_view: ActiveView,
    theme: &Theme,
    layout: &mut LayoutMap,
) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(err) = &operator.error {
        lines.push(Line::from(Span::styled(
            format!("Error: {err}"),
            theme.bold(Tone::Danger),
        )));
    }
    match &operator.prompt {
        OperatorPrompt::Idle => {}
        OperatorPrompt::ConfirmHalt { reason } => lines.push(Line::from(vec![
            Span::styled("Confirm HALT kill switch? ", theme.bold(Tone::Danger)),
            Span::styled(
                format!("y=confirm  n/Esc=cancel  reason=\"{reason}\""),
                theme.style(Tone::Text),
            ),
        ])),
        OperatorPrompt::ClearReason { input } => lines.push(Line::from(vec![
            Span::styled("Clear kill switch reason: ", theme.bold(Tone::Warn)),
            Span::styled(format!("{input}_"), theme.style(Tone::Text)),
            Span::styled("  (Enter=continue  Esc=cancel)", theme.style(Tone::Muted)),
        ])),
        OperatorPrompt::ConfirmClear { reason } => lines.push(Line::from(vec![
            Span::styled("Confirm CLEAR kill switch? ", theme.bold(Tone::Warn)),
            Span::styled(
                format!("y=confirm  n/Esc=cancel  reason=\"{reason}\""),
                theme.style(Tone::Text),
            ),
        ])),
        OperatorPrompt::ConfirmSetStrategy {
            account,
            strategy_name,
            ..
        } => {
            let slot = if account == "strategy_a" {
                "Slot A (strategy_a)"
            } else {
                "Slot B (strategy_b)"
            };
            lines.push(Line::from(vec![
                Span::styled(
                    format!("Assign {strategy_name} to {slot}? "),
                    theme.bold(Tone::Warn),
                ),
                Span::styled(
                    "y=confirm  n/Esc=cancel".to_owned(),
                    theme.style(Tone::Text),
                ),
            ]));
        }
        OperatorPrompt::ConfirmSetAutonomy { enabled } => {
            let msg = if *enabled {
                "Enable shadow experiments? "
            } else {
                "Pause shadow experiments? "
            };
            lines.push(Line::from(vec![
                Span::styled(msg, theme.bold(Tone::Warn)),
                Span::styled("y=confirm  n/Esc=cancel", theme.style(Tone::Text)),
            ]));
        }
    }
    if operator.is_prompting() {
        let prompt_y = area.y + u16::from(operator.error.is_some());
        if prompt_y < area.y + area.height {
            layout.push(
                Rect::new(area.x, prompt_y, area.width / 2, 1),
                ClickAction::ConfirmPrompt,
            );
            layout.push(
                Rect::new(
                    area.x + area.width / 2,
                    prompt_y,
                    area.width - area.width / 2,
                    1,
                ),
                ClickAction::CancelPrompt,
            );
        }
    }
    if let Some(status) = &operator.status {
        lines.push(Line::from(Span::styled(
            format!("Operator: {status}"),
            theme.style(Tone::Ok),
        )));
    }
    if lines.is_empty() || !operator.is_prompting() {
        let hint = match active_view {
            ActiveView::Dashboard => {
                "Click or Up/Down pair | f full chart | t tf | s strategies | g agent | h halt | c clear | q quit"
            }
            ActiveView::FullscreenChart => {
                "Click/1-7 overlays | t tf | Up/Down pair | [/] cursor | +/- zoom | f/Esc back | q quit"
            }
            ActiveView::StrategyLibrary => {
                "Click or Up/Down browse | a assign Slot A | b assign Slot B | s/Esc back | h halt | q quit"
            }
            ActiveView::AgentBrain => {
                "Click/Up/Down decisions | n/p news | e toggle shadows | g/Esc back | h halt | q quit"
            }
        };
        lines.push(Line::from(Span::styled(hint, theme.style(Tone::Muted))));
    }
    lines.truncate(usize::from(area.height));
    frame.render_widget(Paragraph::new(lines), area);
}

fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;
    for word in text.split_whitespace() {
        let word_len = word.chars().count();
        if word_len > width {
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
            let mut chunk = String::new();
            for ch in word.chars() {
                if chunk.chars().count() == width {
                    out.push(std::mem::take(&mut chunk));
                }
                chunk.push(ch);
            }
            current_len = chunk.chars().count();
            current = chunk;
            continue;
        }
        if current.is_empty() {
            current.push_str(word);
            current_len = word_len;
        } else if current_len + 1 + word_len <= width {
            current.push(' ');
            current.push_str(word);
            current_len += 1 + word_len;
        } else {
            out.push(std::mem::take(&mut current));
            current.push_str(word);
            current_len = word_len;
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn push_wrapped(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    width: usize,
    tone: Tone,
    theme: &Theme,
) {
    for chunk in wrap_text(text, width) {
        lines.push(Line::from(Span::styled(chunk, theme.style(tone))));
    }
}

// Only single, printable tokens belong in the terminal and key=value dump.
fn decision_token(value: Option<&str>) -> &str {
    value
        .filter(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.:/+".contains(&b))
        })
        .unwrap_or("unknown")
}

// One engine result per applicable control. Preserve the individual tokens.
fn decision_outcomes(value: Option<&str>, separator: &str) -> String {
    value
        .unwrap_or_default()
        .split(", ")
        .map(|v| decision_token(Some(v)))
        .collect::<Vec<_>>()
        .join(separator)
}

fn decision_state(row: &DecisionInterval) -> &str {
    match row.state.as_str() {
        "evaluated" if decision_token(row.evaluated_close_utc.as_deref()) != "unknown" => {
            "evaluated"
        }
        "awaiting_history" | "overdue" | "history_only" | "stale_quote" | "journal_fault" => {
            &row.state
        }
        _ => "unknown",
    }
}

fn decision_coverage(rows: &[DecisionInterval]) -> String {
    if rows.is_empty() {
        return "unknown".to_owned();
    }
    let evaluated = rows
        .iter()
        .filter(|r| decision_state(r) == "evaluated")
        .count();
    format!("{evaluated}/{}", rows.len())
}

fn decision_lines(
    lines: &mut Vec<Line<'static>>,
    decisions: &DecisionCoverage,
    width: usize,
    theme: &Theme,
) {
    let rows = &decisions.decision_intervals;
    let fault =
        decisions.journal_fault == Some(true) || rows.iter().any(|r| r.state == "journal_fault");
    let (summary, tone) = if fault {
        ("JOURNAL FAULT".to_owned(), Tone::Danger)
    } else if rows.is_empty() {
        ("unknown".to_owned(), Tone::Muted)
    } else {
        (format!("{} evaluated", decision_coverage(rows)), Tone::Text)
    };
    let session = decision_token(decisions.session_id.as_deref());
    let mut heading = Line::from(Span::styled(
        format!("Strategy: {summary}"),
        theme.bold(tone),
    ));
    if session != "unknown" {
        append_detail(&mut heading, format!("  Session: {session}"), width, theme);
    }
    if fault {
        // Keep this visible ahead of any long, wrapped health detail.
        lines.insert(0, heading);
        return;
    }
    lines.push(heading);

    // Show one gap and one evaluation. The plain dump lists every interval.
    let gap = rows
        .iter()
        .filter(|r| decision_state(r) != "evaluated")
        .min_by_key(|r| r.history_close_utc.as_deref());
    let latest = rows
        .iter()
        .filter(|r| decision_state(r) == "evaluated")
        .max_by_key(|r| r.evaluated_close_utc.as_deref());
    for row in [gap, latest].into_iter().flatten() {
        let symbol = decision_token(Some(&row.symbol));
        let interval = match row.interval_seconds {
            3600 => "1h".to_owned(),
            300 => "5m".to_owned(),
            seconds => format!("{seconds}s"),
        };
        let status = decision_state(row);
        let (label, close, tone) = if status == "evaluated" {
            (
                decision_outcomes(row.last_outcome.as_deref().or(Some(status)), ", "),
                &row.evaluated_close_utc,
                Tone::Text,
            )
        } else {
            (status.to_owned(), &row.history_close_utc, Tone::Warn)
        };
        let mut line = Line::from(Span::styled(
            format!("{symbol} {interval} {}", label.replace('_', " ")),
            theme.style(tone),
        ));
        let close = decision_token(close.as_deref());
        append_detail(&mut line, format!("  close {close}"), width, theme);
        append_detail(
            &mut line,
            format!("  {} bars", row.history_bars),
            width,
            theme,
        );
        lines.push(line);
    }
}

fn status_panel(state: &ViewState, theme: &Theme, width: usize) -> Panel {
    let mut lines = Vec::new();
    let health = match &state.health_reason {
        Some(reason) => format!("Health: {} ({reason})", state.health_status),
        None => format!("Health: {}", state.health_status),
    };
    push_wrapped(
        &mut lines,
        &format!("Mode: {}  {health}", state.mode),
        width,
        Tone::Text,
        theme,
    );
    let feed = match state.feed.detail() {
        Some(detail) => format!("Feed: {} ({detail})", state.feed.label()),
        None => format!("Feed: {}", state.feed.label()),
    };
    let latency = match state.feed_latency_ms {
        Some(ms) => format!("Feed latency: {ms} ms"),
        None => "Feed latency: n/a".to_owned(),
    };
    push_wrapped(
        &mut lines,
        &format!("{feed}  {latency}"),
        width,
        Tone::Text,
        theme,
    );
    push_wrapped(
        &mut lines,
        &format!(
            "Open paper orders: {}  Stuck orders: {}  Fills: {}",
            state.open_orders,
            state.stuck_orders,
            state.fills_in_scope_count()
        ),
        width,
        Tone::Text,
        theme,
    );
    decision_lines(&mut lines, &state.decisions, width, theme);
    Panel {
        title: "status".to_owned(),
        lines,
        tag: PanelTag::None,
    }
}

fn kill_switch_tone(state: &ViewState) -> Tone {
    match state.observed_kill_switch() {
        Some(false) if state.health_ledger_mismatch.is_none() => Tone::Ok,
        None => Tone::Warn,
        _ => Tone::Danger,
    }
}

fn kill_switch_panel(state: &ViewState, theme: &Theme, width: usize) -> Panel {
    let mut lines = vec![Line::from(vec![
        Span::styled("Kill switch: ", theme.style(Tone::Muted)),
        Span::styled(
            state.kill_switch_label().to_owned(),
            theme.bold(kill_switch_tone(state)),
        ),
    ])];
    let chunks = wrap_text(&state.kill_switch_reason, width.saturating_sub(8));
    for (index, chunk) in chunks.into_iter().enumerate() {
        if index == 0 {
            lines.push(Line::from(vec![
                Span::styled("Reason: ", theme.style(Tone::Muted)),
                Span::styled(chunk, theme.style(Tone::Text)),
            ]));
        } else {
            lines.push(Line::from(Span::styled(
                format!("        {chunk}"),
                theme.style(Tone::Text),
            )));
        }
    }
    Panel {
        title: "kill switch".to_owned(),
        lines,
        tag: PanelTag::None,
    }
}

fn accounts_panel(state: &ViewState, theme: &Theme, width: usize) -> Panel {
    let mut lines: Vec<Line<'static>> = Vec::new();
    match dashboard::summarize(state) {
        Ok(summary) => {
            push_wrapped(
                &mut lines,
                &format!(
                    "Daily net PnL (GBP): {}  Cumulative net PnL (GBP): {}",
                    summary.daily_net_pnl_gbp, summary.cumulative_net_pnl_gbp
                ),
                width,
                Tone::Text,
                theme,
            );
            push_wrapped(
                &mut lines,
                &format!(
                    "Equity (GBP): {}  Cash (GBP): {}  Exposure (GBP): {}",
                    summary.equity_gbp.as_deref().unwrap_or("n/a"),
                    summary.cash_gbp,
                    summary.exposure_gbp.as_deref().unwrap_or("n/a")
                ),
                width,
                Tone::Text,
                theme,
            );
        }
        Err(err) => lines.push(Line::from(Span::styled(
            format!("PnL error: {err}"),
            theme.style(Tone::Danger),
        ))),
    }
    match dashboard::equity_curve(state) {
        Ok(curve) if curve.points_gbp.is_empty() => lines.push(Line::from(vec![
            Span::styled("Equity curve: ", theme.style(Tone::Muted)),
            Span::styled("none", theme.style(Tone::Text)),
        ])),
        Ok(curve) => {
            lines.push(Line::from(vec![
                Span::styled("Equity curve: ", theme.style(Tone::Muted)),
                Span::styled(curve.glyphs.clone(), theme.bold(Tone::Accent)),
                Span::styled(
                    format!(
                        " min={} max={} (GBP)",
                        curve.min_gbp.unwrap_or_else(|| "n/a".to_owned()),
                        curve.max_gbp.unwrap_or_else(|| "n/a".to_owned())
                    ),
                    theme.style(Tone::Text),
                ),
            ]));
            let dec_points: Vec<Decimal> = curve
                .points_gbp
                .iter()
                .filter_map(|p| Decimal::from_str(p.trim()).ok())
                .collect();
            if dec_points.len() >= 2 && state.telemetry.is_some() {
                lines.extend(render_equity_chart_lines(&dec_points, width, 3, theme));
            }
        }
        Err(err) => lines.push(Line::from(Span::styled(
            format!("Equity curve error: {err}"),
            theme.style(Tone::Danger),
        ))),
    }

    let accounts = state.accounts_in_scope();
    if accounts.is_empty() {
        lines.push(Line::from(Span::styled(
            "Accounts: none",
            theme.style(Tone::Muted),
        )));
    } else {
        for account in accounts {
            push_wrapped(
                &mut lines,
                &format!(
                    "Account: {}  strategy_id={}  cash_gbp={}  starting_equity_gbp={}",
                    account.account_id,
                    account.strategy_id,
                    account.cash_gbp,
                    account.starting_equity_gbp
                ),
                width,
                Tone::Text,
                theme,
            );
        }
    }
    if let Some(err) = &state.ledger_error {
        push_wrapped(
            &mut lines,
            &format!("Ledger error: {err}"),
            width,
            Tone::Danger,
            theme,
        );
    }
    if let Some(mismatch) = &state.health_ledger_mismatch {
        push_wrapped(
            &mut lines,
            &format!("Warning: {mismatch}"),
            width,
            Tone::Warn,
            theme,
        );
    }
    Panel {
        title: "accounts & pnl".to_owned(),
        lines,
        tag: PanelTag::None,
    }
}

fn active_strategies_panel(state: &ViewState, theme: &Theme, width: usize) -> Panel {
    let active = state.active_strategies();
    let mut lines = Vec::new();
    for s in active {
        let slot = if s.account_id == "strategy_a" {
            "A"
        } else if s.account_id == "strategy_b" {
            "B"
        } else {
            "?"
        };
        let regime_tone = if s.regime_requirement.contains("None") {
            Tone::Muted
        } else if s.regime_requirement.contains("Trend") {
            Tone::Ok
        } else {
            Tone::Warn
        };
        lines.push(Line::from(vec![
            Span::styled(format!("[{slot}] "), theme.bold(Tone::Accent)),
            Span::styled(format!("{}  ", s.name), theme.bold(Tone::Text)),
            Span::styled(
                format!("({} · {})", s.timeframe, s.regime_requirement),
                theme.style(regime_tone),
            ),
        ]));
        if !s.tagline.is_empty() {
            push_wrapped(
                &mut lines,
                &format!("    {}", s.tagline),
                width,
                Tone::Muted,
                theme,
            );
        }
    }
    Panel {
        title: "active strategies  [s: library]".to_owned(),
        lines,
        tag: PanelTag::ActiveStrategies,
    }
}

fn agent_summary_panel(state: &ViewState, theme: &Theme, width: usize) -> Panel {
    let mut lines = Vec::new();
    if let Some(brain) = state.agent_brain() {
        let (mode_lbl, mode_tone) = if brain.auto_steer_enabled {
            ("SHADOWS", Tone::Ok)
        } else {
            ("ADVISORY", Tone::Warn)
        };
        let fng = brain.fear_greed.as_ref().map_or_else(
            || "F&G -".to_owned(),
            |f| format!("F&G {}/100 ({})", f.value, f.classification),
        );
        lines.push(Line::from(vec![
            Span::styled(format!(" {mode_lbl} "), theme.pill(mode_tone)),
            Span::raw("  "),
            Span::styled(
                format!("News: {}  ", brain.news_bias),
                theme.bold(Tone::Text),
            ),
            Span::styled(fng, theme.style(Tone::Muted)),
        ]));
        if let Some(dec) = &brain.latest_decision {
            push_wrapped(&mut lines, &dec.summary, width, Tone::Text, theme);
            push_wrapped(
                &mut lines,
                &format!(
                    "Action: {}  ({} headlines)",
                    dec.action_taken,
                    brain.headlines.len()
                ),
                width,
                Tone::Muted,
                theme,
            );
        }
    } else {
        lines.push(Line::from(Span::styled(
            "Agent Brain initializing...",
            theme.style(Tone::Muted),
        )));
    }
    Panel {
        title: "agent brain  [g: view news & reasoning]".to_owned(),
        lines,
        tag: PanelTag::AgentSummary,
    }
}

fn render_fullscreen_chart_body(
    frame: &mut Frame,
    body: Rect,
    state: &ViewState,
    theme: &Theme,
    layout: &mut LayoutMap,
) {
    if body.height < 10 || body.width < 30 {
        return;
    }

    let mut row0_spans = Vec::new();
    let mut cur_x = body.x;
    if let Some(t) = &state.telemetry {
        for (idx, m) in t.markets.iter().enumerate() {
            let lbl = format!(" {} ", m.symbol);
            let w = u16::try_from(lbl.chars().count()).unwrap_or(0);
            let style = if idx == state.selected_symbol_idx {
                theme.pill(Tone::Accent)
            } else {
                theme.style(Tone::Muted)
            };
            row0_spans.push(Span::styled(lbl, style));
            row0_spans.push(Span::raw(" "));
            layout.push(
                Rect::new(cur_x, body.y, w, 1),
                ClickAction::SelectSymbol(idx),
            );
            cur_x = cur_x.saturating_add(w + 1);
        }
    }
    row0_spans.push(Span::styled("│ ", theme.border_style()));
    cur_x = cur_x.saturating_add(2);

    for tf in ChartTimeframe::all() {
        let lbl = format!(" {} ", tf.label());
        let w = u16::try_from(lbl.chars().count()).unwrap_or(0);
        let style = if state.chart_timeframe == tf {
            theme.pill(Tone::Ok)
        } else {
            theme.style(Tone::Muted)
        };
        row0_spans.push(Span::styled(lbl, style));
        row0_spans.push(Span::raw(" "));
        layout.push(
            Rect::new(cur_x, body.y, w, 1),
            ClickAction::SetTimeframe(tf),
        );
        cur_x = cur_x.saturating_add(w + 1);
    }

    let back_lbl = " [Back] ";
    let back_w = u16::try_from(back_lbl.chars().count()).unwrap_or(0);
    if body.width > cur_x.saturating_sub(body.x) + back_w + 1 {
        row0_spans.push(Span::styled(back_lbl, theme.bold(Tone::Accent)));
        layout.push(
            Rect::new(cur_x, body.y, back_w, 1),
            ClickAction::SwitchView(ActiveView::Dashboard),
        );
    }

    let ind = state.chart_indicators;
    let chips = [
        (" 1 EMA ", ind.ema_9_21, IndicatorKind::Ema),
        (" 2 SMA ", ind.sma_20, IndicatorKind::Sma),
        (" 3 BB ", ind.bollinger, IndicatorKind::Bollinger),
        (" 4 DC ", ind.donchian, IndicatorKind::Donchian),
        (" 5 VOL ", ind.volume, IndicatorKind::Volume),
        (" 6 RSI ", ind.rsi, IndicatorKind::Rsi),
        (" 7 MACD ", ind.macd, IndicatorKind::Macd),
    ];
    let mut row1_spans = Vec::new();
    let mut cx1 = body.x;
    for (lbl, enabled, kind) in chips {
        let w = u16::try_from(lbl.chars().count()).unwrap_or(0);
        let style = if enabled {
            theme.pill(Tone::Accent)
        } else {
            theme.style(Tone::Muted)
        };
        row1_spans.push(Span::styled(lbl, style));
        row1_spans.push(Span::raw(" "));
        layout.push(
            Rect::new(cx1, body.y + 1, w, 1),
            ClickAction::ToggleIndicator(kind),
        );
        cx1 = cx1.saturating_add(w + 1);
    }
    row1_spans.push(Span::styled(
        format!("  zoom: {} bars", state.chart_zoom_bars),
        theme.style(Tone::Muted),
    ));

    frame.render_widget(
        Paragraph::new(vec![Line::from(row0_spans), Line::from(row1_spans)]),
        Rect::new(body.x, body.y, body.width, 2),
    );

    let chart_rect = Rect::new(
        body.x,
        body.y + 2,
        body.width,
        body.height.saturating_sub(2),
    );
    let inner_w = display_width(chart_rect.width);
    let inner_h = usize::from(chart_rect.height.saturating_sub(4)).max(8);
    let candles = state.active_candles();
    let rendered = render_full_chart(
        &candles,
        inner_w,
        inner_h,
        state.chart_indicators,
        state.chart_zoom_bars,
        state.chart_cursor_col,
        theme,
    );

    let mut panel_lines = Vec::with_capacity(rendered.lines.len() + 2);
    panel_lines.push(Line::from(Span::styled(
        rendered.inspected_summary,
        theme.bold(Tone::Text),
    )));
    if !rendered.indicator_readout.is_empty() {
        panel_lines.push(Line::from(Span::styled(
            rendered.indicator_readout,
            theme.style(Tone::Accent),
        )));
    }
    panel_lines.extend(rendered.lines);

    let sym = state
        .selected_market()
        .map_or("Market", |m| m.symbol.as_str());
    let title = format!(
        "{sym} {} ({} bars)  —  click/hover crosshair, scroll zoom",
        state.chart_timeframe.label(),
        candles.len()
    );
    frame.render_widget(
        Paragraph::new(panel_lines).block(panel_block(&title, theme)),
        chart_rect,
    );
    let plot_inner = Rect::new(
        chart_rect.x + 1,
        chart_rect.y + 3,
        chart_rect.width.saturating_sub(2),
        chart_rect.height.saturating_sub(4),
    );
    layout.chart_plot_area = Some(plot_inner);
    layout.push(plot_inner, ClickAction::ChartPlotArea { inner: plot_inner });
}

fn render_agent_brain_body(
    frame: &mut Frame,
    body: Rect,
    state: &ViewState,
    theme: &Theme,
    layout: &mut LayoutMap,
) {
    if body.height < 8 || body.width < 30 {
        return;
    }

    let brain = state.agent_brain();
    let auto_enabled = brain.is_some_and(|b| b.auto_steer_enabled);
    let (mode_lbl, mode_tone) = if auto_enabled {
        (" PAPER SHADOWS ON ", Tone::Ok)
    } else {
        (" PAPER SHADOWS OFF ", Tone::Warn)
    };
    let toggle_lbl = if auto_enabled {
        " [Pause shadows] "
    } else {
        " [Enable shadows] "
    };
    let toggle_w = u16::try_from(toggle_lbl.chars().count()).unwrap_or(0);
    let mut bar_spans = vec![
        Span::styled(mode_lbl, theme.pill(mode_tone)),
        Span::raw("  "),
    ];
    let toggle_x = body.x + u16::try_from(mode_lbl.chars().count() + 2).unwrap_or(0);
    bar_spans.push(Span::styled(toggle_lbl, theme.bold(Tone::Accent)));
    layout.push(
        Rect::new(toggle_x, body.y, toggle_w, 1),
        ClickAction::ArmToggleAutonomy(!auto_enabled),
    );
    if let Some(b) = brain {
        if let Some(fg) = &b.fear_greed {
            bar_spans.push(Span::raw("  "));
            let fg_tone = if fg.value <= 25 {
                Tone::Danger
            } else if fg.value >= 65 {
                Tone::Ok
            } else {
                Tone::Warn
            };
            bar_spans.push(Span::styled(
                format!(" Fear & Greed: {}/100 ({}) ", fg.value, fg.classification),
                theme.pill(fg_tone),
            ));
        }
        bar_spans.push(Span::styled(
            format!("  News Bias: {}  |  {}", b.news_bias, b.analyst_mode),
            theme.style(Tone::Muted),
        ));
    }
    frame.render_widget(
        Paragraph::new(Line::from(bar_spans)),
        Rect::new(body.x, body.y, body.width, 1),
    );

    let main_rect = Rect::new(
        body.x,
        body.y + 1,
        body.width,
        body.height.saturating_sub(1),
    );
    let left_w = if main_rect.width >= TWO_COLUMN_MIN_WIDTH {
        main_rect.width * 2 / 5
    } else {
        main_rect.width
    };
    let right_w = main_rect.width.saturating_sub(left_w);

    let news_rect = if main_rect.width >= TWO_COLUMN_MIN_WIDTH {
        Rect::new(main_rect.x, main_rect.y, left_w, main_rect.height)
    } else {
        Rect::new(
            main_rect.x,
            main_rect.y,
            main_rect.width,
            main_rect.height / 2,
        )
    };
    let mut news_lines = Vec::new();
    if let Some(b) = brain {
        if b.headlines.is_empty() {
            news_lines.push(Line::from(Span::styled(
                "Fetching CoinDesk & Cointelegraph RSS headlines...",
                theme.style(Tone::Muted),
            )));
        } else {
            let nw = display_width(news_rect.width);
            for h in b.headlines.iter().skip(state.news_scroll) {
                let s_tone = match h.sentiment.as_str() {
                    "bullish" => Tone::Ok,
                    "bearish" => Tone::Danger,
                    _ => Tone::Muted,
                };
                let syms = h.symbols.join(",");
                news_lines.push(Line::from(vec![
                    Span::styled(format!("[{}] ", h.sentiment), theme.bold(s_tone)),
                    Span::styled(format!("{} ", h.source), theme.bold(Tone::Accent)),
                    Span::styled(format!("({syms})"), theme.style(Tone::Muted)),
                ]));
                push_wrapped(&mut news_lines, &h.title, nw, Tone::Text, theme);
            }
        }
    } else {
        news_lines.push(Line::from(Span::styled(
            "Waiting for Agent Brain telemetry...",
            theme.style(Tone::Muted),
        )));
    }
    frame.render_widget(
        Paragraph::new(news_lines).block(panel_block("live market news & intel", theme)),
        news_rect,
    );
    layout.news_area = Some(news_rect);

    let right_rect = if main_rect.width >= TWO_COLUMN_MIN_WIDTH {
        Rect::new(main_rect.x + left_w, main_rect.y, right_w, main_rect.height)
    } else {
        Rect::new(
            main_rect.x,
            main_rect.y + news_rect.height,
            main_rect.width,
            main_rect.height.saturating_sub(news_rect.height),
        )
    };
    let rw = display_width(right_rect.width);
    let hist_h = right_rect.height.clamp(5, 10);
    let detail_h = right_rect.height.saturating_sub(hist_h);
    let detail_rect = Rect::new(right_rect.x, right_rect.y, right_rect.width, detail_h);
    let hist_rect = Rect::new(
        right_rect.x,
        right_rect.y + detail_h,
        right_rect.width,
        hist_h,
    );

    let mut dec_lines = Vec::new();
    if let Some(local) = brain.and_then(|b| b.local_model.as_ref()) {
        let latency = local
            .latency_ms
            .map_or(String::new(), |n| format!(" · {n} ms"));
        let error = local
            .error
            .as_ref()
            .map_or(String::new(), |e| format!(" · {e}"));
        let name = local.model.as_deref().unwrap_or("Local classifier");
        let line = format!(
            "Current model · {name} · {} · {}{latency}{error}",
            local.mode, local.action
        );
        push_wrapped(&mut dec_lines, &line, rw, Tone::Muted, theme);
    }
    let selected_dec = brain.and_then(|b| {
        b.recent_decisions
            .get(state.selected_decision_idx)
            .or(b.latest_decision.as_ref())
    });
    if let Some(dec) = selected_dec {
        dec_lines.push(Line::from(vec![
            Span::styled("Thesis: ", theme.bold(Tone::Accent)),
            Span::styled(dec.market_bias.clone(), theme.bold(Tone::Text)),
            Span::styled(
                format!("  @ {}", dec.timestamp_utc),
                theme.style(Tone::Muted),
            ),
        ]));
        push_wrapped(&mut dec_lines, &dec.summary, rw, Tone::Text, theme);
        dec_lines.push(Line::from(""));
        dec_lines.push(Line::from(Span::styled(
            "Decision inputs",
            theme.bold(Tone::Accent),
        )));
        for (cohort, source) in &dec.effective_sources {
            push_wrapped(
                &mut dec_lines,
                &format!("{cohort} shadow · {source}"),
                rw,
                Tone::Muted,
                theme,
            );
        }
        for step in &dec.reasoning_steps {
            push_wrapped(&mut dec_lines, step, rw, Tone::Text, theme);
        }
        dec_lines.push(Line::from(""));
        dec_lines.push(Line::from(vec![
            Span::styled("Recommended: ", theme.bold(Tone::Accent)),
            Span::styled(
                format!(
                    "Slot A={}  |  Slot B={}",
                    dec.recommended_slot_a, dec.recommended_slot_b
                ),
                theme.bold(Tone::Ok),
            ),
        ]));
        push_wrapped(
            &mut dec_lines,
            &format!("Action Taken: {}", dec.action_taken),
            rw,
            Tone::Warn,
            theme,
        );
    } else {
        dec_lines.push(Line::from(Span::styled(
            "No agent decision records yet.",
            theme.style(Tone::Muted),
        )));
    }
    frame.render_widget(
        Paragraph::new(dec_lines).block(panel_block("shadow decisions", theme)),
        detail_rect,
    );

    let mut hist_lines = Vec::new();
    if let Some(b) = brain {
        for (idx, dec) in b.recent_decisions.iter().enumerate() {
            let selected = idx == state.selected_decision_idx;
            let marker = if selected { "> " } else { "  " };
            let ts = dec.timestamp_utc.get(11..19).unwrap_or(&dec.timestamp_utc);
            hist_lines.push(Line::from(vec![
                Span::styled(marker, theme.bold(Tone::Accent)),
                Span::styled(format!("{ts}  "), theme.style(Tone::Muted)),
                Span::styled(
                    dec.action_taken.clone(),
                    if selected {
                        theme.surface_highlight()
                    } else {
                        theme.style(Tone::Text)
                    },
                ),
            ]));
            let row_y = hist_rect.y + 1 + u16::try_from(idx).unwrap_or(u16::MAX);
            if row_y < hist_rect.y + hist_rect.height.saturating_sub(1) {
                layout.push(
                    Rect::new(hist_rect.x + 1, row_y, hist_rect.width.saturating_sub(2), 1),
                    ClickAction::SelectDecision(idx),
                );
            }
        }
    }
    frame.render_widget(
        Paragraph::new(hist_lines).block(panel_block("decision history", theme)),
        hist_rect,
    );
    layout.decisions_area = Some(hist_rect);
}

fn render_strategy_library_body(
    frame: &mut Frame,
    body: Rect,
    state: &ViewState,
    theme: &Theme,
    layout: &mut LayoutMap,
) {
    if body.width >= TWO_COLUMN_MIN_WIDTH {
        let left_width = (body.width * 2 / 5)
            .max(46)
            .min(body.width.saturating_sub(30));
        let right_width = body.width.saturating_sub(left_width);
        let left_panels = vec![
            strategy_list_panel(state, theme),
            active_slots_panel(state, theme, display_width(left_width)),
        ];
        let right_panels = vec![strategy_detail_panel(
            state,
            theme,
            display_width(right_width),
        )];
        render_column(
            frame,
            Rect::new(body.x, body.y, left_width, body.height),
            &left_panels,
            theme,
            state,
            layout,
        );
        render_column(
            frame,
            Rect::new(body.x + left_width, body.y, right_width, body.height),
            &right_panels,
            theme,
            state,
            layout,
        );
    } else {
        let w = display_width(body.width);
        let panels = vec![
            strategy_list_panel(state, theme),
            strategy_detail_panel(state, theme, w),
            active_slots_panel(state, theme, w),
        ];
        render_column(frame, body, &panels, theme, state, layout);
    }
}

fn strategy_list_panel(state: &ViewState, theme: &Theme) -> Panel {
    let lib = state.strategy_library();
    let mut lines = Vec::new();
    for (idx, spec) in lib.iter().enumerate() {
        let selected = idx == state.selected_strategy_idx;
        let marker = if selected { "> " } else { "  " };
        let slots = state.slots_for_strategy(&spec.id);
        let badge = if slots.is_empty() {
            "    ".to_owned()
        } else {
            format!("[{}] ", slots.join(","))
        };
        let row_style = if selected {
            theme.surface_highlight()
        } else {
            theme.style(Tone::Text)
        };
        let mut spans = vec![
            Span::styled(marker, theme.bold(Tone::Accent)),
            Span::styled(
                badge,
                if slots.is_empty() {
                    theme.style(Tone::Muted)
                } else {
                    theme.bold(Tone::Ok)
                },
            ),
            Span::styled(format!("{:<21} ", spec.name), row_style),
            Span::styled(
                format!("{} · {}", spec.timeframe, spec.regime_requirement),
                theme.style(Tone::Muted),
            ),
        ];
        if selected {
            spans.push(Span::raw(" "));
        }
        lines.push(Line::from(spans));
    }
    Panel {
        title: "strategy library".to_owned(),
        lines,
        tag: PanelTag::StrategyList,
    }
}

fn active_slots_panel(state: &ViewState, theme: &Theme, width: usize) -> Panel {
    let mut lines = Vec::new();
    for s in state.active_strategies() {
        let slot = if s.account_id == "strategy_a" {
            "Slot A"
        } else {
            "Slot B"
        };
        push_wrapped(
            &mut lines,
            &format!("{slot} ({}): {} [{}]", s.account_id, s.name, s.strategy_id),
            width,
            Tone::Text,
            theme,
        );
    }
    push_wrapped(
        &mut lines,
        "Press a to assign selected strategy to Slot A, b for Slot B, or s/Esc to return.",
        width,
        Tone::Muted,
        theme,
    );
    Panel {
        title: "active slots  [click slot to assign]".to_owned(),
        lines,
        tag: PanelTag::ActiveSlots,
    }
}

fn strategy_detail_panel(state: &ViewState, theme: &Theme, width: usize) -> Panel {
    let Some(spec) = state.selected_strategy() else {
        return Panel::plain(
            "how it works",
            vec![Line::from(Span::styled(
                "No strategies available",
                theme.style(Tone::Muted),
            ))],
        );
    };
    let mut lines = Vec::new();
    let slots = state.slots_for_strategy(&spec.id);
    let slot_note = if slots.is_empty() {
        "Not currently active".to_owned()
    } else {
        format!("Active on Slot {}", slots.join(" & "))
    };
    lines.push(Line::from(vec![
        Span::styled(spec.name.clone(), theme.bold(Tone::Accent)),
        Span::styled(format!("  ({})  ", spec.id), theme.style(Tone::Muted)),
        Span::styled(
            format!(" {slot_note} "),
            if slots.is_empty() {
                theme.style(Tone::Muted)
            } else {
                theme.pill(Tone::Ok)
            },
        ),
    ]));
    lines.push(Line::from(""));

    let mut add_section = |heading: &str, body: &str, tone: Tone| {
        lines.push(Line::from(Span::styled(
            heading.to_owned(),
            theme.bold(Tone::Accent),
        )));
        push_wrapped(&mut lines, body, width, tone, theme);
        lines.push(Line::from(""));
    };

    add_section(
        "Overview",
        &format!("{} {}", spec.tagline, spec.how_it_works),
        Tone::Text,
    );
    add_section("When it buys", &spec.entry_rules, Tone::Text);
    add_section("When it exits", &spec.exit_rules, Tone::Text);
    add_section(
        "Timeframe, Regime & Order Style",
        &format!(
            "Timeframe: {} | Required regime: {} | Order style: {}",
            spec.timeframe, spec.regime_requirement, spec.order_style
        ),
        Tone::Text,
    );
    add_section(
        "Warmup & Parameters",
        &format!("Warmup: {} | {}", spec.warmup_bars, spec.parameters_summary),
        Tone::Muted,
    );
    add_section(
        "Risk Guardrails",
        "Engine risk ceilings (£500/pos, £1,000 gross cap, cost gate, daily loss halt, and kill switch) always override strategy signals.",
        Tone::Muted,
    );

    Panel {
        title: format!("how it works — {}", spec.name),
        lines,
        tag: PanelTag::None,
    }
}

fn markets_panel(state: &ViewState, theme: &Theme, width: usize) -> Panel {
    let mut lines = Vec::new();
    let Some(t) = &state.telemetry else {
        return regimes_panel(state, theme);
    };
    if t.markets.is_empty() {
        lines.push(Line::from(Span::styled(
            "No pairs configured",
            theme.style(Tone::Muted),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            format!(
                "  {:<8} {:>10} {:>7} {:<8} {:>6} {:>5} {:>6}",
                "Pair", "Last", "Spread", "Regime", "ADX", "RSI", "M5/H1"
            ),
            theme.style(Tone::Muted),
        )));
        for (idx, m) in t.markets.iter().enumerate() {
            let selected = idx == state.selected_symbol_idx;
            let marker = if selected { "> " } else { "  " };
            let last = m.last.as_deref().unwrap_or("-");
            let spread = m
                .spread_bps
                .as_deref()
                .map(|s| format!("{s}bp"))
                .unwrap_or_else(|| "-".to_owned());
            let regime_str = m.regime.as_deref().unwrap_or("-");
            let regime_tone = m
                .regime
                .as_deref()
                .and_then(|r| RegimeState::parse(r).ok())
                .map_or(Tone::Muted, regime_tone);
            let adx = m.adx.as_deref().unwrap_or("-");
            let rsi = m.rsi.as_deref().unwrap_or("-");
            let bars = format!("{}/{}", m.m5_bars, m.h1_bars);
            let row_style = if selected {
                theme.surface_highlight()
            } else {
                theme.style(Tone::Text)
            };
            let _ = width;
            lines.push(Line::from(vec![
                Span::styled(marker, theme.bold(Tone::Accent)),
                Span::styled(format!("{:<8} ", m.symbol), row_style),
                Span::styled(format!("{:>10} ", last), row_style),
                Span::styled(format!("{:>7} ", spread), theme.style(Tone::Muted)),
                Span::styled(format!("{:<8} ", regime_str), theme.bold(regime_tone)),
                Span::styled(format!("{:>6} ", adx), row_style),
                Span::styled(format!("{:>5} ", rsi), row_style),
                Span::styled(format!("{:>6}", bars), theme.style(Tone::Muted)),
            ]));
        }
    }
    Panel {
        title: "markets in scope".to_owned(),
        lines,
        tag: PanelTag::Markets,
    }
}

fn chart_panel(state: &ViewState, theme: &Theme, width: usize) -> Panel {
    let Some(market) = state.selected_market() else {
        return Panel::plain(
            "candles",
            vec![Line::from(Span::styled(
                "Waiting for candle telemetry from engine",
                theme.style(Tone::Muted),
            ))],
        );
    };
    let candles = state.active_candles();
    let mut lines = Vec::new();
    let quote_line = format!(
        "Bid {}  Ask {}  Spread {}bp  ADX {}  ATR {}bp  RSI {}",
        market.bid.as_deref().unwrap_or("-"),
        market.ask.as_deref().unwrap_or("-"),
        market.spread_bps.as_deref().unwrap_or("-"),
        market.adx.as_deref().unwrap_or("-"),
        market.atr_bps.as_deref().unwrap_or("-"),
        market.rsi.as_deref().unwrap_or("-"),
    );
    push_wrapped(&mut lines, &quote_line, width, Tone::Muted, theme);
    if let Some(last_c) = candles.last() {
        let ohlc_line = format!(
            "O {}  H {}  L {}  C {}  Vol {}",
            last_c.open, last_c.high, last_c.low, last_c.close, last_c.volume
        );
        push_wrapped(&mut lines, &ohlc_line, width, Tone::Text, theme);
    }
    lines.extend(render_candlestick_lines(&candles, width, 11, theme));
    Panel {
        title: format!(
            "{} {} ({} bars)  [f: fullscreen]",
            market.symbol,
            state.chart_timeframe.label(),
            candles.len()
        ),
        lines,
        tag: PanelTag::Candles,
    }
}

fn regimes_panel(state: &ViewState, theme: &Theme) -> Panel {
    let regimes = state.effective_regimes();
    let mut lines = Vec::new();
    if regimes.is_empty() {
        lines.push(Line::from(Span::styled(
            "Regimes: not reported",
            theme.style(Tone::Muted),
        )));
    } else {
        for (symbol, regime) in regimes {
            lines.push(Line::from(vec![
                Span::styled(format!("{symbol}: "), theme.style(Tone::Muted)),
                Span::styled(regime.label().to_owned(), theme.bold(regime_tone(regime))),
            ]));
        }
    }
    Panel {
        title: "regimes".to_owned(),
        lines,
        tag: PanelTag::None,
    }
}

fn positions_panel(state: &ViewState, theme: &Theme, width: usize) -> Panel {
    let positions = state.positions_in_scope();
    let mut lines = Vec::new();
    if positions.is_empty() {
        lines.push(Line::from(Span::styled(
            "Positions: none",
            theme.style(Tone::Muted),
        )));
    } else {
        for position in positions.iter().take(MAX_POSITION_ROWS) {
            push_wrapped(
                &mut lines,
                &format!(
                    "{} {} qty={} avg_entry_price={} updated_at_utc={}",
                    position.account_id,
                    position.symbol,
                    position.quantity,
                    position.avg_entry_price,
                    position.updated_at_utc
                ),
                width,
                Tone::Text,
                theme,
            );
        }
        if positions.len() > MAX_POSITION_ROWS {
            lines.push(Line::from(Span::styled(
                format!("+{} more", positions.len() - MAX_POSITION_ROWS),
                theme.style(Tone::Muted),
            )));
        }
    }
    Panel {
        title: "open positions".to_owned(),
        lines,
        tag: PanelTag::None,
    }
}

fn working_orders_panel(state: &ViewState, theme: &Theme, width: usize) -> Panel {
    let orders = state.working_orders_in_scope();
    let mut lines = Vec::new();
    if orders.is_empty() {
        lines.push(Line::from(Span::styled(
            "Working orders: none",
            theme.style(Tone::Muted),
        )));
    } else {
        for order in orders.iter().take(MAX_WORKING_ORDER_ROWS) {
            let limit = order.limit_price.as_deref().unwrap_or("market");
            push_wrapped(
                &mut lines,
                &format!(
                    "{} {} {} {} {} tif={} qty={} filled={} limit={} status={} created_at_utc={}",
                    order.account_id,
                    order.order_id,
                    order.symbol,
                    order.side,
                    order.order_type,
                    order.time_in_force,
                    order.quantity,
                    order.filled_quantity,
                    limit,
                    order.status,
                    order.created_at_utc
                ),
                width,
                Tone::Text,
                theme,
            );
        }
        if orders.len() > MAX_WORKING_ORDER_ROWS {
            lines.push(Line::from(Span::styled(
                format!("+{} more", orders.len() - MAX_WORKING_ORDER_ROWS),
                theme.style(Tone::Muted),
            )));
        }
    }
    Panel {
        title: "open orders".to_owned(),
        lines,
        tag: PanelTag::None,
    }
}

fn fills_panel(state: &ViewState, theme: &Theme, width: usize) -> Panel {
    let fills = state.fills_in_scope();
    let mut lines = Vec::new();
    if fills.is_empty() {
        lines.push(Line::from(Span::styled(
            "Fills: none",
            theme.style(Tone::Muted),
        )));
    } else {
        for fill in fills.iter().take(MAX_FILL_ROWS) {
            let account = fill.account_id.as_deref().unwrap_or("unattributed");
            let side = fill.side.as_deref().unwrap_or("unknown");
            push_wrapped(
                &mut lines,
                &format!(
                    "{} {} {} {} qty={} price={} id={}",
                    fill.filled_at_utc,
                    account,
                    fill.symbol,
                    side,
                    fill.quantity,
                    fill.price,
                    fill.fill_id
                ),
                width,
                Tone::Text,
                theme,
            );
            push_wrapped(
                &mut lines,
                &format!(
                    "  gbp_value={} gbp_fx_rate={} gbp_fx_source={} fee_amount={} fee_asset={} order_id={}",
                    fill.gbp_value,
                    fill.gbp_fx_rate,
                    fill.gbp_fx_source,
                    fill.fee_amount,
                    fill.fee_asset,
                    fill.order_id
                ),
                width,
                Tone::Text,
                theme,
            );
        }
        if fills.len() > MAX_FILL_ROWS {
            lines.push(Line::from(Span::styled(
                format!("+{} more", fills.len() - MAX_FILL_ROWS),
                theme.style(Tone::Muted),
            )));
        }
    }
    Panel {
        title: "fills (UTC, GBP)".to_owned(),
        lines,
        tag: PanelTag::None,
    }
}

fn recent_orders_panel(state: &ViewState, theme: &Theme, width: usize) -> Panel {
    let orders = state.orders_in_scope();
    let mut lines = Vec::new();
    if orders.is_empty() {
        lines.push(Line::from(Span::styled(
            "Orders: none",
            theme.style(Tone::Muted),
        )));
    } else {
        for order in orders.iter().take(MAX_ORDER_ROWS) {
            let account = order.account_id.as_deref().unwrap_or("unattributed");
            let limit = order.limit_price.as_deref().unwrap_or("market");
            push_wrapped(
                &mut lines,
                &format!(
                    "{} {} {} {} {} qty={} limit={} status={} order_id={}",
                    order.created_at_utc,
                    account,
                    order.symbol,
                    order.side,
                    order.order_type,
                    order.quantity,
                    limit,
                    order.status,
                    order.order_id
                ),
                width,
                Tone::Text,
                theme,
            );
        }
        if orders.len() > MAX_ORDER_ROWS {
            lines.push(Line::from(Span::styled(
                format!("+{} more", orders.len() - MAX_ORDER_ROWS),
                theme.style(Tone::Muted),
            )));
        }
    }
    Panel {
        title: "recent orders".to_owned(),
        lines,
        tag: PanelTag::None,
    }
}

fn audit_panel(state: &ViewState, theme: &Theme, width: usize) -> Panel {
    let audit = state.audit_in_scope();
    let mut lines = Vec::new();
    if audit.is_empty() {
        lines.push(Line::from(Span::styled(
            "Audit: none",
            theme.style(Tone::Muted),
        )));
    } else {
        for row in audit.iter().take(MAX_AUDIT_ROWS) {
            let account = match &row.account_id {
                Some(account) => format!("[{account}] "),
                None => String::new(),
            };
            push_wrapped(
                &mut lines,
                &format!(
                    "{} {} {}{}",
                    row.occurred_at_utc,
                    row.kind.as_str(),
                    account,
                    row.summary
                ),
                width,
                Tone::Text,
                theme,
            );
        }
        if audit.len() > MAX_AUDIT_ROWS {
            lines.push(Line::from(Span::styled(
                format!("+{} more", audit.len() - MAX_AUDIT_ROWS),
                theme.style(Tone::Muted),
            )));
        }
    }
    Panel {
        title: "audit log".to_owned(),
        lines,
        tag: PanelTag::None,
    }
}

fn regime_tone(regime: RegimeState) -> Tone {
    match regime {
        RegimeState::Trend => Tone::Ok,
        RegimeState::Range => Tone::Accent,
        RegimeState::Chaos | RegimeState::Illiquid | RegimeState::Stale => Tone::Warn,
    }
}

/// One-shot plain-text status dump for non-TTY sessions.
#[must_use]
pub fn render_plain(state: &ViewState) -> String {
    let mut out = String::new();
    out.push_str("ballast-tui\n");
    out.push_str(&format!("mode={}\n", state.mode));
    out.push_str(&format!(
        "kill_switch_engaged={}\n",
        state
            .observed_kill_switch()
            .map_or_else(|| "unknown".to_owned(), |v| v.to_string())
    ));
    out.push_str(&format!(
        "kill_switch_reason=\"{}\"\n",
        escape(&state.kill_switch_reason)
    ));
    out.push_str(&format!("feed={}\n", state.feed.label()));
    if let Some(detail) = state.feed.detail() {
        out.push_str(&format!("feed_detail=\"{}\"\n", escape(detail)));
    }
    match state.feed_latency_ms {
        Some(ms) => out.push_str(&format!("feed_latency_ms={ms}\n")),
        None => out.push_str("feed_latency_ms=unknown\n"),
    }
    out.push_str(&format!("health_status={}\n", state.health_status));
    out.push_str(&format!("health_reachable={}\n", state.health_reachable));
    if let Some(reason) = &state.health_reason {
        out.push_str(&format!("health_reason=\"{}\"\n", escape(reason)));
    }
    out.push_str(&format!("open_paper_orders={}\n", state.open_orders));
    out.push_str(&format!("stuck_orders={}\n", state.stuck_orders));
    let decisions = &state.decisions;
    // A fault latches immediately, independently of the interval refresh.
    let fault = decisions.journal_fault == Some(true);
    out.push_str(&format!(
        "session_id={}\njournal_fault={}\ndecision_coverage={}\n",
        decision_token(decisions.session_id.as_deref()),
        decisions
            .journal_fault
            .map_or_else(|| "unknown".to_owned(), |v| v.to_string()),
        if fault {
            "unknown".to_owned()
        } else {
            decision_coverage(&decisions.decision_intervals)
        }
    ));
    for row in &decisions.decision_intervals {
        out.push_str(&format!(
            "decision_interval=symbol={} interval_seconds={} state={} history_bars={} history_close_utc={} evaluated_close_utc={} regime={} last_outcome={}\n",
            decision_token(Some(&row.symbol)),
            row.interval_seconds,
            if fault { "journal_fault" } else { decision_state(row) },
            row.history_bars,
            decision_token(row.history_close_utc.as_deref()),
            decision_token(row.evaluated_close_utc.as_deref()),
            decision_token(row.regime.as_deref()),
            decision_outcomes(row.last_outcome.as_deref(), ","),
        ));
    }

    let scope = state
        .selected_account
        .clone()
        .unwrap_or_else(|| "all".to_owned());
    out.push_str(&format!("selected_account={scope}\n"));
    match dashboard::summarize(state) {
        Ok(summary) => {
            out.push_str(&format!(
                "daily_net_pnl_gbp={}\n",
                summary.daily_net_pnl_gbp
            ));
            out.push_str(&format!(
                "cumulative_net_pnl_gbp={}\n",
                summary.cumulative_net_pnl_gbp
            ));
            out.push_str(&format!(
                "equity_gbp={}\n",
                summary.equity_gbp.unwrap_or_else(|| "unknown".to_owned())
            ));
            out.push_str(&format!("cash_gbp={}\n", summary.cash_gbp));
            out.push_str(&format!(
                "exposure_gbp={}\n",
                summary.exposure_gbp.unwrap_or_else(|| "unknown".to_owned())
            ));
        }
        Err(err) => {
            out.push_str(&format!("pnl_error=\"{}\"\n", escape(&err)));
        }
    }
    match dashboard::equity_curve(state) {
        Ok(curve) => {
            let scaled = curve
                .scaled
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(",");
            out.push_str(&format!("equity_curve_scaled={scaled}\n"));
            out.push_str(&format!(
                "equity_curve_glyphs={}\n",
                sparkline_glyphs(&curve.scaled)
            ));
            out.push_str(&format!(
                "equity_curve_points_gbp={}\n",
                curve.points_gbp.join(",")
            ));
        }
        Err(err) => {
            out.push_str(&format!("equity_curve_error=\"{}\"\n", escape(&err)));
        }
    }

    out.push_str(&format!("accounts={}\n", state.accounts_in_scope().len()));
    for s in state.active_strategies() {
        if let Some(selected) = &state.selected_account {
            if &s.account_id != selected {
                continue;
            }
        }
        out.push_str(&format!(
            "active_strategy=account={} strategy_id={} name=\"{}\" timeframe=\"{}\" regime=\"{}\"\n",
            s.account_id,
            s.strategy_id,
            escape(&s.name),
            escape(&s.timeframe),
            escape(&s.regime_requirement)
        ));
    }
    for account in state.accounts_in_scope() {
        out.push_str(&format!(
            "account={} strategy_id={} starting_equity_gbp={} cash_gbp={}\n",
            account.account_id, account.strategy_id, account.starting_equity_gbp, account.cash_gbp
        ));
    }
    for position in state.positions_in_scope() {
        out.push_str(&format!(
            "position=account={} symbol={} quantity={} avg_entry_price={} updated_at_utc={}\n",
            position.account_id,
            position.symbol,
            position.quantity,
            position.avg_entry_price,
            position.updated_at_utc
        ));
    }
    for order in state.working_orders_in_scope() {
        out.push_str(&format!(
            "working_order=account={} order_id={} symbol={} side={} order_type={} time_in_force={} quantity={} filled_quantity={} limit_price={} status={} created_at_utc={} updated_at_utc={}\n",
            order.account_id,
            order.order_id,
            order.symbol,
            order.side,
            order.order_type,
            order.time_in_force,
            order.quantity,
            order.filled_quantity,
            order.limit_price.as_deref().unwrap_or("market"),
            order.status,
            order.created_at_utc,
            order.updated_at_utc
        ));
    }
    for order in state.orders_in_scope() {
        out.push_str(&format!(
            "order=order_id={} account={} created_at_utc={} symbol={} side={} order_type={} quantity={} limit_price={} status={}\n",
            order.order_id,
            order.account_id.as_deref().unwrap_or("unattributed"),
            order.created_at_utc,
            order.symbol,
            order.side,
            order.order_type,
            order.quantity,
            order.limit_price.as_deref().unwrap_or("market"),
            order.status
        ));
    }
    out.push_str(&format!("fills={}\n", state.fills_in_scope_count()));
    for fill in state.fills_in_scope() {
        out.push_str(&format!(
            "fill=fill_id={} order_id={} account={} filled_at_utc={} symbol={} side={} quantity={} price={} gbp_value={} gbp_fx_rate={} gbp_fx_source={} fee_amount={} fee_asset={}\n",
            fill.fill_id,
            fill.order_id,
            fill.account_id.as_deref().unwrap_or("unattributed"),
            fill.filled_at_utc,
            fill.symbol,
            fill.side.as_deref().unwrap_or("unknown"),
            fill.quantity,
            fill.price,
            fill.gbp_value,
            fill.gbp_fx_rate,
            fill.gbp_fx_source,
            fill.fee_amount,
            fill.fee_asset
        ));
    }
    for row in state.audit_in_scope() {
        out.push_str(&format!(
            "audit={} kind={} account={} summary=\"{}\"\n",
            row.occurred_at_utc,
            row.kind.as_str(),
            row.account_id.as_deref().unwrap_or("global"),
            escape(&row.summary)
        ));
    }
    for (symbol, regime) in state.effective_regimes() {
        out.push_str(&format!("regime={symbol} {}\n", regime.label()));
    }
    if let Some(err) = &state.ledger_error {
        out.push_str(&format!("ledger_error=\"{}\"\n", escape(err)));
    }
    if let Some(mismatch) = &state.health_ledger_mismatch {
        out.push_str(&format!("warning=\"{}\"\n", escape(mismatch)));
    }
    out
}

fn escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}
