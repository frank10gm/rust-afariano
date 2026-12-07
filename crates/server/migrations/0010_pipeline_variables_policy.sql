-- Who may give variables when starting a pipeline (GitLab's "Minimum role to use pipeline
-- variables", "No one allowed" included): 'any' (as before), 'declared' (only the top-level
-- `.gitlab-ci.yml` variables with a `description`, those *Run pipeline* shows), 'none'.
-- And whether a job may start a pipeline of this repository with its CI_JOB_TOKEN (as
-- before by default). New columns only: existing repositories behave as before.
ALTER TABLE repos ADD COLUMN pipeline_variables TEXT NOT NULL DEFAULT 'any'
    CHECK (pipeline_variables IN ('any', 'declared', 'none'));
ALTER TABLE repos ADD COLUMN job_token_pipelines BOOLEAN NOT NULL DEFAULT TRUE;
