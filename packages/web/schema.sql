-- SummonGhost optional account, synced machine list, For you memory state,
-- subscription & legacy credit ledger, API keys, and ephemeral L4 runs.
-- Conversations and push keys are never stored here; they stay on the user's devices.

CREATE TABLE IF NOT EXISTS users (
  id TEXT PRIMARY KEY,
  google_sub TEXT NOT NULL UNIQUE,
  email TEXT NOT NULL,
  name TEXT NOT NULL DEFAULT '',
  credit_cents INTEGER NOT NULL DEFAULT 0,
  first_awakening_used INTEGER NOT NULL DEFAULT 0,
  stripe_customer_id TEXT NOT NULL DEFAULT '',
  stripe_subscription_id TEXT NOT NULL DEFAULT '',
  subscription_plan TEXT NOT NULL DEFAULT '',
  subscription_status TEXT NOT NULL DEFAULT '',
  subscription_period_end INTEGER NOT NULL DEFAULT 0,
  update_overnight INTEGER NOT NULL DEFAULT 1,
  memory_summary_json TEXT NOT NULL DEFAULT '{}',
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_users_stripe_customer ON users(stripe_customer_id);
CREATE INDEX IF NOT EXISTS idx_users_stripe_subscription ON users(stripe_subscription_id);

CREATE TABLE IF NOT EXISTS sessions (
  id_hash TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  expires_at INTEGER NOT NULL,
  created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_sessions_user ON sessions(user_id);
CREATE INDEX IF NOT EXISTS idx_sessions_expires ON sessions(expires_at);

CREATE TABLE IF NOT EXISTS api_keys (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  prefix TEXT NOT NULL,
  key_hash TEXT NOT NULL UNIQUE,
  last_used_at INTEGER,
  created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_api_keys_user ON api_keys(user_id, created_at DESC);

CREATE TABLE IF NOT EXISTS credit_ledger (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  amount_cents INTEGER NOT NULL,
  balance_after_cents INTEGER NOT NULL,
  run_id TEXT NOT NULL DEFAULT '',
  external_ref TEXT UNIQUE,
  note TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_credit_ledger_user ON credit_ledger(user_id, created_at DESC);

CREATE TABLE IF NOT EXISTS user_machines (
  user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
  machines_json TEXT NOT NULL,
  forgotten_json TEXT NOT NULL,
  updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS training_runs (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  label TEXT NOT NULL DEFAULT '',
  target_model TEXT NOT NULL,
  base_model TEXT NOT NULL,
  base_revision TEXT NOT NULL DEFAULT '538d9c86bae4a89ed9b413226da9ce9cedd714b6',
  quantization TEXT NOT NULL DEFAULT 'Q8_0',
  gpu_tier TEXT NOT NULL DEFAULT 'l4-spot',
  epochs INTEGER NOT NULL DEFAULT 3,
  parent_run_id TEXT NOT NULL DEFAULT '',
  gcp_project TEXT NOT NULL DEFAULT '',
  gcp_zone TEXT NOT NULL DEFAULT '',
  gcp_vm_name TEXT NOT NULL DEFAULT '',
  status TEXT NOT NULL,
  progress_pct INTEGER NOT NULL DEFAULT 0,
  stage_text TEXT NOT NULL DEFAULT '',
  shard_key TEXT NOT NULL DEFAULT '',
  shard_rows INTEGER NOT NULL DEFAULT 0,
  distinct_rows INTEGER NOT NULL DEFAULT 0,
  shard_bytes INTEGER NOT NULL DEFAULT 0,
  estimated_tokens INTEGER NOT NULL DEFAULT 0,
  actual_tokens INTEGER NOT NULL DEFAULT 0,
  rate_cents_per_m INTEGER NOT NULL DEFAULT 0,
  reserved_cents INTEGER NOT NULL DEFAULT 0,
  billed_cents INTEGER NOT NULL DEFAULT 0,
  billing_mode TEXT NOT NULL DEFAULT 'credits',
  is_house INTEGER NOT NULL DEFAULT 0,
  settled_at INTEGER,
  promotion_passed INTEGER,
  artifact_key TEXT NOT NULL DEFAULT '',
  artifact_bytes INTEGER NOT NULL DEFAULT 0,
  artifact_sha256 TEXT NOT NULL DEFAULT '',
  artifact_filename TEXT NOT NULL DEFAULT '',
  checkpoint_key TEXT NOT NULL DEFAULT '',
  checkpoint_bytes INTEGER NOT NULL DEFAULT 0,
  report_json TEXT NOT NULL DEFAULT '',
  error_text TEXT NOT NULL DEFAULT '',
  run_token_hash TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  finished_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_training_runs_user ON training_runs(user_id, created_at DESC);

CREATE TABLE IF NOT EXISTS training_events (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  run_id TEXT NOT NULL REFERENCES training_runs(id) ON DELETE CASCADE,
  level TEXT NOT NULL DEFAULT 'info',
  message TEXT NOT NULL,
  created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_training_events_run ON training_events(run_id, id DESC);
