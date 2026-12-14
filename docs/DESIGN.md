# rust-afariano design

Git hosting + CI pipelines, nothing else. Target: the server stays under
**200 MB RAM** (container `--memory 200m`) on a 1 GB VM; jobs run elsewhere.

```
 browser ──HTTPS──┐                         ┌── runner (Mac, Linux…) polls ──┐
 git CLI ──HTTPS──┤  nginx-core :443 ──▶ rust-afariano :8080             │
 git CLI ──SSH :2222──────────────────▶ rust-afariano :2222             │
                                          │   Postgres                     │
                                          │   data dir: repos/ logs/       │
                                          └──────── /api/v1/runner/* ◀────┘
```

## Crates

| Crate | What |
|---|---|
| `rust-afariano-proto` | runner ⇄ server JSON types (`crates/proto/src/lib.rs` is the contract) |
| `rust-afariano-ci` | `.gitlab-ci.yml` subset → pipeline plan. Pure, no I/O |
| `rust-afariano` | axum web UI + git smart HTTP + russh SSH + runner API + scheduler |
| `rust-afariano-runner` | polls the server, runs jobs with `docker` or `shell` executor |

## Auth

- **Passwords**: Argon2id (19 MiB, 2 passes; at most two hashes at once), 5 failed
  attempts per email per 15 minutes, a dummy hash for unknown emails. The first
  administrator is created through a one-time setup link printed at startup while
  there are no accounts.
- **OpenID Connect**: discovery, authorization code + PKCE (S256) + `state` +
  `nonce`. The ID token comes straight from the token endpoint over TLS, so per
  OIDC Core §3.1.3.7 its signature is not checked; `iss`, `aud`, `exp` and `nonce`
  are. `email_verified: false` is refused. Client authentication:
  `client_secret_basic`, or `client_secret_post` when that is all the provider offers.
- **Rich auth servers** (auth.hartwellbridge.com and compatible): a non-standard
  PKCE login (`/api/request-login`, `/auth/token` with `code_verifier`, a `user`
  object in the answer). Enabled with `RUST_AFARIANO_RICH_AUTH_URL`.
- SSO identities map to accounts by email. Unknown emails get an account only when
  `RUST_AFARIANO_ALLOWED_EMAILS` matches (exact or `*@domain`); the first account
  ever created is an administrator.
- Sessions are random tokens stored hashed in Postgres (30 days by default);
  cookies are `HttpOnly`, `SameSite=Lax`, `Secure` on HTTPS. Cookie-authenticated
  POSTs must carry our own `Origin` (or `Referer`).
- git over HTTPS: basic auth, password = personal access token (`rfp_…`), or job
  token (`rfj_…`, user `rust-afariano-ci`, read-only, only the job's repo, only
  while it runs). With the API, a job token also starts pipelines on its own ref, unless
  the repository's `job_token_pipelines` is off (`403`; the jobs of pipelines started
  that way before it was turned off fail when a runner would take them). Without valid credentials every repository path answers 401.
- git over SSH: public keys added in the UI. Disabled accounts lose web, token and
  SSH access at once.
- Repository access: `repo_members (repo_id, user_id, role)` with `read` < `write` <
  `maintain`; administrators count as `maintain` everywhere without a row. Every
  web page, git service (HTTP and SSH) and API call checks it (`access.rs`). No
  role answers 404, like a missing repository, so names cannot be probed; too low
  a role answers 403. Pushing needs `write`, settings, variables and members
  `maintain`; creating and deleting repositories is for administrators. Jobs of a
  protected environment also need the person to be one of its deployers (below).
- Runners: `rfr_…` token shown once when the runner is created (admins only).
- All tokens are stored as SHA-256. CI/CD variable values are stored encrypted
  with AES-256-GCM (`enc:v1:` + base64(nonce ‖ ciphertext)).

## CI subset (`rust-afariano-ci`)

Supported keywords — exactly what the existing pipelines use, plus a few cheap ones:

- top level: `workflow: {rules}`, `stages`, `variables`, `default`
  (`image`, `services`, `before_script`, `after_script`, `tags`, `timeout`,
  `interruptible`, `artifacts`), and the legacy top-level `image`, `services`,
  `before_script`, `after_script`.
