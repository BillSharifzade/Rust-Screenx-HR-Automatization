-- The city and "about" text an applicant typed into the job site form, kept per
-- application. They used to be read from candidates.profile_data, which only
-- holds them when the application created the candidate: an applicant matched
-- to an existing candidate (e.g. one who first came through the bot) reached 1F
-- without them.
ALTER TABLE koinotinav_applications
    ADD COLUMN IF NOT EXISTS city       TEXT,
    ADD COLUMN IF NOT EXISTS about      TEXT,
    -- FALSE for rows imported before this migration: the importer re-reads
    -- their form from the board once, then sets it.
    ADD COLUMN IF NOT EXISTS form_saved BOOLEAN NOT NULL DEFAULT FALSE;
