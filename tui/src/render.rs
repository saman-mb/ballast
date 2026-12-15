//! TUI frame rendering and the plain-text status dump.

use crate::state::{FeedState, ViewState};
use crate::theme::{Theme, Tone};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Frame;

/// Render the alternate-screen shell into the current frame.
pub fn render_ui(frame: &mut Frame, state: &ViewState, theme: &Theme) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    let layout = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(6),
        Constraint::Length(4),
        Constraint::Length(4),
        Constraint::Min(0),
        Constraint::Length(1),
    ]);
    let chunks = layout.split(area);
    if chunks.len() < 6 {
        return;
    }
    render_text(
        frame,
        chunks[0],
        Paragraph::new(Line::from(vec![
            Span::styled("Ballast", theme.bold(Tone::Accent)),
            Span::styled(" - paper operator shell", theme.style(Tone::Text)),
        ])),
    );
    render_text(
        frame,
        chunks[1],
        Paragraph::new(vec![
            Line::from(vec![
                Span::styled("Mode: ", theme.style(Tone::Muted)),
                Span::styled(state.mode.clone(), theme.bold(Tone::Accent)),
            ]),
            Line::from(vec![
                Span::styled("Health: ", theme.style(Tone::Muted)),
                Span::styled(state.health_status.clone(), theme.bold(health_tone(state))),
                match &state.health_reason {
                    Some(reason) => Span::styled(format!(" ({reason})"), theme.style(Tone::Muted)),
                    None => Span::raw(""),
                },
            ]),
            Line::from(vec![
                Span::styled("Feed: ", theme.style(Tone::Muted)),
                Span::styled(
                    state.feed.label().to_owned(),
                    theme.bold(feed_tone(&state.feed)),
                ),
                match state.feed.detail() {
                    Some(detail) => Span::styled(format!(" ({detail})"), theme.style(Tone::Muted)),
                    None => Span::raw(""),
                },
            ]),
        ])
        .block(panel("status", theme))
        .wrap(Wrap { trim: true }),
    );
    render_text(
        frame,
        chunks[2],
        Paragraph::new(vec![
            Line::from(vec![
                Span::styled("Kill switch: ", theme.style(Tone::Muted)),
                Span::styled(
                    state.kill_switch_label().to_owned(),
                    theme.bold(if state.kill_switch_engaged {
                        Tone::Danger
                    } else {
                        Tone::Ok
                    }),
                ),
            ]),
            Line::from(vec![
                Span::styled("Reason: ", theme.style(Tone::Muted)),
                Span::styled(state.kill_switch_reason.clone(), theme.style(Tone::Text)),
            ]),
        ])
        .block(panel("kill switch", theme))
        .wrap(Wrap { trim: true }),
    );
    render_text(
        frame,
        chunks[3],
        Paragraph::new(vec![
            Line::from(vec![
                Span::styled("Open paper orders: ", theme.style(Tone::Muted)),
                Span::styled(state.open_orders.to_string(), theme.bold(Tone::Text)),
            ]),
            Line::from(vec![
                Span::styled("Stuck orders: ", theme.style(Tone::Muted)),
                Span::styled(
                    state.stuck_orders.to_string(),
                    theme.bold(if state.stuck_orders > 0 {
                        Tone::Warn
                    } else {
                        Tone::Text
                    }),
                ),
            ]),
        ])
        .block(panel("open paper orders", theme))
        .wrap(Wrap { trim: true }),
    );

    let mut account_lines: Vec<Line> = Vec::new();
    if let Some(err) = &state.ledger_error {
        account_lines.push(Line::from(Span::styled(
            format!("Ledger error: {err}"),
            theme.style(Tone::Danger),
        )));
    }
    if state.accounts.is_empty() {
        account_lines.push(Line::from(Span::styled(
            "Accounts: none",
            theme.style(Tone::Muted),
        )));
    } else {
        for account in &state.accounts {
            account_lines.push(Line::from(vec![
                Span::styled("Account: ", theme.style(Tone::Muted)),
                Span::styled(account.account_id.clone(), theme.bold(Tone::Text)),
                Span::styled(
                    format!(
                        "  cash_gbp={}  starting_equity_gbp={}",
                        account.cash_gbp, account.starting_equity_gbp
                    ),
                    theme.style(Tone::Text),
                ),
            ]));
        }
    }
    account_lines.push(Line::from(vec![
        Span::styled("Fills: ", theme.style(Tone::Muted)),
        Span::styled(state.fills.to_string(), theme.style(Tone::Text)),
    ]));
    if let Some(mismatch) = &state.health_ledger_mismatch {
        account_lines.push(Line::from(Span::styled(
            format!("Warning: {mismatch}"),
            theme.style(Tone::Warn),
        )));
    }
    render_text(
        frame,
        chunks[4],
        Paragraph::new(account_lines)
            .block(panel("accounts", theme))
            .wrap(Wrap { trim: true }),
    );
    render_text(
        frame,
        chunks[5],
        Paragraph::new(Line::from(Span::styled(
            "q or Esc to quit",
            theme.style(Tone::Muted),
        ))),
    );
}

fn render_text(frame: &mut Frame, area: Rect, paragraph: Paragraph<'_>) {
    frame.render_widget(paragraph, area);
}

fn panel<'a>(title: &'a str, theme: &Theme) -> Block<'a> {
    Block::default()
        .title(Line::from(Span::styled(
            format!(" {title} "),
            theme.bold(Tone::Accent),
        )))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.color(Tone::Muted)))
}

fn health_tone(state: &ViewState) -> Tone {
    if !state.health_reachable {
        return Tone::Warn;
    }
    match state.health_status.as_str() {
        "ok" => Tone::Ok,
        "halt" => Tone::Danger,
        "stale" | "stuck" => Tone::Warn,
        _ => Tone::Muted,
    }
}

fn feed_tone(feed: &FeedState) -> Tone {
    match feed {
        FeedState::Fresh => Tone::Ok,
        FeedState::Stale(_) => Tone::Warn,
        FeedState::Unknown(_) => Tone::Warn,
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
    out.push_str(&format!("health_status={}\n", state.health_status));
    out.push_str(&format!("health_reachable={}\n", state.health_reachable));
    if let Some(reason) = &state.health_reason {
        out.push_str(&format!("health_reason=\"{}\"\n", escape(reason)));
    }
    out.push_str(&format!("open_paper_orders={}\n", state.open_orders));
    out.push_str(&format!("stuck_orders={}\n", state.stuck_orders));
    out.push_str(&format!("accounts={}\n", state.accounts.len()));
    for account in &state.accounts {
        out.push_str(&format!(
            "account={} starting_equity_gbp={} cash_gbp={}\n",
            account.account_id, account.starting_equity_gbp, account.cash_gbp
        ));
    }
    out.push_str(&format!("fills={}\n", state.fills));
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
