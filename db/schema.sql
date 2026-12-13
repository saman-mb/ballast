-- Ballast audit log (placeholder).
-- The engine does not open this database yet. Decimal amounts are TEXT so
-- the log does not store binary floating point. Timestamps are UTC ISO-8601.

PRAGMA foreign_keys = ON;
PRAGMA user_version = 1;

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
  gbp_fx_source TEXT,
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
