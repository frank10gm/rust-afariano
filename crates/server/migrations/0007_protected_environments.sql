-- GitLab's protected environments, a minimal subset: a job whose `environment` matches
-- `name` (the name as written in .gitlab-ci.yml, or a pattern with `*`) is played,
-- retried, or started for someone only if that account is one of the entry's deployers.
-- Administrators and maintainers are deployers only when listed. New tables only:
-- existing rows are untouched, and a repository without entries behaves as before.
CREATE TABLE protected_environments (
    id         BIGSERIAL PRIMARY KEY,
    repo_id    BIGINT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (repo_id, name)
);

-- An entry whose deployers are all gone (accounts deleted) lets nobody deploy.
CREATE TABLE protected_environment_deployers (
    environment_id BIGINT NOT NULL REFERENCES protected_environments(id) ON DELETE CASCADE,
    user_id        BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    PRIMARY KEY (environment_id, user_id)
);
CREATE INDEX protected_environment_deployers_user ON protected_environment_deployers (user_id);
