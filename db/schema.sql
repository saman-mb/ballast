-- Base snapshot. The engine applies decision_evidence.sql after this script.
-- Ballast audit & paper trading ledger (SQLite schema v8).
-- The engine opens and migrates this database. Decimal amounts are TEXT so
-- the log does not store binary floating point. Timestamps are UTC ISO-8601.

PRAGMA foreign_keys = ON;
PRAGMA user_version = 8;

CREATE TABLE signals (
  signal_id TEXT PRIMARY KEY,
  received_at_utc TEXT NOT NULL,
  source TEXT NOT NULL CHECK (source IN ('strategy', 'api')),
  venue TEXT NOT NULL CHECK (venue IN ('paper', 'kraken', 'coinbase_advanced', 'binance')),
  symbol TEXT NOT NULL,
  base_asset TEXT NOT NULL,
  quote_asset TEXT NOT NULL,
  side TEXT NOT NULL CHECK (side IN ('buy', 'sell')),
  intent TEXT NOT NULL CHECK (intent IN ('enter', 'exit', 'reduce', 'hold')),
  confidence TEXT NOT NULL,
  horizon TEXT NOT NULL CHECK (horizon IN ('intraday', 'swing', 'position')),
  rationale TEXT NOT NULL,
  raw_json TEXT NOT NULL
);

CREATE TABLE risk_rejections (
  rejection_id TEXT PRIMARY KEY,
  signal_id TEXT NOT NULL,
  rejected_at_utc TEXT NOT NULL,
  code TEXT NOT NULL,
  detail TEXT NOT NULL,
  account_id TEXT,
  FOREIGN KEY (signal_id) REFERENCES signals (signal_id)
);

CREATE TABLE orders (
  order_id TEXT PRIMARY KEY,
  signal_id TEXT NOT NULL,
  created_at_utc TEXT NOT NULL,
  mode TEXT NOT NULL CHECK (mode IN ('paper', 'live')),
  venue TEXT NOT NULL CHECK (venue IN ('paper', 'kraken', 'coinbase_advanced', 'binance')),
  symbol TEXT NOT NULL,
  base_asset TEXT NOT NULL,
  quote_asset TEXT NOT NULL,
  side TEXT NOT NULL CHECK (side IN ('buy', 'sell')),
  order_type TEXT NOT NULL CHECK (order_type IN ('limit', 'market')),
  time_in_force TEXT NOT NULL CHECK (time_in_force IN ('gtc', 'ioc', 'fok')),
  quantity TEXT NOT NULL,
  limit_price TEXT,
  status TEXT NOT NULL CHECK (
    status IN ('pending', 'open', 'partially_filled', 'filled', 'cancelled', 'rejected')
  ),
  FOREIGN KEY (signal_id) REFERENCES signals (signal_id)
);

CREATE TABLE fills (
  fill_id TEXT PRIMARY KEY,
  order_id TEXT NOT NULL,
  filled_at_utc TEXT NOT NULL,
  base_asset TEXT NOT NULL,
  quote_asset TEXT NOT NULL,
  quantity TEXT NOT NULL,
  price TEXT NOT NULL,
  fee_amount TEXT NOT NULL,
  fee_asset TEXT NOT NULL,
  gbp_value TEXT NOT NULL,
  gbp_fx_rate TEXT NOT NULL,
  gbp_fx_source TEXT NOT NULL,
  slippage_gbp TEXT,
  is_maker INTEGER,
  FOREIGN KEY (order_id) REFERENCES orders (order_id)
);

CREATE TABLE kill_switch_events (
  event_id TEXT PRIMARY KEY,
  occurred_at_utc TEXT NOT NULL,
  engaged INTEGER NOT NULL CHECK (engaged IN (0, 1)),
  reason TEXT NOT NULL,
  actor TEXT NOT NULL
);

CREATE INDEX idx_signals_received_at ON signals (received_at_utc);
CREATE INDEX idx_risk_rejections_rejected_at ON risk_rejections (rejected_at_utc);
CREATE INDEX idx_orders_created_at ON orders (created_at_utc);
CREATE INDEX idx_fills_filled_at ON fills (filled_at_utc);
CREATE INDEX idx_kill_switch_occurred_at ON kill_switch_events (occurred_at_utc);

CREATE TABLE paper_accounts (
  account_id TEXT PRIMARY KEY,
  strategy_id TEXT NOT NULL,
  starting_equity_gbp TEXT NOT NULL,
  cash_gbp TEXT NOT NULL,
  updated_at_utc TEXT NOT NULL
);

CREATE TABLE paper_balances (
  account_id TEXT NOT NULL,
  asset TEXT NOT NULL,
  available TEXT NOT NULL,
  PRIMARY KEY (account_id, asset)
);

CREATE TABLE paper_positions (
  account_id TEXT NOT NULL,
  symbol TEXT NOT NULL,
  quantity TEXT NOT NULL,
  avg_entry_price TEXT NOT NULL,
  updated_at_utc TEXT NOT NULL,
  PRIMARY KEY (account_id, symbol)
);

