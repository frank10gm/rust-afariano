# JSON API

Every call takes a personal access token: `Authorization: Bearer rfp_…`. Create
one under *SSH keys and tokens* in the web UI, or, as an administrator, for a
service account with `POST /api/v1/users/{user}/tokens`.

A running job can also call `POST …/pipelines` and `GET …/pipelines/{iid}` of its own
repository with its `CI_JOB_TOKEN` (see *Pipelines and jobs*).

The token acts as its account, with the same rules as the web UI:

- **Repository** calls need a role in that repository: *read*, *write* or
  *maintain* (administrators have *maintain* everywhere). Without any role the
  answer is `404`, like a missing repository; with too low a role it is `403`.
- **User and runner** calls, and creating repositories, are for administrators.

Bodies are JSON (`Content-Type: application/json`). Errors are
`{"message": "…"}` with a `4xx`/`5xx` status. `{user}` in a path is an account id
or its email.

```sh
API=https://git.example.com/api/v1
auth=(-H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json")
```

## Repositories

| Call | Role | Body / answer |
|---|---|---|
| `POST /repos` | admin | `{"namespace", "name", "description"?, "default_branch"?, "protected_branches"?: [..], "pipelines_on_push"?, "mirror"?}` → `201` repository; `mirror` as in `PUT …/mirror` below |
| `GET /repos/{ns}/{name}` | read | repository |
| `PATCH /repos/{ns}/{name}` | maintain | any of `description`, `default_branch`, `protected_branches` (list, replaces), `pipelines_on_push`, `prevent_outdated_deploys`, `list_shows_variables`, `pipeline_variables`, `job_token_pipelines` → repository |

A repository is `{"path", "description", "default_branch", "protected_branches",
"pipelines_on_push", "prevent_outdated_deploys", "list_shows_variables",
"pipeline_variables", "job_token_pipelines", "mirror_url", "role", "web_url",
"http_url", "ssh_url"}`, where `role` is the caller's and `mirror_url` is `null`
unless the repository is a pull mirror.

