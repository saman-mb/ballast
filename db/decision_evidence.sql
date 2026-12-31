-- Version 9. Applied transactionally after the base snapshot or an existing v8 ledger.
-- Every daemon launch gets a separate session. The same ledger can span restarts.
CREATE TABLE decision_sessions (
    session_id TEXT PRIMARY KEY,
    started_at_utc TEXT NOT NULL,
    stopped_at_utc TEXT,
    venue TEXT NOT NULL,
    journal_fault INTEGER NOT NULL DEFAULT 0 CHECK (journal_fault IN (0,1)),
    invalid_frames INTEGER NOT NULL DEFAULT 0,
    duplicate_frames INTEGER NOT NULL DEFAULT 0,
    out_of_order_frames INTEGER NOT NULL DEFAULT 0,
    manifest TEXT NOT NULL CHECK (json_valid(manifest))
);

-- Only one irreversible disposition per scheduled close on a paper ledger.
-- A delayed publication is evidence, never permission to backdate an entry.
CREATE TABLE decision_closes (
    close_id INTEGER PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES decision_sessions(session_id),
    venue TEXT NOT NULL,
    symbol TEXT NOT NULL,
    interval_seconds INTEGER NOT NULL CHECK (interval_seconds > 0),
    close_epoch INTEGER NOT NULL,
    received_at_utc TEXT NOT NULL,
    processed_at_utc TEXT,
    evaluated_at_utc TEXT,
    disposition TEXT NOT NULL CHECK (disposition IN ('evaluated','late','previous_day','recovered')),
    history_bars INTEGER CHECK (history_bars >= 0),
    history_reset INTEGER CHECK (history_reset IN (0,1)),
    regime TEXT,
    quote_fresh INTEGER CHECK (quote_fresh IN (0,1)),
    UNIQUE (venue, symbol, interval_seconds, close_epoch)
);
CREATE INDEX idx_decision_time ON decision_closes(close_epoch);

-- One row per evaluated control. Actual order and rejection outcomes are joined
-- by the same scoped signal ID, so subsequent fills are never counted as entries.
CREATE TABLE decision_evaluations (
    close_id INTEGER NOT NULL REFERENCES decision_closes(close_id),
    account_id TEXT NOT NULL,
    strategy_id TEXT NOT NULL,
    outcome TEXT NOT NULL,
    signal_id TEXT,
    expected_move_bps INTEGER,
    round_trip_cost_bps INTEGER,
    PRIMARY KEY (close_id, account_id)
);
CREATE INDEX idx_decision_sessions_time ON decision_closes(session_id,close_epoch);
