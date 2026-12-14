# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/).

## [0.11.1] - 2026-12-14

### Fixed

- Docker jobs on macOS (Docker Desktop's file sharing) could not open files of a reused
  checkout: since 0.11.0 the runner writes every file and directory of the checkout again,
  and after a job that ran `pnpm install` Docker Desktop went on serving the next job's
  container top-level directories from before (`scripts/deploy.sh: No such file or
  directory`, for as long as one waited). The script of every docker job now starts by
  reading the project directory once (`find <project> -xdev`, quiet, never failing the
  job), which makes the VM look again. It costs a directory listing of the checkout.

## [0.11.0] - 2026-12-07

### Added

- *Settings → General → Variables when starting a pipeline* (API `pipeline_variables`),
  like GitLab's *Minimum role to use pipeline variables*: `any` (the default, as before),
  `declared` (only the top-level `.gitlab-ci.yml` variables with a `description`, those
  *Run pipeline* offers, read from the commit the pipeline runs; with `options`, one of
  them) or `none`. A variable given when starting a pipeline can set `BASH_ENV`,
  `LD_PRELOAD`, `NODE_OPTIONS`, `GIT_*`… and run code before any of the repository's, in
  jobs that receive protected variables; no list of names covers them all. It holds in
  *Run pipeline* (only the declared rows, or none), through the API, and for pipelines a
  job starts with its `CI_JOB_TOKEN`: refused with `400` (or the form's error) naming the
  keys, and nothing starts. A job of a pipeline started earlier with variables the setting
  no longer accepts fails with `run_variables_not_accepted` instead of running.
- *Settings → General → Jobs may start pipelines with their `CI_JOB_TOKEN`* (API
  `job_token_pipelines`, on by default): off, such calls are refused (`403`), so code a job
  runs (a dependency it installs) cannot start a pipeline that receives the protected
  variables of its branch or tag, a tag included. The jobs of pipelines a job started
  before it was turned off fail with `job_token_pipelines_disabled` instead of running.
  Changes to either setting are logged with the old and new values.
- `GIT_STRATEGY` (`fetch`, `clone`, `none`) and `GIT_DEPTH` (default 20, `0` for the whole
  history) are documented, and tested.

### Changed

- The runner reuses a checkout only for the next job of the same project (the server's id
  for it, so a repository deleted and made again under the same path is another) and the
  same protection (whether its branch or tag is protected, as the server says, not
  `CI_COMMIT_REF_PROTECTED`, which `.gitlab-ci.yml` can set): any other job, with
  `GIT_STRATEGY: none` too, starts from an empty project directory, so what an
  unprotected branch's job left never reaches a protected job, nor the other way round.
  It notes whose a checkout is outside every checkout and container
  (`<builds>/checkouts/`), before the job's code runs.
- A reused checkout keeps only the pack files the runner's own fetch wrote in `.git`, if
  still unchanged (length and SHA-256), and the refs and shallow list it noted; git
  writes everything else again (files, index, config, hooks, `info/`, loose objects,
  alternates, replace refs, commit-graph). A job could hide a change to a tracked file
  from the next job's checkout (`git update-index --skip-worktree`), plant objects under
  the name of the next commit, or leave files inside a submodule's directory, where `git
  clean` does not look; none of it reaches the next job any more. A pack changed by a job
  (a FIFO or a huge sparse file in its place included) is noticed and everything is
  fetched again. Fetches keep every object in a pack.
- `exec-local --dir` runs only jobs with `GIT_STRATEGY: none`, as its help says: a
  checkout would replace the directory's `.git`.
- The runner's own `git` (which runs on the runner's host) no longer sees the job's
  variables, except `GIT_LFS_SKIP_SMUDGE`: one like `GIT_CONFIG_COUNT`/`GIT_CONFIG_KEY_0`
  (a smudge filter), `GIT_EXEC_PATH` or `LD_PRELOAD` could run a program on the host,
  outside the job's container. Job variables named `LD_*`, `DYLD_*` or `GODEBUG` reach
  the job's containers through `--env-file`, never the environment of the runner's
  `docker` command.

### Upgrading

Migration 10 adds the columns `repos.pipeline_variables` (default `any`) and
`repos.job_token_pipelines` (default true): repositories behave as before until a maintainer
changes them. Upgrade the runners too for the checkout changes: older runners keep reusing
checkouts as before (they ignore the server's new `ref_protected` and `project_id` fields), and a new runner
talking to an older server never reuses one (it does not know which refs are protected).
The first job of each project and slot after upgrading a runner starts from an empty
project directory. To roll back the server to 0.10.0:
`ALTER TABLE repos DROP COLUMN pipeline_variables, DROP COLUMN job_token_pipelines;
DELETE FROM _sqlx_migrations WHERE version = 10;`. A rolled-back runner leaves
`<builds>/checkouts` unused; remove it.

## [0.10.0] - 2026-12-05

### Added

- Secret run variables are encrypted at rest and short-lived. A value marked *Secret*
  when starting a pipeline (a customer's admin token typed in *Run pipeline*, say) is
  stored encrypted with the key of the CI/CD variables, decrypted only when a runner
  takes a job, and removed from the database as soon as every job of the pipeline is
  finished, or `RUST_AFARIANO_SECRET_RUN_VARIABLES_TTL_HOURS` (new, default 24) after the
  pipeline started, for one left waiting on a manual job. The key stays, marked
  *purged* in the pipeline list, on the pipeline page and in pipeline JSON. Afterwards
  playing or retrying its jobs answers `409` naming the removed variables (the buttons
  are disabled), and a job still queued fails with `secret_variables_purged` instead of
  running with an empty value.
- *Run pipeline* has a *Secret* box for the variables `.gitlab-ci.yml` offers too, ticked
  for names ending in `_TOKEN`, `_PASSWORD`, `_SECRET` or `_KEY` (also for the free rows,
  as the name is typed).
- Pipeline JSON has `variables`: the run variables' keys, `secret` and `purged`, never
  values.

### Changed

- A run variable named `CI`, `CI_…` or `GITLAB_…` is refused (`400` in the API, also with
  a job token; an error in *Run pipeline*): whoever starts a pipeline could set
  `GITLAB_USER_LOGIN` or `CI_COMMIT_REF_NAME` for its jobs. GitLab allows it unless
  *restrict pipeline variables* is on (which refuses every run variable); here only
  these names are refused, always. Pipelines started earlier with such a variable no
  longer pass it to their jobs (a note in the job log says so). Scripts that read a
  custom run variable with such a name need it renamed. `.gitlab-ci.yml` variables with
  such names are no longer offered on *Run pipeline* (their YAML values still apply);
  project CI/CD variables are unchanged.
- *Run pipeline* no longer sends secret values back when it shows the form again after
  a mistake: type them again.
- Spaces around a secret run variable's value are removed, so that it is masked however
  a job prints it.
- A `.gitlab-ci.yml` error that quotes a secret run variable or a masked CI/CD variable
  (an invalid pattern in a rule) shows `[MASKED]` in its place.

### Upgrading

Migration 9 adds the column `pipelines.holds_secrets`; nothing existing changes in the
migration. At its first start the server encrypts the secret run variable values that
earlier versions stored in plain text, then removes them from finished pipelines (and
from those older than the TTL). Older database backups, WAL archives and the old row
versions Postgres keeps until it vacuums still hold them in plain text: run
`VACUUM FULL pipelines;` once after the upgrade (it locks the table for a moment) and
drop old backups as their retention allows.
To roll back to 0.9.0: first cancel the unfinished pipelines that hold secrets
(`SELECT repo_id, iid FROM pipelines WHERE holds_secrets;`), since 0.9.0 would give their
jobs an empty value; for the same reason do not retry jobs of pipelines started with
secret variables under this version. Then:
`ALTER TABLE pipelines DROP COLUMN holds_secrets;
DELETE FROM _sqlx_migrations WHERE version = 9;` (the encrypted and purged entries stay
in `pipelines.variables`; 0.9.0 ignores their `enc` and `purged` fields).

## [0.9.0] - 2026-12-04

### Added

- Protected environments, like GitLab's (or a Jenkins `input` step with `submitter`):
  in *Settings → Protected environments* (API `…/protected_environments`), list
  environment names or `*` patterns with the accounts that may deploy there. Only those
  deployers can run a manual job or retry a job deploying there (others get `403`, and
  the buttons are disabled), administrators and maintainers included. An automatic job
  deploying there fails with `protected_environment`, and a note in its log, when the
  pipeline was started in the web UI or through the API by someone else, or when
  someone else retried a job it waits on. Pipelines started by a push or a mirror sync
  are not held back.
- `CI_JOB_MANUAL=true` in manual jobs.
- The job page shows who played or retried a job.
- Job artifacts, like GitLab's: `artifacts: paths / exclude / expire_in / when / name /
  access` (also in `default:`), `dependencies`, and `needs: [{job, artifacts}]`. A job
  keeps files after its script, and the later jobs of the same pipeline that depend on
  it get them before theirs, from the latest run of a retried job. `access: none` keeps
  them from every person, administrators included: a Terraform plan with a token in it
  reaches only the `apply` job. `expire_in` (default 30 days) removes them; a job that
  needs expired or deleted artifacts fails with `missing_dependency_failure` and a log
  line naming the job, so `expire_in` also limits how long a manual `apply` may wait.
  A dependency retried after its dependent was played makes it wait for the new run
  (never the old plan). The job page shows size, expiry and who may download, with *Download* and, for
  maintainers, *Delete*; the API has `GET`/`DELETE …/jobs/{id}/artifacts` and an
  `artifacts` entry per job in pipeline JSON. Archives are `.tar.gz`, at most
  `RUST_AFARIANO_ARTIFACTS_MAX_SIZE_MB` (default 100) compressed.

### Changed

- `GITLAB_USER_ID`, `GITLAB_USER_EMAIL`, `GITLAB_USER_LOGIN` and `GITLAB_USER_NAME`
  describe who played or retried a job, as in GitLab, and for an automatic job waiting
  on a retried one, who retried it; other jobs still see who started the pipeline.
- A pipeline a job starts with its `CI_JOB_TOKEN` runs as the account the job runs for:
  who played or retried it (or retried a job it waits on), else (as before) who started
  the job's pipeline.
- The runner runs git with hooks and fsmonitor turned off, and a checkout it reuses gets
  a fresh `.git/config` and no `.git/hooks`: nothing a job left in `.git` runs or
  applies in a later job.

### Upgrading

Migration 7 adds the tables `protected_environments` and
`protected_environment_deployers`; nothing existing changes, and a repository without
protected environments behaves as before. To roll back:
`DROP TABLE protected_environment_deployers, protected_environments;
DELETE FROM _sqlx_migrations WHERE version = 7;`

Migration 8 adds the table `job_artifacts` and the column `runners.features`; nothing
existing changes. Archives go to `<data dir>/artifacts`. Upgrade runners to use
artifacts: a runner says it supports them when it asks for work, and older runners
(0.8.0 and before) keep taking every other job, while jobs with `artifacts:` or with
artifacts to download wait for an upgraded runner (their page says so). Pipelines with
`artifacts:` or `dependencies` used to fail at creation; they now run. To roll back
(after the migrations of later versions): `DROP TABLE job_artifacts; ALTER TABLE
runners DROP COLUMN features; DELETE FROM _sqlx_migrations WHERE version = 8;`, then
remove `<data dir>/artifacts`.

## [0.8.0] - 2026-11-10

### Added

- A job can start a pipeline through the API with its own `CI_JOB_TOKEN`, and read
  its repository's pipelines with it, so a release gate no longer needs a personal
  access token stored as a CI/CD variable. The new pipeline remembers the job: its
  pages say *Started by release:gate in #9* instead of *Started through the API*,
  and #9 says *started #10*, so the two pipelines of one commit no longer look like
  a duplicate. Only on the job's own branch or tag, and a pipeline started this way
  cannot start another. Pipeline JSON has `started_by_job` and `started_pipelines`.

### Changed

- Pipeline statuses update in place, as they change: the home page, the pipeline
  list, a pipeline and a job no longer reload every few seconds while something
  runs. The server pushes a ping over server-sent events (as the job log already
  did) and the page swaps in only the parts that changed, so scrolling, open
  menus and the job log stay as they are. New pipelines appear in the list on
  their own, and running durations count up every second. A hidden tab stops
  listening and catches up when shown again.

### Upgrading

Migration 6 adds `pipelines.parent_job_id`. To roll back:
`DROP INDEX pipelines_parent_job; ALTER TABLE pipelines DROP COLUMN parent_job_id;
DELETE FROM _sqlx_migrations WHERE version = 6;`

Nothing to do for live updates behind the nginx example (`proxy_buffering off` was already needed
for job logs). Behind a proxy that speaks only HTTP/1.1 to browsers, each open
pipeline page holds one of the browser's six connections per host; enable HTTP/2
there (`http2 on;` in nginx) if many tabs are kept open.

## [0.7.0] - 2026-11-05

### Added

- The pipeline list can show the variables each run was started with (`KEY=value`)
  in place of the commit title, for pipelines that have any; the commit hash stays,
  and the branch chip appears only when the ref is not the default branch. Per
  repository, in *Settings → General* (*Show variables in the pipeline list*, API
  `list_shows_variables`), off by default: everyone who can read the repository sees
  the values. Contributed by Alessandro Marra
  ([#1](https://github.com/frank10gm/rust-afariano/pull/1)).
- A *Secret* box on each row of *Other variables* in *Run pipeline*, and
  `"secret": true` on a variable of `POST …/pipelines`. A secret value (a single line
  of 8 characters or more) shows as `••••••` in the list, is not in the page at all,
  and is masked in job logs like a masked project variable. Values of pipelines
  started before this release are hidden the same way, but not masked.

### Changed

- Repository JSON has `list_shows_variables`.

### Upgrading

Migration 5 adds `repos.list_shows_variables` (default false). Run variables are
stored with a `secret` flag; older pipelines have none, and the list never shows
their values. To roll back:
`ALTER TABLE repos DROP COLUMN list_shows_variables;
DELETE FROM _sqlx_migrations WHERE version = 5;`

## [0.6.2] - 2026-11-05

### Fixed

- Pipeline graph: the status icon in each job pill is centred with the job name; it
  sat 2.5px high, on the text baseline of its wrapper.

## [0.6.1] - 2026-11-04

### Added

- The sidebar links the project's repository on GitHub, with the running version
  (`rust-afariano 0.6.1 on GitHub`); the URL is `repository` from Cargo.toml.

### Changed

- Release workflow: the macOS runner binary is built on `macos-26`; `macos-15` runners
  never started the job for 0.6.0, whose macOS binary was built outside CI (see its
  release notes).

## [0.6.0] - 2026-11-04

### Added

- Pull mirrors, for projects whose code and `.gitlab-ci.yml` stay on GitHub,
  Bitbucket or another git server. *New repository → Mirror of*, *Settings → Mirror*
  or `PUT /api/v1/repos/{ns}/{name}/mirror` (URL: administrators). The repository
  copies the upstream's branches (all, or patterns such as `main, release/*`) and
  tags, follows its default branch, and refuses pushes over HTTPS and SSH with a
  message naming the upstream.
  - *Run pipeline* and `POST …/pipelines` fetch the upstream first, so a pipeline
    runs on the commit the upstream has now; when the upstream cannot be read,
    nothing starts and the reason is shown (`502` in the API). This replaces copy
    scripts plus a "is this still the latest commit?" check in deploy scripts.
  - Between runs: every 5 minutes (`RUST_AFARIANO_MIRROR_INTERVAL`, `0` turns it
    off), on *Sync now*, and on the upstream's webhook
    (`POST /api/v1/repos/{ns}/{name}/mirror/hook`, signed with the mirror's secret:
    GitHub, Bitbucket and GitLab formats).
  - SSH URLs use a key generated for the repository (add it upstream as a
    read-only deploy key or access key); the host key is pinned at the first
    sync. `https://` URLs take an optional token (`token` or `user:token`).
    Failed syncs say why and what to do (key not added, host key changed, token
    refused, repository not found), on the repository page and in Settings.
  - Commit statuses: with a token, every pipeline shows on its commit upstream
    (GitHub and GitHub Enterprise Cloud `*.ghe.com`: commit statuses; Bitbucket:
    build statuses), as pending, passed, failed or canceled, linking to the
    pipeline.
- Prevent outdated deployment jobs, as in GitLab (*Settings → General*, API
  `prevent_outdated_deploys`): a job with an `environment` does not run when a newer
  pipeline already deployed there successfully; it fails as
  `outdated deployment` with a note in its log. Retrying an old deployment job
  still runs it, to roll back on purpose.
- Each pipeline keeps its commit as a hidden `refs/pipelines/<id>`, so runners and
  retries still fetch it after a force push or branch deletion.

### Changed

- *Prevent outdated deployment jobs* is on for every repository after the upgrade.
  Turn it off in *Settings → General* to let an older pipeline's deployment replace
  a newer one.
- The container image includes the OpenSSH client (for SSH mirrors).
- Repository JSON has `prevent_outdated_deploys` and `mirror_url`.

### Upgrading

Migration 4 adds `repos.mirror_url`, `repos.prevent_outdated_deploys`,
`pipelines.reported_status` and the `mirrors` table. To roll back to 0.5.x, first:
`DROP TABLE mirrors; ALTER TABLE repos DROP COLUMN mirror_url, DROP COLUMN
prevent_outdated_deploys; ALTER TABLE pipelines DROP COLUMN reported_status;
DELETE FROM _sqlx_migrations WHERE version = 4;`

## [0.5.1] - 2026-11-03

### Changed

- *Run pipeline* takes the branch or tag as text, with the repository's branches and
  tags as suggestions, instead of a list. A name is a branch if one exists, else a tag,
  as in the API. Entering another existing name reloads its variables; when Run is
  clicked before that, the form shows the new ref's variables first instead of running
  with the previous ref's defaults.

## [0.5.0] - 2026-11-03

### Added

- Runner: `extra_ca_file` under `[docker]` in `config.toml` makes job and service
  containers trust one more root CA, for runners behind a TLS-inspecting proxy. The
  file is mounted in `/usr/local/share/ca-certificates`, added to the system store
  before the script runs (`update-ca-certificates`, or appended to
  `/etc/ssl/certs/ca-certificates.crt`), and `NODE_EXTRA_CA_CERTS` and `SSL_CERT_DIR`
  point at it unless the job sets them.
- Runner: several runners on one host, e.g. a docker and a shell executor on the same
  Mac. `install` and `uninstall` with a `--config` other than the default name the
  LaunchAgent, systemd unit and log after the runner
  (`io.github.frank10gm.rust-afariano-runner.<name>`,
  `rust-afariano-runner-<name>.service`); the default config keeps the plain names.
  `register --builds-dir` gives each runner its own checkouts.
- *Run pipeline* lists the top-level `variables` that have a `description`, as
  GitLab does: name, description and `value` prefilled, and a select when the
  variable has `options`. Picking another branch or tag reloads them from that
  ref's `.gitlab-ci.yml`. Other variables can still be added below.

### Changed

- A variable with `options` must have its `value` among them, and `options` must be
  a list of plain values (GitLab rejects such files too). Pipelines with one fail at
  creation with a message naming the variable.

## [0.4.1] - 2026-11-02

### Fixed

- Pushes over HTTPS larger than about 1 MB stalled behind nginx: the server sent
  its response header before reading the push, and nginx (with
  `proxy_request_buffering off`) stops forwarding the request body once it has
  passed the header on. git then waited for the rest of the pack forever and held
  the repository's push lock, so later pushes timed out too. git's answer now
  starts only once it has read the whole request.

## [0.4.0] - 2026-11-02

### Added

- The JSON API covers the rest of the web UI ([docs/API.md](docs/API.md)):
  repository settings (`GET`/`PATCH /api/v1/repos/{ns}/{name}`, and settings on
  create), members, listing and deleting CI/CD variables (never their values), job
  logs, play/retry/cancel for jobs and retry/cancel for pipelines, and for
  administrators users, tokens for service accounts and runners (list, change
  tags, untagged, paused).

### Fixed

- After an upgrade, browsers could keep the previous `app.css`, `app.js` and icons
  for up to an hour (the new eye icon showed as a blank). Their URLs now carry the
  version.

## [0.3.0] - 2026-11-02

### Added

- Maintainers and administrators can see CI/CD variable values: **Show** next to a
  hidden value (masked, file or long) loads it in place, with **Copy** and **Hide**.
  The value is fetched on demand, never embedded in the page or cached, and each
  view is logged with the user and the key. Without JavaScript it opens as plain text.

### Changed

- On narrow screens the variables table moves the environment under the key.

## [0.2.0] - 2026-11-02

### Added

- Per-repository access. Each repository's *Settings → Members* lists who can open
  it, as *read* (browse, clone, see pipelines and job logs), *write* (also push,
  run pipelines and jobs) or *maintain* (also settings, CI/CD variables and
  members). Administrators open every repository. The web UI, git over HTTP and
  SSH, and the JSON API all check it; a repository without access answers 404.

### Changed

- Only administrators create and delete repositories (web and `POST /api/v1/repos`).
- Upgrading keeps everyone's access: every existing account becomes a *maintain*
  member of every existing repository. Accounts added later start with none.

### Fixed

- The SSH server offered password authentication it always rejects, so `ssh` and
  `git` prompted for a password when no registered key matched. It now offers
  public keys only and fails with `Permission denied (publickey)`.
- The **Manage** menu on the Users page opened inside the table's box and was cut
  off, so its actions and password form could not be reached.

## [0.1.2] - 2026-11-01

### Fixed

- The account page (`/-/profile`) repeated its password form inside the page
  title, the sidebar and the breadcrumbs, breaking the layout.
- Long clone URLs no longer overflow the settings column.

## [0.1.1] - 2026-11-01

### Fixed

- The server refused to start when `RUST_AFARIANO_SECRET_KEY` (or other optional
  settings) was set to an empty string, which is what `docker-compose.yml` passes
  when you leave it unset. Empty values now mean "not set".

## [0.1.0] - 2026-11-01

First public release.

### Added

- Git hosting over SSH (embedded server, keys added in the web UI) and smart
  HTTP (personal access tokens), with a web UI to browse code, commits and
  diffs, and README rendering.
- Pipelines from a `.gitlab-ci.yml` subset: `workflow:rules`, `rules:if`,
  `only`/`except`, `stages`, `needs`, `extends` and hidden templates, `default`,
  `image`, `services` (including `docker:dind`), `variables`, `before_script`,
  `after_script`, `environment`, `resource_group`, `timeout`, `tags`,
  `when: manual`, `allow_failure`, `retry`, YAML anchors and merge keys.
  Unsupported keywords fail with a clear message.
- Pipelines start on push, by hand from the UI (with variables), or through the
  API; jobs can be retried, canceled and played; logs stream live.
- CI/CD variables per repository: file, protected, masked and
  environment-scoped, encrypted at rest.
- Runners for Linux and macOS with `docker` and `shell` executors. They only
  make outgoing HTTPS requests, so they work behind NAT; `install` sets them up
  as a systemd unit or a launchd agent.
- Local accounts with passwords, and single sign-on with any OpenID Connect
  provider.
- JSON API with personal access tokens: create repositories and runners, set
  variables, start pipelines and read their status.
- Small footprint: about 10 MB of RAM idle, under 100 MB while serving two
  clones of a 216 MB repository at once.
- Container image, `docker-compose.yml`, and prebuilt runner binaries.

[Unreleased]: https://github.com/frank10gm/rust-afariano/compare/v0.11.1...HEAD
[0.11.1]: https://github.com/frank10gm/rust-afariano/releases/tag/v0.11.1
[0.11.0]: https://github.com/frank10gm/rust-afariano/releases/tag/v0.11.0
[0.10.0]: https://github.com/frank10gm/rust-afariano/releases/tag/v0.10.0
[0.9.0]: https://github.com/frank10gm/rust-afariano/releases/tag/v0.9.0
[0.8.0]: https://github.com/frank10gm/rust-afariano/releases/tag/v0.8.0
[0.7.0]: https://github.com/frank10gm/rust-afariano/releases/tag/v0.7.0
[0.6.2]: https://github.com/frank10gm/rust-afariano/releases/tag/v0.6.2
[0.6.1]: https://github.com/frank10gm/rust-afariano/releases/tag/v0.6.1
[0.6.0]: https://github.com/frank10gm/rust-afariano/releases/tag/v0.6.0
[0.5.1]: https://github.com/frank10gm/rust-afariano/releases/tag/v0.5.1
[0.5.0]: https://github.com/frank10gm/rust-afariano/releases/tag/v0.5.0
[0.4.1]: https://github.com/frank10gm/rust-afariano/releases/tag/v0.4.1
[0.4.0]: https://github.com/frank10gm/rust-afariano/releases/tag/v0.4.0
[0.3.0]: https://github.com/frank10gm/rust-afariano/releases/tag/v0.3.0
[0.2.0]: https://github.com/frank10gm/rust-afariano/releases/tag/v0.2.0
[0.1.2]: https://github.com/frank10gm/rust-afariano/releases/tag/v0.1.2
[0.1.1]: https://github.com/frank10gm/rust-afariano/releases/tag/v0.1.1
[0.1.0]: https://github.com/frank10gm/rust-afariano/releases/tag/v0.1.0
