PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS campaigns (
  id TEXT PRIMARY KEY,
  fingerprint TEXT NOT NULL,
  semantic_fingerprint TEXT NOT NULL,
  environment_key TEXT NOT NULL,
  phase TEXT NOT NULL,
  status TEXT NOT NULL,
  metadata_json TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS observations (
  campaign_id TEXT NOT NULL REFERENCES campaigns(id) ON DELETE CASCADE,
  test_key TEXT NOT NULL,
  outcome TEXT NOT NULL,
  duration_ms INTEGER NOT NULL,
  instrumented_duration_ms INTEGER,
  signals_json TEXT NOT NULL,
  diagnostics_path TEXT,
  PRIMARY KEY (campaign_id, test_key)
);

CREATE TABLE IF NOT EXISTS signal_elements (
  campaign_id TEXT NOT NULL REFERENCES campaigns(id) ON DELETE CASCADE,
  family TEXT NOT NULL,
  element_id INTEGER NOT NULL,
  canonical_key TEXT NOT NULL,
  display_json TEXT NOT NULL,
  PRIMARY KEY (campaign_id, family, element_id),
  UNIQUE (campaign_id, family, canonical_key)
);

CREATE TABLE IF NOT EXISTS mutants (
  campaign_id TEXT NOT NULL REFERENCES campaigns(id) ON DELETE CASCADE,
  mutant_id TEXT NOT NULL,
  file TEXT NOT NULL,
  start_line INTEGER NOT NULL,
  start_col INTEGER NOT NULL,
  end_line INTEGER NOT NULL,
  end_col INTEGER NOT NULL,
  genre TEXT NOT NULL,
  diff TEXT NOT NULL,
  PRIMARY KEY (campaign_id, mutant_id)
);

CREATE TABLE IF NOT EXISTS mutant_results (
  campaign_id TEXT NOT NULL,
  mutant_id TEXT NOT NULL,
  test_key TEXT NOT NULL,
  outcome TEXT NOT NULL,
  PRIMARY KEY (campaign_id, mutant_id, test_key),
  FOREIGN KEY (campaign_id, mutant_id) REFERENCES mutants(campaign_id, mutant_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS mutant_results_campaign ON mutant_results(campaign_id);

CREATE INDEX IF NOT EXISTS observations_test_key ON observations(test_key);
CREATE INDEX IF NOT EXISTS campaigns_fingerprint ON campaigns(fingerprint, updated_at);
CREATE INDEX IF NOT EXISTS campaigns_history_lookup
  ON campaigns(semantic_fingerprint, environment_key, updated_at);