CREATE TABLE paper_open_orders (
  order_id TEXT PRIMARY KEY,
  client_order_id TEXT NOT NULL UNIQUE,
  account_id TEXT NOT NULL,
  symbol TEXT NOT NULL,
  side TEXT NOT NULL,
  order_type TEXT NOT NULL DEFAULT 'market',
  time_in_force TEXT NOT NULL DEFAULT 'ioc',
  quantity TEXT NOT NULL,
  filled_quantity TEXT NOT NULL,
  limit_price TEXT,
  post_only INTEGER NOT NULL DEFAULT 0,
  created_at_utc TEXT NOT NULL DEFAULT '',
  status TEXT NOT NULL,
  updated_at_utc TEXT NOT NULL
);

CREATE TABLE risk_state (
  account_id TEXT PRIMARY KEY,
  utc_date TEXT NOT NULL,
  daily_loss_halted INTEGER NOT NULL,
  profit_locked INTEGER NOT NULL,
  manual_or_error_halted INTEGER NOT NULL,
  stale_feed_halted INTEGER NOT NULL,
  day_peak_pnl_bps INTEGER NOT NULL,
  day_open_equity_gbp TEXT NOT NULL DEFAULT '0',
  day_peak_equity_gbp TEXT NOT NULL,
  max_intraday_drawdown_bps INTEGER NOT NULL,
  error_streak INTEGER NOT NULL,
  orders_today INTEGER NOT NULL,
  updated_at_utc TEXT NOT NULL
);

CREATE TABLE equity_snapshots (
  snapshot_id TEXT PRIMARY KEY,
  account_id TEXT NOT NULL,
  recorded_at_utc TEXT NOT NULL,
  equity_gbp TEXT NOT NULL
);

CREATE TABLE daily_stats (
  utc_date TEXT NOT NULL,
  account_id TEXT NOT NULL,
  starting_equity_gbp TEXT NOT NULL,
  ending_equity_gbp TEXT NOT NULL,
  peak_equity_gbp TEXT NOT NULL,
  realized_pnl_gbp TEXT NOT NULL,
  unrealized_pnl_gbp TEXT NOT NULL,
  gross_edge_gbp TEXT NOT NULL,
  fees_gbp TEXT NOT NULL,
  slippage_gbp TEXT NOT NULL,
  net_pnl_gbp TEXT NOT NULL,
  estimated_api_cost_gbp TEXT NOT NULL DEFAULT '0',
  trade_count INTEGER NOT NULL,
  win_count INTEGER NOT NULL,
  max_intraday_drawdown_bps INTEGER NOT NULL,
  cost_gate_rejections INTEGER NOT NULL,
  stale_feed_seconds INTEGER NOT NULL,
  uptime_seconds INTEGER NOT NULL,
  halt_count INTEGER NOT NULL,
  profit_lock_count INTEGER NOT NULL,
  regime_seconds_json TEXT NOT NULL,
  accounting_json TEXT,
  PRIMARY KEY (utc_date, account_id)
);

CREATE TABLE setup_features (
  feature_id TEXT PRIMARY KEY,
  signal_id TEXT NOT NULL,
  account_id TEXT NOT NULL,
  symbol TEXT,
  recorded_at_utc TEXT NOT NULL,
  feature_schema_version INTEGER NOT NULL,
  feature_snapshot_json TEXT NOT NULL,
  meta_filter_json TEXT,
  outcome_net_bps TEXT,
  closed_at_utc TEXT,
  net_pnl_gbp TEXT
);

CREATE TABLE strategy_state (
  account_id TEXT NOT NULL,
  symbol TEXT NOT NULL,
  entry_price TEXT,
  peak_since_entry TEXT,
  pending_entry INTEGER NOT NULL,
  pending_exit INTEGER NOT NULL,
  bars_held INTEGER NOT NULL,
  updated_at_utc TEXT NOT NULL,
  PRIMARY KEY (account_id, symbol)
);

CREATE TABLE api_costs (
  utc_date TEXT NOT NULL,
  account_id TEXT NOT NULL,
  cost_label TEXT NOT NULL,
  prompt_tokens INTEGER NOT NULL DEFAULT 0,
  completion_tokens INTEGER NOT NULL DEFAULT 0,
  estimated_cost_gbp TEXT NOT NULL,
  updated_at_utc TEXT NOT NULL,
  PRIMARY KEY (utc_date, account_id, cost_label)
);

CREATE INDEX idx_api_costs_account_date ON api_costs (account_id, utc_date);

CREATE TABLE drift_samples (
  sample_id TEXT PRIMARY KEY,
  recorded_at_utc TEXT NOT NULL,
  utc_date TEXT NOT NULL,
  venue TEXT NOT NULL,
  order_id TEXT NOT NULL,
  signal_id TEXT NOT NULL,
  symbol TEXT NOT NULL,
  side TEXT NOT NULL CHECK (side IN ('buy', 'sell')),
  paper_price TEXT NOT NULL,
  live_price TEXT NOT NULL,
  paper_fee_amount TEXT NOT NULL,
  live_fee_amount TEXT NOT NULL,
  paper_quantity TEXT NOT NULL,
  live_quantity TEXT NOT NULL,
  price_divergence_bps TEXT NOT NULL,
  fee_divergence_bps TEXT NOT NULL,
  latency_divergence_ms INTEGER NOT NULL,
  breached INTEGER NOT NULL CHECK (breached IN (0, 1))
);

CREATE INDEX idx_drift_samples_venue_date ON drift_samples (venue, utc_date);