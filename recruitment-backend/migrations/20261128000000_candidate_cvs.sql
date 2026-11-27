-- Every CV a candidate uploaded, through the bot or with a job site
-- application. The newest upload is the current CV: `candidates.cv_url` always
-- points at it, and it is the one sent to 1F and graded. Older ones stay here.
CREATE TABLE IF NOT EXISTS candidate_cvs (
    id              BIGSERIAL PRIMARY KEY,
    candidate_id    UUID NOT NULL REFERENCES candidates(id) ON DELETE CASCADE,
    cv_url          TEXT NOT NULL,
    file_name       TEXT,
    -- `telegram`, `job_site`, or `before_history` for the CV a candidate
    -- already had when versions started being kept.
    source          TEXT NOT NULL,
    -- The job site application the file came with.
    application_id  BIGINT,
    uploaded_at     TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (candidate_id, cv_url)
);

CREATE INDEX IF NOT EXISTS candidate_cvs_newest
    ON candidate_cvs (candidate_id, uploaded_at DESC, id DESC);

-- The CV each candidate has now becomes their first version. When it was
-- uploaded is not recorded anywhere; the last change to the candidate is the
-- closest bound.
INSERT INTO candidate_cvs (candidate_id, cv_url, source, uploaded_at)
SELECT id, cv_url, 'before_history', COALESCE(updated_at, created_at, NOW())
FROM candidates
WHERE cv_url IS NOT NULL AND btrim(cv_url) <> ''
ON CONFLICT (candidate_id, cv_url) DO NOTHING;
