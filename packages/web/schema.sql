-- SummonGhost optional account, synced machine list, and Google Cloud training runs.
-- Conversations and push keys are never stored here; they stay on the user's devices.

CREATE TABLE IF NOT EXISTS users (
  id TEXT PRIMARY KEY,
  google_sub TEXT NOT NULL UNIQUE,
  email TEXT NOT NULL,
  name TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS sessions (
  id_hash TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  expires_at INTEGER NOT NULL,
  created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_sessions_user ON sessions(user_id);
CREATE INDEX IF NOT EXISTS idx_sessions_expires ON sessions(expires_at);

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
  quantization TEXT NOT NULL DEFAULT 'Q8_0',
  gpu_tier TEXT NOT NULL DEFAULT 'l4-spot',
  gcp_project TEXT NOT NULL DEFAULT '',
  gcp_zone TEXT NOT NULL DEFAULT '',
  gcp_vm_name TEXT NOT NULL DEFAULT '',
  status TEXT NOT NULL,
  progress_pct INTEGER NOT NULL DEFAULT 0,
  stage_text TEXT NOT NULL DEFAULT '',
  shard_key TEXT NOT NULL DEFAULT '',
  shard_rows INTEGER NOT NULL DEFAULT 0,
  shard_bytes INTEGER NOT NULL DEFAULT 0,
  artifact_key TEXT NOT NULL DEFAULT '',
  artifact_bytes INTEGER NOT NULL DEFAULT 0,
  artifact_sha256 TEXT NOT NULL DEFAULT '',
  artifact_filename TEXT NOT NULL DEFAULT '',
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
