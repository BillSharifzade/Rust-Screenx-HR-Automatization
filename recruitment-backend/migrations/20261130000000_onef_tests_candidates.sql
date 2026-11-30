-- Tests are now written in 1F (SurveyJS) and imported here; candidates can be
-- entered by HR in 1F; the AI reads each CV into a structured profile and
-- ranks candidates for a 1F vacancy.

-- Tests imported from 1F. `source = 'onef'` marks them read-only in the admin
-- panel; `external_id` is 1F's test card number, `version` its current version.
ALTER TABLE tests ADD COLUMN IF NOT EXISTS source TEXT;
ALTER TABLE tests ADD COLUMN IF NOT EXISTS version INTEGER NOT NULL DEFAULT 1;
ALTER TABLE tests ADD COLUMN IF NOT EXISTS survey JSONB;
CREATE UNIQUE INDEX IF NOT EXISTS tests_onef_external_id
    ON tests (external_id) WHERE source = 'onef';

-- Every imported version, so an attempt made on an older one is checked
-- against the questions it was taken with.
CREATE TABLE IF NOT EXISTS test_versions (
    test_id       UUID NOT NULL REFERENCES tests(id) ON DELETE CASCADE,
    version       INTEGER NOT NULL,
    questions     JSONB NOT NULL,
    survey        JSONB,
    passing_score DECIMAL(5,2) NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (test_id, version)
);

-- Attempts: where the test was taken, on which version, and the AI check that
-- grades open answers and writes the analysis sent to 1F.
ALTER TABLE test_attempts ADD COLUMN IF NOT EXISTS external_attempt_id TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS test_attempts_external_attempt_id
    ON test_attempts (external_attempt_id) WHERE external_attempt_id IS NOT NULL;
-- telegram | office | paper
ALTER TABLE test_attempts ADD COLUMN IF NOT EXISTS channel TEXT NOT NULL DEFAULT 'telegram';
ALTER TABLE test_attempts ADD COLUMN IF NOT EXISTS test_version INTEGER;
-- NULL = never submitted; pending → done | failed
ALTER TABLE test_attempts ADD COLUMN IF NOT EXISTS check_status TEXT;
ALTER TABLE test_attempts ADD COLUMN IF NOT EXISTS check_attempts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE test_attempts ADD COLUMN IF NOT EXISTS check_error TEXT;
ALTER TABLE test_attempts ADD COLUMN IF NOT EXISTS check_after TIMESTAMPTZ;
ALTER TABLE test_attempts ADD COLUMN IF NOT EXISTS analysis TEXT;
ALTER TABLE test_attempts ADD COLUMN IF NOT EXISTS checked_at TIMESTAMPTZ;
CREATE INDEX IF NOT EXISTS test_attempts_check_pending
    ON test_attempts (check_after) WHERE check_status = 'pending';

-- Candidates HR enters in 1F (from e-mail): 1F's card number and the source.
-- `source` is set for those (3); bot (1) and job site (2) candidates are told
-- apart from their other fields.
ALTER TABLE candidates ADD COLUMN IF NOT EXISTS onef_external_id TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS candidates_onef_external_id
    ON candidates (onef_external_id) WHERE onef_external_id IS NOT NULL;
ALTER TABLE candidates ADD COLUMN IF NOT EXISTS source SMALLINT;

-- The AI's structured reading of a candidate's current CV.
CREATE TABLE IF NOT EXISTS candidate_ai_profiles (
    candidate_id  UUID PRIMARY KEY REFERENCES candidates(id) ON DELETE CASCADE,
    -- The CV this profile was read from; a newer CV makes it stale.
    cv_url        TEXT NOT NULL,
    -- processing | ready | failed
    status        TEXT NOT NULL,
    profile       JSONB,
    error         TEXT,
    attempts      INTEGER NOT NULL DEFAULT 0,
    retry_after   TIMESTAMPTZ,
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- Candidates ranked for a 1F vacancy; reused while neither the vacancy nor the
-- pool of candidates changed.
CREATE TABLE IF NOT EXISTS vacancy_candidate_matches (
    vacancy_id_1f TEXT NOT NULL,
    scope         TEXT NOT NULL,
    fingerprint   TEXT NOT NULL,
    result        JSONB NOT NULL,
    generated_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (vacancy_id_1f, scope)
);