`pipeline_variables` says which variables a pipeline may be started with (`POST
…/pipelines`, *Run pipeline*, and a job's `CI_JOB_TOKEN`), like GitLab's *Minimum role to
use pipeline variables*:

- `any` (default): any name but the predefined ones (`CI`, `CI_…`, `GITLAB_…`).
- `declared`: only the top-level `.gitlab-ci.yml` variables that have a `description`
  (those *Run pipeline* offers), read from the commit the pipeline will run; for one with
  `options`, a value among them.
- `none`: no variables at all.

Anything else in a `PATCH` is `400`. `job_token_pipelines` (default `true`): `false`
refuses pipelines started with a job token (`403`). Pipelines already started keep
running, except that when a runner would take one of their jobs, it fails instead if its
pipeline was started with variables `pipeline_variables` no longer accepts
(`failure_reason` `run_variables_not_accepted`), or by a job while `job_token_pipelines` is
now off (`job_token_pipelines_disabled`).

```sh
curl "${auth[@]}" -X PATCH $API/repos/acme/site -d '{"pipeline_variables": "declared",
  "job_token_pipelines": false}'
```

```sh
curl "${auth[@]}" -X POST $API/repos -d '{"namespace": "acme", "name": "site",
  "protected_branches": ["main", "staging"], "pipelines_on_push": false}'
```

## Pull mirrors

A mirror copies a repository from another server and refuses pushes (README,
*Code that lives elsewhere*). On a mirror, `POST …/pipelines` fetches the upstream
first; if that fails, nothing starts and the answer is `502`.

| Call | Role | Body / answer |
|---|---|---|
| `GET /repos/{ns}/{name}/mirror` | maintain | mirror |
| `PUT /repos/{ns}/{name}/mirror` | maintain (admin to set or change `url`) | `{"url", "branches"?, "https_token"?, "status_token"?}` → mirror. Makes the repository a mirror, or changes its settings. A token left out stays; `""` removes it |
| `DELETE /repos/{ns}/{name}/mirror` | admin | `204`: an ordinary repository again, its content kept |
| `POST /repos/{ns}/{name}/mirror/sync` | write | fetches now → `{"changed", "synced_at"}`, or `502 {"message"}` with git's error and a hint |
| `POST /repos/{ns}/{name}/mirror/secret` | maintain | a new webhook secret → `{"webhook_secret"}` |
| `POST /repos/{ns}/{name}/mirror/hook` | none: signed | the upstream's webhook → `202`. Needs GitHub's `X-Hub-Signature-256` or Bitbucket's `X-Hub-Signature` (`sha256=` HMAC of the body with the secret) or GitLab's `X-Gitlab-Token`; every refusal is `404` |

A mirror is `{"url", "upstream", "ssh_public_key", "host_keys", "branches",
"has_https_token", "synced_at", "checked_at", "error", "webhook_url",
"webhook_secret", "hook_at", "hook_error", "forge", "has_status_token",
"status_at", "status_error"}`. `ssh_public_key` (SSH URLs only) goes on the
upstream as a read-only deploy key or access key; `forge` is `GitHub`, `Bitbucket`
or `null` (no commit statuses); `error`, `hook_error` and `status_error` say why
the last sync, webhook call or status update failed.

```sh
curl "${auth[@]}" -X POST $API/repos -d '{"namespace": "devops", "name": "app",
  "mirror": {"url": "git@bitbucket.org:team/app.git", "branches": "main, release/*"}}'
curl -s "${auth[@]}" $API/repos/devops/app/mirror | jq -r .ssh_public_key   # add it on Bitbucket
curl "${auth[@]}" -X POST $API/repos/devops/app/mirror/sync
```

## Members

| Call | Role | Body / answer |
|---|---|---|
| `GET /repos/{ns}/{name}/members` | maintain | `[{"user_id", "email", "name", "role", "admin"}]` |
| `PUT /repos/{ns}/{name}/members/{user}` | maintain | `{"role": "read" \| "write" \| "maintain"}` → member (adds, or changes the role) |
| `DELETE /repos/{ns}/{name}/members/{user}` | maintain | `204`, `404` if not a member |

## CI/CD variables

| Call | Role | Body / answer |
|---|---|---|
| `GET /repos/{ns}/{name}/variables` | maintain | `[{"key", "environment_scope", "file", "protected", "masked"}]`, never values |
| `PUT /repos/{ns}/{name}/variables/{key}` | maintain | `{"value", "file"?, "protected"?, "masked"?, "environment_scope"?}` → `204` (creates, or replaces the same key and scope) |
| `DELETE /repos/{ns}/{name}/variables/{key}?environment_scope=…` | maintain | `204`; scope defaults to `*` |

Values cannot be read back through the API; maintainers can see them in the web UI.

## Protected environments

Deployments to these environments are for the people listed, like GitLab's protected
environments (or Jenkins' `input submitter`). *Settings → Protected environments* in the
web UI does the same.

| Call | Role | Body / answer |
|---|---|---|
| `GET /repos/{ns}/{name}/protected_environments` | maintain | `[{"name", "deployers": ["ana@example.com", …]}]` |
| `PUT /repos/{ns}/{name}/protected_environments/{env}` | maintain | `{"deployers": ["ana@example.com", …]}` → `{"name", "deployers"}`; protects `{env}`, or replaces its deployers |
| `DELETE /repos/{ns}/{name}/protected_environments/{env}` | maintain | `204`, `404` if it was not protected |

`{env}` is an environment name as written in `.gitlab-ci.yml`, variables not expanded
(`production`, `review/$CI_COMMIT_REF_SLUG`), or a pattern with `*` (`review/*`); send `/`
as is or as `%2F`. Deployers are account emails (or ids): at least one, each an existing
account that is not disabled. They also need *write* access to run or retry jobs.

A job whose `environment` matches an entry:

- **is played or retried** (`POST …/jobs/{id}/play`, `…/retry`) only by a deployer;
  anyone else gets `403 {"message"}`, administrators and maintainers included.
  `POST …/pipelines/{iid}/retry` is refused the same way, retrying nothing, when one of
  the jobs it would retry is such a job.
- **when it starts on its own** (not manual), runs only if the person it runs for is a
  deployer; otherwise it fails with `failure_reason` `protected_environment`, with a
  note in its log, and a deployer can retry it. The person it runs for is who played or
  retried it; for a job that waits on a job someone retried (by `needs`, else by stage),
  who retried; otherwise who started the pipeline in the web UI or through the API (an
  account deleted since may deploy nowhere). Pipelines started by a push or a mirror
  sync (`source` `push`) are not held back: who can push decides there.
- With several matching entries, a deployer must be listed in each.

A job's `GITLAB_USER_*` variables describe who played or retried it (or retried a job
it waits on, as above), else who started or pushed its pipeline; manual jobs get
`CI_JOB_MANUAL=true`.

```sh
curl "${auth[@]}" -X PUT $API/repos/acme/site/protected_environments/production \
  -d '{"deployers": ["ana@example.com", "bob@example.com"]}'
curl "${auth[@]}" -X PUT "$API/repos/acme/site/protected_environments/review%2F*" -d '{"deployers": ["ana@example.com"]}'
```

## Pipelines and jobs

| Call | Role | Body / answer |
|---|---|---|
| `POST /repos/{ns}/{name}/pipelines` | write | `{"ref", "variables"?: [{"key", "value", "secret"?}]}` → `201 {"iid", "web_url"}`; `400` for a key named like a predefined variable (`CI`, `CI_…`, `GITLAB_…`), or one the repository's `pipeline_variables` does not accept (the message names the keys, never values; nothing starts); `403` with a job token when `job_token_pipelines` is off. `"secret": true` (a single line of 8 characters or more; spaces around it are removed) stores the value encrypted, masks it in job logs, never returns or shows it, and removes it once every job of the pipeline is finished or `RUST_AFARIANO_SECRET_RUN_VARIABLES_TTL_HOURS` after it started (see below) |
| `GET /repos/{ns}/{name}/pipelines/{iid}` | read | pipeline |
| `POST /repos/{ns}/{name}/pipelines/{iid}/retry` | write | retries failed and canceled jobs → pipeline; `403` if one deploys to a protected environment the caller may not deploy to; `409` once its secret run variables were removed |
| `POST /repos/{ns}/{name}/pipelines/{iid}/cancel` | write | → pipeline |
| `GET /repos/{ns}/{name}/jobs/{id}/log` | read | plain text, colours removed; header `X-Job-Status` |
| `POST /repos/{ns}/{name}/jobs/{id}/play` | write | starts a manual job → job; protected environment: deployers only (`403`); `409` once the pipeline's secret run variables were removed |
| `POST /repos/{ns}/{name}/jobs/{id}/retry` | write | → the new job; protected environment: deployers only (`403`); `409` once the pipeline's secret run variables were removed |
| `POST /repos/{ns}/{name}/jobs/{id}/cancel` | write | → job |
| `GET /repos/{ns}/{name}/jobs/{id}/artifacts` | read, and what the job's `artifacts:access` asks | the archive (`application/gzip`, a `.tar.gz` attachment); `403` when `access` keeps the caller out (`none`: everyone, administrators included), `404` when the job kept none, `410` once expired or deleted |
| `DELETE /repos/{ns}/{name}/jobs/{id}/artifacts` | maintain | `204`; `404` when there are none (left). Jobs that need them fail from then on |

A pipeline is `{"iid", "status", "ref", "sha", "source", "error", "web_url",
"started_by_job", "started_pipelines", "variables": [{"key", "secret", "purged"}], "jobs": [{"id", "name", "stage", "status", "when",
"environment", "failure_reason", "artifacts", "web_url"}]}`; a job answer is `{"id", "name", "status", "web_url"}`.
`variables` are the run variables it was started with: keys and flags, never values;
`purged` is `true` for a secret one whose value was removed.
A job's `artifacts` is `null` or `{"size", "created_at", "expire_at", "access", "status"}`,
`expire_at` `null` for `expire_in: never`, `access` one of `all`, `developer`,
`maintainer`, `none`, `status` one of `available`, `expired`, `deleted`.
`started_by_job` is `{"id", "name", "pipeline_iid"}` for a pipeline a job started with
its job token, else `null`; `started_pipelines` lists the `iid`s its own jobs started.
A job's `failure_reason` is `null` or, among others, `outdated_deployment`,
`protected_environment`, `missing_dependency_failure`, `secret_variables_purged`,
`run_variables_not_accepted` or `job_token_pipelines_disabled`: the job did not run
(*Prevent outdated deployment jobs*, *Protected environments* above, the artifacts of a
job it depends on expired or were deleted, its log names that job; its pipeline's secret
run variables had been removed, see below; its pipeline was started with variables
`pipeline_variables` no longer accepts; or a job started its pipeline and
`job_token_pipelines` has been turned off since).

**Secret run variables** live only as long as the pipeline needs them. They are stored
encrypted and removed as soon as every job of the pipeline is finished (`success`,
`failed`, `canceled` or `skipped`, retried runs aside), or, for a pipeline still waiting
(on a manual job, say), `RUST_AFARIANO_SECRET_RUN_VARIABLES_TTL_HOURS` (default 24) after
it started. A pipeline that only has a manual job that may fail left reads `success`
but keeps them, since that job can still be played. Afterwards `play` and `retry` (of a
job or of the pipeline) answer `409` with the names of the removed variables, and a job
already queued fails with `secret_variables_purged` when a runner would take it: nothing
runs with an empty value in place of a removed one. Run a new pipeline instead.

**Artifacts** are for jobs first: a job downloads those of the jobs it depends on with
its own token through the runner API below, people only as `artifacts:access` allows.
Downloads are never cached (`Cache-Control: private, no-store`) and always attachments.
Nothing lists an archive's files: download it and use `tar -tzf`.

```sh
curl -sf -H "Authorization: Bearer $TOKEN" -o plan.tar.gz $API/repos/acme/infra/jobs/42/artifacts
curl -sf -H "Authorization: Bearer $TOKEN" -X DELETE $API/repos/acme/infra/jobs/42/artifacts
```

**From a job.** A job can start a pipeline with `Authorization: Bearer $CI_JOB_TOKEN`
instead of a personal access token, and read its repository's pipelines the same way.
The new pipeline has `source` `api`, runs as the account the job runs for (who played or
retried it, or retried a job it waits on, else who started the job's pipeline; none for a
job of a push pipeline from a mirror), and its pages say *Started by `<job>` in #`<iid>`*. Protected environments treat
that account as the pipeline's creator, so a job started by someone who may not deploy
does not deploy through a pipeline it starts. The token works only while
the job runs and only for its own repository; it starts pipelines only on the job's own
`ref` (`400` otherwise), so they see no variables the job's pipeline could not, and a
pipeline started this way cannot start another (`400`), so jobs cannot loop. Its
variables are held to the repository's `pipeline_variables` like any other, and a
repository with `job_token_pipelines` off refuses such calls (`403`), and fails the jobs
of pipelines started that way before it was turned off: code a job runs (a dependency it
installs) could otherwise start a pipeline that receives the protected variables of the
job's branch or tag. A typical use: a push pipeline whose only job
decides whether to release, then starts the release pipeline:

```sh
curl -s -X POST -H "Authorization: Bearer $CI_JOB_TOKEN" -H "Content-Type: application/json" \
  -d "{\"ref\": \"$CI_COMMIT_REF_NAME\"}" "$CI_SERVER_URL/api/v1/repos/$CI_PROJECT_PATH/pipelines"
```

```sh
iid=$(curl -s "${auth[@]}" -X POST $API/repos/acme/site/pipelines -d '{"ref": "staging"}' | jq .iid)
curl -s "${auth[@]}" $API/repos/acme/site/pipelines/$iid | jq '.status, .jobs'
curl -s "${auth[@]}" $API/repos/acme/site/jobs/42/log
```

## Users (administrators)

| Call | Body / answer |
|---|---|
| `GET /users` | `[{"id", "email", "name", "admin", "disabled"}]` |
| `POST /users` | `{"email", "name"?, "password"?, "admin"?}` → `201` user. Without a password the account signs in through SSO only, or not at all (a service account) |
| `POST /users/{user}/tokens` | `{"name", "expires_days"?}` → `201 {"user_id", "email", "name", "token"}`, the token shown once |

Tokens for another administrator are refused: they create their own. Each token
created for someone else is logged (`access token created for another account`).

A service account for a sync job, with access to one repository only:

```sh
curl "${auth[@]}" -X POST $API/users -d '{"email": "sync@example.com", "name": "Sync"}'
curl "${auth[@]}" -X PUT $API/repos/acme/site/members/sync@example.com -d '{"role": "write"}'
curl "${auth[@]}" -X POST $API/users/sync@example.com/tokens -d '{"name": "sync job"}'
```

## Runners (administrators)

| Call | Body / answer |
|---|---|
| `GET /runners` | `[runner]` |
| `POST /runners` | `{"name", "tags"?, "run_untagged"?}` → `201 {"id", "token"}`, the token shown once |
| `PATCH /runners/{id}` | any of `tags` (replaces the list), `run_untagged`, `paused` → runner |

A runner is `{"id", "name", "tags", "run_untagged", "paused", "online",
"contacted_at", "hostname", "platform", "executor", "version", "features"}`; `features`
is what it said it supports (`["artifacts"]` from this version on, `[]` for older
runners, which get no job that uploads or downloads artifacts).

## Runner API (for runners)

Runners use `/api/v1/runner/…` with their runner token (`rfr_…`) to ask for jobs, and
with each job's token (`rfj_…`, valid only while that job runs) for everything about
that job. The protocol is in `crates/proto`; two calls carry artifacts:

| Call | Token | Body / answer |
|---|---|---|
| `PUT /runner/jobs/{id}/artifacts` | job `{id}`'s own | the gzip-compressed tar, streamed (`Content-Type: application/gzip`, `Content-Length` advised) → `201 {"size", "sha256", "expire_at"}`. Replaces an earlier upload of the same job. `400` when the job has no `artifacts:` or the body is not gzip, `401` once the job is over, `403` with another job's token, `413` beyond `RUST_AFARIANO_ARTIFACTS_MAX_SIZE_MB` (checked from `Content-Length` and again while streaming), `409` while another upload of the same job is under way, `410` once a maintainer deleted the job's artifacts (they stay deleted), `503` when the server is receiving too many uploads (try again). An upload must finish within 30 minutes and never pause for 5 |
| `GET /runner/jobs/{id}/artifacts` | a running job that depends on job `{id}` | the archive; `404` for a job of another pipeline or repository or one it does not depend on (as if there were none), `410` with the reason once expired or deleted, `401` for a finished or unknown token |

A runner says what it supports in the `features` of its requests (`RunnerHello`):
without `"artifacts"` it is never given a job that keeps artifacts or downloads some.

A job's `git` says whether its branch or tag is protected (`ref_protected`) and which
repository it is (`project_id`), both from 0.11.0 on: runners reuse a checkout only for
the next job of the same repository and protection, and go by these fields, never by
`CI_COMMIT_REF_PROTECTED` or `CI_PROJECT_ID` (which `.gitlab-ci.yml` can set).
