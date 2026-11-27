-- Vacancies created directly on job.koinotinav.tj (no 1F number) are sent to
-- 1F's `siteVacancy` action, which opens a draft for each. The 1F task number
-- it answers with is then written to the site vacancy as its `external_id`.
-- One row per site vacancy that was ever sent.
CREATE TABLE IF NOT EXISTS site_vacancies_onef (
    site_vacancy_id  BIGINT PRIMARY KEY,
    title            TEXT NOT NULL DEFAULT '',
    onef_task_id     BIGINT,
    -- `created` or `exists`, as 1F answered.
    onef_status      TEXT,
    sent_at          TIMESTAMPTZ,
    attempts         INTEGER NOT NULL DEFAULT 0,
    linked_at        TIMESTAMPTZ,
    link_attempts    INTEGER NOT NULL DEFAULT 0,
    last_attempt_at  TIMESTAMPTZ,
    last_error       TEXT,
    first_seen_at    TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