- hidden jobs (`.name`) and `extends` (string or list, recursive, deep-merge of
  maps, later wins, arrays replaced — GitLab semantics); YAML anchors/aliases
  and `<<` merge keys.
- job: `stage` (default `test`), `image` (string or `{name, entrypoint}`),
  `services` (string or `{name, alias, entrypoint, command, variables}`),
  `before_script`/`script`/`after_script` (string or list, nested lists
  flattened), `variables` (scalar or `{value, description, expand}`), `needs`
  (strings or `{job, optional, artifacts}`), `dependencies`, `artifacts` (see
  *Artifacts* below), `rules` (`if`, `when`, `allow_failure`,
  `variables`; `changes`/`exists` → error "not supported"), `only`/`except`
  (refs list incl. `branches`, `tags`, `/regex/`), `when` (`on_success`,
  `on_failure`, `always`, `manual`, `never`), `allow_failure` (bool or
  `{exit_codes}` → bool true), `environment` (string or `{name, url}`),
  `resource_group`, `timeout`, `tags`, `interruptible`, `retry` (int or `{max}`).
- unsupported keys that change behaviour (`include`, `trigger`, `parallel`,
  `cache`, `artifacts:untracked`, `artifacts:reports:dotenv`, …) fail the pipeline
  with a clear message; harmless ones (`coverage`, `description`, `artifacts:expose_as`,
  `artifacts:reports` other than `dotenv`) are ignored.
- `stages` default `[build, test, deploy]`; `.pre` first and `.post` last always exist.
- `rules:if` grammar: `$VAR`, `"str"`/`'str'`, `null`, `/re/flags`, `==`, `!=`,
  `=~`, `!~`, `&&`, `||`, `!`, parentheses. Undefined var = null; `$VAR` alone =
  defined and non-empty. Regex = Rust `regex` (RE2 syntax), flag `i` supported.
- Rule evaluation sees: predefined vars + project/pipeline variables (given by
  the caller) + global YAML variables + the job's YAML variables (caller vars win).
- `workflow:rules`: first match decides; no match → no pipeline; `when: never`
  → no pipeline. No `workflow` → pipeline runs.
- Job `rules`: first matching rule applies its `when` (default `on_success`),
  `allow_failure`, `variables`; no match → job not added. `when: manual` from
  rules defaults `allow_failure: false`; a job-level `when: manual` defaults
  `allow_failure: true` (GitLab semantics).
- Timeouts: `30m`, `1h`, `1h 30m`, `90 minutes`, `2 hours`, `3600` (seconds).

## Scheduling (server)

Job statuses: `created` (waiting on deps) → `pending` (runner may take it) →
`running` → `success`/`failed`/`canceled`; also `skipped`, `manual`.

- deps = `needs` jobs if `needs` is given, else every job in earlier stages.
- deps done when all are terminal, or `manual` with `allow_failure`.
- deps ok when none `failed` without `allow_failure`/`canceled`.
- `on_success`: ok → pending, else skipped. `on_failure`: not ok → pending,
  else skipped. `always` → pending. `manual`: ok → manual, else skipped.
- `resource_group`: at most one running job per (repo, group).
- Assignment: one Postgres advisory lock, job tags ⊆ runner tags, untagged jobs
  only to `run_untagged` runners. Runners long-poll; a `tokio::Notify` wakes them.
- Lost runner: a running job with no log/heartbeat for 10 min fails
  (`runner_system_failure`).

- Prevent outdated deployment jobs (per repository, on by default, like GitLab):
  when a runner would take a job with an `environment`, and a job of a newer
  pipeline already succeeded on that environment, the job fails with
  `outdated_deployment` and a note in its log instead. Retried jobs are exempt
  (rollback); environment names with `$` (review apps) are not compared.
