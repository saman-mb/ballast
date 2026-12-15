//! TUI frame rendering and the plain-text status dump.

use crate::dashboard::{self, sparkline_glyphs};
use crate::operator::{OperatorPrompt, OperatorUi};
use crate::regime::RegimeState;
use crate::state::ViewState;
use crate::theme::{Theme, Tone};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;

const TWO_COLUMN_MIN_WIDTH: u16 = 120;
const MAX_POSITION_ROWS: usize = 4;
const MAX_WORKING_ORDER_ROWS: usize = 3;
const MAX_FILL_ROWS: usize = 4;
const MAX_ORDER_ROWS: usize = 4;
const MAX_AUDIT_ROWS: usize = 6;

struct Panel {
    title: &'static str,
    lines: Vec<Line<'static>>,
}

impl Panel {
    fn desired_height(&self) -> u16 {
        u16::try_from(self.lines.len())
            .unwrap_or(u16::MAX)
            .saturating_add(2)
    }
}

/// Render the alternate-screen shell into the current frame.
pub fn render_ui(frame: &mut Frame, state: &ViewState, theme: &Theme) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }

    let header_height = 1u16.min(area.height);
    let remaining = area.height.saturating_sub(header_height);
    let footer_height = remaining.min(2);
    let body_height = remaining.saturating_sub(footer_height);

    render_header(
        frame,
        Rect::new(area.x, area.y, area.width, header_height),
        state,
        theme,
    );

    if body_height > 0 {
        let body = Rect::new(area.x, area.y + header_height, area.width, body_height);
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
            );
            render_column(
                frame,
                Rect::new(body.x + left_width, body.y, right_width, body.height),
                &right,
                theme,
            );
        } else {
            let mut panels = build_left_panels(state, theme, display_width(area.width));
            panels.extend(build_right_panels(state, theme, display_width(area.width)));
            render_column(frame, body, &panels, theme);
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
            theme,
        );
    }
}

fn display_width(panel_width: u16) -> usize {
    usize::from(panel_width.saturating_sub(2)).max(1)
}

fn build_left_panels(state: &ViewState, theme: &Theme, width: usize) -> Vec<Panel> {
    vec![
        status_panel(state, theme, width),
        kill_switch_panel(state, theme, width),
        accounts_panel(state, theme, width),
        regimes_panel(state, theme),
    ]
}

fn build_right_panels(state: &ViewState, theme: &Theme, width: usize) -> Vec<Panel> {
    vec![
        positions_panel(state, theme, width),
        working_orders_panel(state, theme, width),
        fills_panel(state, theme, width),
        recent_orders_panel(state, theme, width),
        audit_panel(state, theme, width),
    ]
}

fn render_header(frame: &mut Frame, area: Rect, state: &ViewState, theme: &Theme) {
    let scope = state
        .selected_account
        .clone()
        .unwrap_or_else(|| "all accounts".to_owned());
    let line = Line::from(vec![
        Span::styled("Ballast", theme.bold(Tone::Accent)),
        Span::styled(" - paper operator shell", theme.style(Tone::Text)),
        Span::styled(format!("  account: {scope}"), theme.style(Tone::Muted)),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn render_column(frame: &mut Frame, area: Rect, panels: &[Panel], theme: &Theme) {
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
            Paragraph::new(panel.lines.clone()).block(panel_block(panel.title, theme)),
            rect,
        );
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
        .border_style(Style::default().fg(theme.color(Tone::Muted)))
}

fn render_footer(frame: &mut Frame, area: Rect, operator: &OperatorUi, theme: &Theme) {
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
    }
    if let Some(status) = &operator.status {
        lines.push(Line::from(Span::styled(
            format!("Operator: {status}"),
            theme.style(Tone::Ok),
        )));
    }
    if lines.is_empty() || !operator.is_prompting() {
        lines.push(Line::from(Span::styled(
            "q quit | Left/Right account | h halt | c clear",
            theme.style(Tone::Muted),
        )));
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

fn status_panel(state: &ViewState, theme: &Theme, width: usize) -> Panel {
    let mut lines = Vec::new();
    lines.push(Line::from(vec![
        Span::styled("Mode: ", theme.style(Tone::Muted)),
        Span::styled(state.mode.clone(), theme.bold(Tone::Accent)),
    ]));
    let health = match &state.health_reason {
        Some(reason) => format!("Health: {} ({reason})", state.health_status),
        None => format!("Health: {}", state.health_status),
    };
    push_wrapped(&mut lines, &health, width, Tone::Text, theme);
    let feed = match state.feed.detail() {
        Some(detail) => format!("Feed: {} ({detail})", state.feed.label()),
        None => format!("Feed: {}", state.feed.label()),
    };
    push_wrapped(&mut lines, &feed, width, Tone::Text, theme);
    let latency = match state.feed_latency_ms {
        Some(ms) => format!("Feed latency: {ms} ms"),
        None => "Feed latency: n/a".to_owned(),
    };
    push_wrapped(&mut lines, &latency, width, Tone::Text, theme);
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
    Panel {
        title: "status",
        lines,
    }
}

fn kill_switch_panel(state: &ViewState, theme: &Theme, width: usize) -> Panel {
    let mut lines = vec![Line::from(vec![
        Span::styled("Kill switch: ", theme.style(Tone::Muted)),
        Span::styled(
            state.kill_switch_label().to_owned(),
            theme.bold(if state.kill_switch_engaged {
                Tone::Danger
            } else {
                Tone::Ok
            }),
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
        title: "kill switch",
        lines,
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
        Ok(curve) => lines.push(Line::from(vec![
            Span::styled("Equity curve: ", theme.style(Tone::Muted)),
            Span::styled(curve.glyphs, theme.bold(Tone::Accent)),
            Span::styled(
                format!(
                    " min={} max={} (GBP)",
                    curve.min_gbp.unwrap_or_else(|| "n/a".to_owned()),
                    curve.max_gbp.unwrap_or_else(|| "n/a".to_owned())
                ),
                theme.style(Tone::Text),
            ),
        ])),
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
        title: "accounts & pnl",
        lines,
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
        title: "regimes",
        lines,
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
        title: "open positions",
        lines,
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
        title: "open orders",
        lines,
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
        title: "fills (UTC, GBP)",
        lines,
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
        title: "recent orders",
        lines,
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
        title: "audit log",
        lines,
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
        state.kill_switch_engaged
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
