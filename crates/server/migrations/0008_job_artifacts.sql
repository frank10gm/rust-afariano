-- Job artifacts (GitLab's `artifacts:`): one gzip-compressed tar per job, stored under the
-- data directory as `artifacts/<file>`, a name the server picks. Who may download it is
-- `access` (from the job's `artifacts:access`); jobs of the same pipeline that depend on
-- it always may. New tables and a new column only: nothing existing changes.
CREATE TABLE job_artifacts (
    job_id         BIGINT PRIMARY KEY REFERENCES jobs(id) ON DELETE CASCADE,
    file           TEXT NOT NULL,
    -- Name for downloads: `artifacts:name` made safe, plus `.tar.gz`.
    filename       TEXT NOT NULL,
    size           BIGINT NOT NULL,
    -- SHA-256 of the archive, lowercase hex; runners check it before extracting.
    sha256         TEXT NOT NULL,
    access         TEXT NOT NULL CHECK (access IN ('all', 'developer', 'maintainer', 'none')),
    -- NULL: kept until deleted (`expire_in: never`).
    expire_at      TIMESTAMPTZ,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- The file is gone (expired, or deleted by a maintainer). The row stays, so a job
    -- that depends on these artifacts fails instead of running without them; it goes
    -- with its job (pipeline, repository).
    deleted_at     TIMESTAMPTZ,
    deleted_reason TEXT CHECK (deleted_reason IN ('expired', 'deleted'))
);
CREATE INDEX job_artifacts_expiring ON job_artifacts (expire_at) WHERE deleted_at IS NULL AND expire_at IS NOT NULL;

-- What a runner said it can do (`features` of its requests, e.g. `artifacts`). Runners
-- from before artifacts say nothing, and get no job that uploads or downloads artifacts.
ALTER TABLE runners ADD COLUMN features TEXT[] NOT NULL DEFAULT '{}';
