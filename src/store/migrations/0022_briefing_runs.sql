-- One attempt per date. A replacement gets a new rowid, so the unfiltered
-- progress endpoint can still return the most recently started attempt.
CREATE TABLE sin90_briefing_runs (
    date TEXT PRIMARY KEY,
    run_id TEXT NOT NULL UNIQUE,
    stage TEXT NOT NULL CHECK (stage IN ('fetching','distilling','done','failed','cancelled')),
    started_ms INTEGER NOT NULL,
    stage_ms INTEGER NOT NULL,
    total INTEGER,
    by_domain TEXT NOT NULL DEFAULT '[]',
    missing TEXT NOT NULL DEFAULT '[]',
    error TEXT
);