- Protected environments (`protected.rs`, GitLab's, a minimal subset): per repository,
  `protected_environments (repo_id, name)` (a name or a `*` pattern) and
  `protected_environment_deployers (environment_id, user_id)`. A job's `environment`
  (the raw name from the YAML, variables not expanded, as stored in `jobs.environment`)
  is protected when an entry matches; a person may deploy there when every matching
  entry lists them and their account is not disabled. No role is enough on its own.
  - Play and retry (web and API): deployers only, else `403` with the reason; a
    pipeline retry is refused as a whole when one of its failed or canceled jobs is
    protected for the caller. Buttons are disabled (job page) or hidden (graph).
  - Hand-out (`assign`, before the outdated-deployment check): the job runs for
    `jobs.started_by` (who played or retried it) or, for pipelines with `source`
    `web`/`api`, `pipelines.created_by`; if that person may not deploy, the job fails
    with `protected_environment` and a note in its log. Push and mirror pipelines'
    automatic jobs run for nobody and pass, and so do those of a pipeline their jobs
    start with a job token; a `web`/`api` pipeline with neither `created_by` (account
    deleted) nor `parent_job_id` runs for a deleted account, which deploys nowhere.
  - A retry sets `started_by` of every automatic job waiting on the retried one (by
    `needs`, else by stage; brought back from skipped or still `created`) to who
    retried, so a retry by a non-deployer deploys neither for the pipeline's creator nor
    through a pipeline such a job starts. Playing a manual job changes only its own
    `started_by`, as in GitLab.
  - A job-token pipeline's `created_by` is the job's `started_by`, else its pipeline's
    creator.
  - `GITLAB_USER_*` describe `started_by`, else the pipeline's creator; jobs with
    `when: manual` get `CI_JOB_MANUAL=true`.
- Each pipeline's commit is kept as `refs/pipelines/<id>` (`transfer.hideRefs`:
  never advertised, never pushable; `uploadpack.allowTipSHA1InWant`), so runners
  and retries still fetch it after a force push.

## Run variables (`run_vars.rs`)

Variables given when a pipeline is started (*Run pipeline*, `POST …/pipelines` with a
personal or job token) are checked by `web::clean_vars` and stored with the pipeline in
`pipelines.variables` (JSONB, one `{key, value, secret?, enc?, purged?}` per variable).

