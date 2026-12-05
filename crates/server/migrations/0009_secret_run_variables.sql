-- Secret run variables (given when a pipeline is started and marked secret) are stored
-- encrypted in `pipelines.variables` (an `enc` entry instead of `value`) and removed once
-- the pipeline is finished or older than RUST_AFARIANO_SECRET_RUN_VARIABLES_TTL_HOURS:
-- the entry keeps its key, with `"purged": true`. TRUE while a pipeline still holds
-- encrypted values to remove, so the background task looks only at those. A new column
-- only: existing rows are not changed here (the server encrypts the plain text secret
-- values of earlier versions at startup, see run_vars.rs).
ALTER TABLE pipelines ADD COLUMN holds_secrets BOOLEAN NOT NULL DEFAULT FALSE;
CREATE INDEX pipelines_holding_secrets ON pipelines (created_at) WHERE holds_secrets;