- Which names, per repository (`repos.pipeline_variables`, migration 10,
  `run_vars::Policy`): `any` (default), `declared` or `none`, like GitLab's "Minimum role
  to use pipeline variables" (including "No one allowed"). `declared` is
  `rust_afariano_ci::form_variables` of the `.gitlab-ci.yml` at the commit the pipeline
  runs (top-level variables with a `description`, those *Run pipeline* offers; with
  `options`, the value must be one of them). `pipelines::create` checks it
  (`run_vars::check`) before anything else, so every path (web, API, job token) is
  covered and nothing is created when it refuses (`Created::NotAccepted`: `400` naming
  the keys, never values, or the form's error). `job_spec` checks it again when a runner
  takes a job (`run_vars::NotAccepted`, failure reason `run_variables_not_accepted`, a log
  note): a setting made stricter holds for pipelines started before. Why not a deny-list:
  `BASH_ENV`, `ENV`, `LD_PRELOAD`, `LD_AUDIT`, `NODE_OPTIONS`, `PYTHONSTARTUP`,
  `PERL5OPT`, `JAVA_TOOL_OPTIONS`, `GIT_*`, `TF_CLI_ARGS`, `npm_config_*`… all run code
  before or inside the repository's, and the list never ends. *Run pipeline* shows free
  rows only with `any`, and no rows with `none`.
- Names: `valid_var_key`, and never `CI`, `CI_*` or `GITLAB_*` (`run_vars::reserved`,
  case-sensitive): `400`, or the form's error. GitLab allows overriding predefined
  variables unless "restrict pipeline variables" is set; here run variables always come
  last in a job's variables, so allowing them would let whoever starts a pipeline set
  `GITLAB_USER_LOGIN` for a job someone else plays. `job_spec` also skips stored ones
  with such names (accepted by earlier versions), with a note in the job log. Project
  and YAML variables are not restricted (maintainers, and whoever pushes, control the
  jobs anyway).
- Secret values (`secret: true`: one line, 8+ characters after trimming, so the
  runner's masker always applies) are stored encrypted with `secrets::Cipher` (the
  CI/CD variable key) in `enc`, `value` empty, and `pipelines.holds_secrets` set
  (migration 9). Rules are evaluated with the plain values at creation; `job_spec`
  decrypts when a runner takes a job. A pipeline whose YAML is invalid stores them
  `purged` at once, and its error text has secret and masked values replaced by
  `[MASKED]` (an invalid pattern in `$A =~ $TOKEN` is quoted in the error).
- Purge: `{key, value: "", secret: true, purged: true}`, `holds_secrets` cleared, in one
  SQL `UPDATE` (`run_vars::PURGED`). `advance` purges, inside its transaction, once every
  non-retried job is terminal: the "finished" test is on jobs, not on the pipeline
  status, since a pipeline whose only open job is a manual one with `allow_failure`
  reads `success` while that job can still be played. The reaper (every minute and at
  startup) purges pipelines older than `RUST_AFARIANO_SECRET_RUN_VARIABLES_TTL_HOURS`
  (default 24, computed from `created_at` with the current setting) and, as a backstop,
  finished ones still holding values (e.g. encrypted at startup).
- After a purge, or past the TTL before the reaper got to it (`run_vars::EXPIRED`, so a
  failing reaper never extends the TTL): `play_job` and `retry_job` lock the pipeline row
  (`FOR UPDATE`, as the purge does) and fail with `run_vars::SecretsPurged`, which
  handlers turn into `409` naming the keys; pages disable or hide the buttons with the
  same text (`JobRow::locked`, `retry_locked`). `assign` checks first (before protected
  environments) and fails a queued job with `secret_variables_purged` and a log note:
  that covers jobs nobody clicks, queued when the TTL ran out. A purge between that check
  and `job_spec` fails the job the same way. A reaper purge of a finished pipeline can
  still follow a retry it did not see (the subquery uses the statement's snapshot); the
  retried job then fails at hand-out. Refusing at the click (rather than accepting the
  retry and failing the job, as for expired artifacts) tells the person at once and
  leaves no attempt that could never work.
- Never echoed: the pipeline page and API list keys and `secret`/`purged` only; the list
  shows `••••••` or `purged`; *Run pipeline* re-rendered after an error leaves secret
  values out (declared variables fall back to their YAML default) and says so.
- *Run pipeline* form: `.gitlab-ci.yml` variables with a `description` get a *Secret*
  box too (no new YAML key), ticked when the name ends in `_TOKEN`, `_PASSWORD`,
  `_SECRET` or `_KEY` (any case) and there are no `options`; free rows get it ticked by
  `app.js` as such a name is typed, until the box is clicked. Declared variables named
  like predefined ones are listed as not offered.
- Upgrade: `run_vars::encrypt_legacy` (startup, after the CI/CD variables') encrypts the
  plain text secret values of earlier versions and sets `holds_secrets`, also on rows
  with `enc` entries but no flag (rolled back and upgraded again); the reaper then purges
  the finished ones. `PipelineVar` and `RunVarInput` print `[MASKED]` for secret values
  in `{:?}`.

## Artifacts (`artifacts.rs`, runner `artifacts.rs`)

GitLab's job artifacts, built for one case first: a `plan` job keeps a Terraform plan
holding an admin token, and a manual, protected `apply` played later must apply exactly
that plan, while no person can download it.

- YAML (`ci/plan.rs`): `artifacts: {paths, exclude, expire_in, when, name, access}`,
  also in `default:` (a job's own `artifacts:` replaces it as a whole). `paths` and
  `exclude` are globs relative to the project directory (`$CI_PROJECT_DIR/` in front is
  allowed); absolute paths, `~` and any `..` segment are refused at pipeline creation,
  and again by the runner after expanding variables. `expire_in`: GitLab durations
  (`30 mins`, `1 hour`, `2 days`, `1 week`, `3 mos`, `1 yr`, plain seconds) or `never`;
  default 30 days. `when`: `on_success` (default), `on_failure`, `always`. `access`:
  `all` (default), `developer` (write), `maintainer`, `none`; `public: false` means
  `developer` (both together are an error). `untracked: true` and `reports:dotenv`
  (it passes variables) are refused; other `reports` and `expose_as` are ignored. An
  `artifacts:` without `paths` keeps nothing.
- Which artifacts a job downloads (`Job.dependencies`, resolved at pipeline creation):
  `dependencies: [jobs]` (only earlier stages, and only jobs also in `needs` when it has
  `needs`; `[]` downloads nothing); else, with `needs`, the needed jobs whose entry does
  not say `artifacts: false`; else every job of an earlier stage. Jobs removed by rules
  drop out of the list. On the server the list is applied to the jobs of the same
  pipeline that are not `retried`, so a retried job's new run replaces the old one
  (`artifacts::dependency_jobs`). A dependency whose latest run is still `created`,
  `pending` or `running` (retried after its dependent was played) makes the dependent
  wait, `pending`, with the reason on its page, rather than take the old artifacts; if
  that run then ends without artifacts while an earlier one kept some, the dependent
  fails with `missing_dependency_failure` (the old plan is never applied instead).
- Storage: one gzip-compressed tar per job, `<data dir>/artifacts/<job id / 1000>/<job
  id>-<random>.tar.gz` (a name the server makes; rows can only point to that shape), and
  a `job_artifacts` row (migration 8) with size, SHA-256, `access` and `expire_at` copied
  from the job's plan (never from the runner). The server never opens an archive: it
  checks the gzip magic and streams bytes to and from disk.
- Upload (`PUT /api/v1/runner/jobs/{id}/artifacts`): the job's own token, while it runs;
  streamed to `artifacts/tmp/*.part` with the size limit
  (`RUST_AFARIANO_ARTIFACTS_MAX_SIZE_MB`, default 100) checked from `Content-Length` and
  per chunk, then renamed and recorded in a transaction that locks the job row and
  requires it still `running`. A second upload replaces the first. A job script holds
  its token, so uploads are bounded: one per job at a time (`409`), 16 at once for the
  server (the others wait up to a minute, then `503`, which the runner retries), 30
  minutes in all and 5 without data, and the job must still be running (checked again
  every 16 MiB); an upload that ends early leaves no file (a drop guard removes it). A
  maintainer's delete holds: the job cannot upload again (`410`).
- Download by a job (`GET …/runner/jobs/{id}/artifacts`): the token of a running job
  whose dependency list includes job `{id}`; anything else is `404`, a finished token
  `401`. The runner checks size and SHA-256 before extracting.
- Download by people (web and API): read access plus `access` (`none`: nobody,
  administrators included). Always an attachment (`application/gzip`, safe file name from
  `artifacts:name` with non-secret predefined variables only), `Cache-Control: private,
  no-store`, `Content-Security-Policy: sandbox`; nothing lists an archive's files.
  Maintainers delete them (job page, API).
- Expiry and deletion keep the row (`deleted_at`, `deleted_reason`) and remove the file:
  the reaper (every minute) removes expired files, and hand-out and downloads compare
  `expire_at` with the time themselves. A job whose dependency has a row that is expired,
  deleted, or whose file is missing fails at hand-out with `missing_dependency_failure`
  and a log note naming the job and why (`Not run: the artifacts of `plan` (job #12)
  expired at …`); a runner that finds them gone while downloading fails the job the same
  way. A dependency that kept nothing (no `artifacts:`, nothing matched, failed before
  uploading) is not missing. So `expire_in` on `plan` is also the window for playing
  `apply`. Rows go with their job (pipeline, repository); deleting a repository removes
  its files, and startup removes `tmp` and files no live row points to.
- Runner capability: requests carry `features` (`RunnerHello`, serde default empty).
  Runners from before artifacts send none, and `assign` skips (leaves `pending`) every
  job that keeps artifacts or would download some, handing them the next job instead;
  the job page says why it waits while no runner online declares `artifacts`. All other
  jobs still go to old runners. `runners.features` (migration 8) records the last hello.

Differences from GitLab, on purpose or for now:

- tar.gz instead of zip. Hard links are refused (GitLab's zip has none either); symbolic
  links are kept as links, and those leading out of the project directory are left out
  when archiving and refused when extracting. File permission bits are kept (a 0600
  plan stays 0600), setuid, setgid and sticky bits are dropped, and directories are
  extracted as 0755; owners are not kept.
- Expired or deleted artifacts keep a row (GitLab deletes it), so jobs that depend on
  them fail instead of running without them.
- No "keep the latest artifacts of the latest successful pipeline" exception: `expire_in`
  always applies.
- People cannot use a job token on `…/jobs/{id}/artifacts` (GitLab's `CI_JOB_TOKEN`
  artifact API); jobs get their dependencies through the runner.
- `dependencies` must name jobs in `needs` when the job has `needs`.
- `artifacts:name` expands only non-secret predefined variables (job, ref, commit,
  pipeline, project name).

## Live pages (`web/live.rs`, `app.js`)

The home page, the pipeline list, a pipeline and a job update in place, without
polling. Every job change ends in `pipelines::advance` (or `create`), which, once
committed, bumps a change counter and sends `(repo, pipeline)` on a
`tokio::sync::broadcast` channel. Single process, so no Postgres `LISTEN` needed.

- Streams are server-sent events, the same as the job log: one way is all a page
  needs, reconnects are plain GETs, and the nginx settings for logs already fit.
  `GET /{ns}/{name}/-/pipelines/events[?pipeline=<iid>]` (read access) and
  `GET /-/events` (repositories the user sees) send `change` with no data; the
  page fetches its own URL again, so the usual access checks apply, and swaps the
  `data-live-region` elements that differ. A different `data-live-key` (a manual
  job that started) reloads the page.
- Missed changes: a page carries the counter read before its data was loaded
  (`data-live-seq`); a stream opened with another `?since=` pings at once. The
  counter starts at the clock, so a page from before a restart is always behind.
  The page reconnects itself (backoff 1 s to 60 s) with the counter of what it
  shows, and drops its stream while hidden: over HTTP/1.1 browsers allow six
  connections per host.
- A job page keeps one connection: its log stream also carries the pipeline's
  changes, and the pipeline stream opens when the log ends.
- Running durations count in the page (`data-elapsed`), between changes.

## Pull mirrors (`mirror.rs`)

A repository with `mirror_url` copies an upstream; its `mirrors` row holds the
generated ed25519 key (private half encrypted), pinned `known_hosts`, an optional
HTTPS token, branch patterns, the webhook secret, an optional commit status token
and the outcome of the last sync, webhook call and status update.

- A sync holds the repository's push lock: `git ls-remote --symref` (patterns
  `HEAD refs/heads/* refs/tags/*`, so GitHub's `refs/pull/*` stay out), then, only
  if a wanted branch or tag differs, `git fetch --prune` with one refspec per
  pattern plus all tags, under a pack slot. Branches no pattern covers any more are
  deleted; HEAD follows the upstream's. Then the same path as a push
  (`push::after_ref_update`, no user): ref diff, pipelines on push, repack.
  The first sync of an upstream starts no pipelines.
- git runs with `GIT_ALLOW_PROTOCOL=https:ssh`, no askpass, no credential helper,
  `GIT_SSH_COMMAND` with `-F /dev/null`, the key and known_hosts written to a
  0700 temporary directory in the data dir (removed after, and at startup), and
  `StrictHostKeyChecking=accept-new` only while no host key is pinned. HTTPS
  tokens go in an `http.extraHeader` from the environment.
- Triggers: `Run pipeline` and `POST …/pipelines` (synchronous, up to 2 minutes,
  refuse to start on failure), the poller (every `RUST_AFARIANO_MIRROR_INTERVAL`
  seconds per mirror, one at a time), webhooks and *Sync now* (queued in the
  background; webhooks for a mirror already queued coalesce).
- Pushes to a mirror are refused over HTTP (`403`, text git prints as
  `remote: …`) and SSH.
- Commit statuses (`commit_status.rs`): pipeline creation and every pipeline
  status change queue the pipeline id; one worker reads the current status, skips
  it if already reported (`pipelines.reported_status`), and posts it to GitHub
  (`/repos/{owner}/{repo}/statuses/{sha}`, context = server host) or Bitbucket
  (`/2.0/repositories/{ws}/{slug}/commit/{sha}/statuses/build`, key = server host).

## Runner

- Config: `~/.config/rust-afariano-runner/config.toml` (or `/etc/rust-afariano-runner/config.toml`
  as root): `url`, `token`, `executor`, `concurrent`, `builds_dir`,
  `[docker] default_image, privileged, volumes, pull_policy`.
- `register --url --token` (verifies and writes config), `run`, `install`
  (launchd LaunchAgent on macOS so Docker Desktop's socket is reachable; systemd
  unit on Linux), `uninstall`.
- Checkouts (`git.rs`): one per project per slot, `<builds>/<slot>/<project>`, reused by
  the next job of that project (`GIT_STRATEGY: fetch`, the default), as in GitLab. Jobs
  write to it (docker jobs as root), so the runner trusts only what it noted itself, in a
  record outside every checkout and container (`<builds>/checkouts/<slot>/<sha256 of the
  project path>.json`, mode 0600 in a 0700 directory), written once the checkout is done
  and removed when the next one starts (a crash leaves none):
  - Owner: project path, clone URL, `GitSpec::project_id` (the repository's id: one
    deleted and made again under the same path is another project; not `CI_PROJECT_ID`,
    which a YAML variable could override) and `GitSpec::ref_protected`, which the server
    sets from the repository's protected branches (tags are protected). Not
    `CI_COMMIT_REF_PROTECTED`: `.gitlab-ci.yml` variables override predefined ones, so an
    unprotected branch could claim to be protected. Another owner, no record, or a server
    that does not send the fields (before 0.11.0): the project directory is removed first,
    for every strategy (`none` included), so no file passes between protected and
    unprotected jobs either way.
  - Kept: the `objects/pack` files (`pack-*.pack|idx|rev`) with their length and SHA-256,
    the refs under `refs/remotes/origin/` and `refs/tags/`, and `.git/shallow`, listed
    right after the runner's checkout. On reuse, the project directory loses everything
    but those packs: its files (checkout writes them all again anyway, with no index; this
    also takes what a job left inside a submodule's directory, where `clean` does not
    look) and, in `.git`, loose objects, index, config, hooks, `info/`,
    `objects/info/alternates`, `refs/replace`, commit-graph, multi-pack index… The packs
    are checked again: a regular file (`lstat`, then opened `O_NOFOLLOW | O_NONBLOCK` so a
    FIFO cannot block the runner, same inode), of the recorded length (a huge sparse file
    is not read), then hashed up to that length. One changed or missing: `.git` is
    removed and everything fetched again, with a warning. `git init` makes the rest, the
    refs come back through `update-ref --stdin` (which checks the objects exist) and the
    shallow list is written back. Fetches use `fetch.unpackLimit=1` so every object is in
    a pack, and `gc.autoDetach=false` so housekeeping ends before the list is made. Then
    the usual fetch, `checkout -f --detach` (a new index: no `skip-worktree` or
    `assume-unchanged` entry survives) and `clean -ffdx`. A reused checkout that fails to
    fetch or check out is tried once more from an empty `.git`.
  - Why not something lighter: deleting the index alone leaves the object store, and git
    reads objects without checking their names (a loose object planted under the next
    commit's id is believed, and `fetch` then skips it as present; a pack can be rewritten
    the same way by root in the container). Hashing the packs costs about as much as
    reading them once; `git fsck` would cost more and still leave refs, shallow and
    commit-graph to clean.
  - `GIT_STRATEGY: clone` removes the project directory and fetches into an empty one;
    `none` leaves it as the last job of the same owner left it (GitLab's semantics), or
    empty. `GIT_DEPTH` (default 20, `0` = all history, `--unshallow` over a shallow
    checkout) applies to every fetch.
  - The runner's git runs on the host: it sees no job variable but `GIT_LFS_SKIP_SMUDGE`
    (`GIT_CONFIG_COUNT`, `GIT_CONFIG_PARAMETERS`, `GIT_EXEC_PATH`, `LD_PRELOAD` would run
    a program there), and runs with hooks, fsmonitor and credential helpers off.
  - `exec-local --dir` keeps no record and runs only with `GIT_STRATEGY: none`: the
    directory is the caller's, and a checkout would replace its `.git` (unpushed commits,
    stashes).
- Job steps: prepare build dir → git fetch/checkout at SHA (host git, job token)
  → download and extract the dependencies' artifacts → (docker) network + services +
  wait for service ports → job container (image entrypoint kept unless overridden)
  running `sh -c`-style generated script from a mounted file, stdin `/dev/null`; the
  script first lists the project directory (`find -xdev`, quiet), because Docker
  Desktop's file sharing can serve entries from before the checkout otherwise →
  `after_script` → (docker) remove the job's containers, then collect, archive and
  upload artifacts as `artifacts:when` asks (never for a canceled job) → cleanup.
- Artifacts on the runner (`artifacts.rs`, `artifacts/tarball.rs`, `artifacts/glob.rs`):
  - Extraction writes only inside the project directory: entries with an absolute path
    or `..` are refused; every directory on the way must be a real directory (never a
    link, whether from git, an earlier archive or this one); files replace what is there
    (`O_EXCL|O_NOFOLLOW`), never write through it; links are created after all files
    and must then lead inside (resolved against the disk, 40 hops at most, absolute
    targets refused), else they are removed and the job fails; hard links, devices,
    FIFOs and sparse files are refused. Caps: 4 GiB extracted and 500,000 entries for
    all of a job's downloads together, 4 KiB long names, 64 KiB pax headers and 16 MiB
    of tar metadata per archive. The tar reader is our own because the `tar` crate
    reads long names and pax headers into memory without a limit.
  - Collection never follows links: a walk with `lstat`, links archived as links (left
    out with a warning when they lead outside), files opened one path component at a
    time with `openat(O_NOFOLLOW)`, so a link swapped in later cannot make the runner
    read a file outside. In the docker executor the project directory is a host bind
    mount at `/builds/<project_path>` that containers (root) wrote to: all the job's
    containers, services included, are removed before collecting, and extraction runs
    before any container starts. With Docker on Linux and a non-root runner, files a
    container made unreadable (mode 0600, owned by root) cannot be archived: the job fails
    with the file named.
  - Globs: `*`, `?`, `[a-z]`, `[!a]`, `{a,b}` (at most 64 alternatives), `**` as a whole
    segment; matching is linear (no backtracking blow-up). A directory that matches
    brings everything below it; `exclude` applies to each path on its own (as in
    GitLab: exclude `dir/**` rather than `dir`). Paths that match nothing are a warning.
  - Archives are compressed into a directory of the runner only (`<builds>/tmp/<slot>-job-<id>-private`,
    mode 0700, not mounted in containers), cut off at the server's size limit (and at
    4 GiB uncompressed), and the job log shows counts and sizes, never contents.
    Leftover `*-job-*` directories in `<builds>/tmp` are removed when the runner starts.
  - `.git` is off limits: an entry with a `.git` component (any case) is refused when
    extracting and skipped when collecting, so an archive cannot plant hooks or config
    for the next git command. Git itself runs with `core.hooksPath=/dev/null` and
    `core.fsmonitor=false`, and a reused checkout keeps nothing of `.git` but the packs
    the runner fetched (see *Checkouts* above; a `.git` that is not a plain directory is
    removed and cloned again).
  - What extraction created (files and links, not directories) is removed after the job,
    once its containers are gone, so a plan does not stay in the builds directory for
    the next job of the same project on that runner.
- Script: `set -e`, each line echoed green as `$ cmd` like GitLab. In docker jobs it runs
  as `exec /bin/bash "$0"` when the image has bash (`script::DETECT_SHELL`), without `-p`,
  like GitLab's runner: `-p` would ignore `BASH_ENV`, `ENV`, exported functions and
  `SHELLOPTS` from the environment, but images set `ENV BASH_ENV=…` to make tools work in
  non-interactive shells (nvm's Docker instructions do), and it would close one way among
  many (`LD_PRELOAD`, `NODE_OPTIONS`…): `pipeline_variables` is what keeps run variables
  out.
- Docker CLI environment: job variables reach containers as `-e KEY` with the value in the
  `docker` command's environment (never in argv), except names the CLI, the dynamic loader
  or the Go runtime read (`DOCKER_*`, `BUILDX_*`, `LD_*`, `DYLD_*`, `GODEBUG`, proxies,
  `PATH`, `HOME`…), which go through a private `--env-file`.
- Docker: per-job network `rust-afariano-job-<id>`; services get the job's variables,
  aliases from the image name (`docker:29-dind` → `docker`;
  `reg.io/a/b:1` → `reg.io__a__b` and `reg.io-a-b`) plus `alias`; config
  `volumes` (default `["/certs/client"]`) become per-job volumes mounted into
  job and services; the build dir is bind-mounted at `/builds/<project_path>`
  in job and services; `privileged` applies to both.
- File variables written to a per-job temp dir mounted at `/rust-afariano/files`.
- Logs streamed every ~1 s (`PUT …/log?offset=`), masked values replaced with
  `[MASKED]` (carry-over buffer so a secret split across chunks is still masked).
- Timeout and cancel kill the containers/process group.
