# Security

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub:
**Security → Report a vulnerability** on
https://github.com/frank10gm/rust-afariano/security/advisories/new.
Do not open a public issue for them.

Include what you found, how to reproduce it, and the version (or commit). You
should get a first answer within a week. Once a fix is released the advisory is
published with credit to you, unless you prefer otherwise.

## Supported versions

Only the latest release receives security fixes.

## Security model

Know these before you deploy:

- **Repository access.** People open only the repositories they are members
  of, as *read* (browse, clone, see pipelines and job logs), *write* (also push
  and run pipelines) or *maintain* (also settings, CI/CD variables and members).
  Administrators open every repository and alone create and delete repositories
  and manage users and runners. Branches are not push-protected: anyone with
  write access can push to a protected branch, so its pipelines receive the
  protected variables. Give write access only to people you would trust with
  those secrets.
- **Approvals: protected environments.** A repository can list environments (names
  or `*` patterns) with the accounts allowed to deploy there. Only those deployers can
  run a manual job or retry a job of such an environment; administrators and
  maintainers are not deployers unless listed. An automatic job there fails
  (`protected_environment`) when it would run for someone else: the person who
  started the pipeline in the web UI or through the API, or who retried a job it waits
  on. A pipeline a job starts with its `CI_JOB_TOKEN` counts as started by the person
  the job runs for (who played or retried it, or retried a job it waits on, else who
  started its pipeline). If that account has been deleted since, nobody may deploy for
  it. Know the limits:
  - Pipelines started by a push or a mirror sync are not held back, and branches are
    not push-protected: anyone with write access can push a commit whose
    `.gitlab-ci.yml` deploys from its push pipeline. Where that matters, turn *Create
    pipelines on push* off, so pipelines start only from the web UI or the API, where
    the check applies; for a mirror, protect the upstream's branches instead. A
    pipeline that an automatic job of a mirror's push pipeline starts with its job
    token has no creator either, and is not held back.
  - The check is by environment name as written in `.gitlab-ci.yml`, which writers
    control. Give deployment credentials to that environment only (CI/CD variables
    with that *Environment* scope, and *Protected*), so a job that leaves out
    `environment:` or names another one does not receive them.
  - Playing a manual job that is not protected does not change who the automatic jobs
    after it run for: whoever started the pipeline, as in GitLab. For an approval that
    counts, make the deployment itself the manual job, or give the approval job the
    same `environment`.
  - Cancelling a job is not restricted, and cancelling one lets the `when: on_failure`
    and `when: always` jobs after it run, still for whoever started the pipeline.
- **Runners execute code from the repository.** Any job in `.gitlab-ci.yml`
  runs on whichever runner picks it up, with that runner's access. A runner
  registered with `--privileged` (needed for `docker:dind` services) is
  root-equivalent on its host. Run runners on machines dedicated to CI, and
  never share one between teams that do not trust each other: runners serve
  every repository, so a job from one repository can reach what jobs from
  another leave on the same machine.
- **CI/CD variables** are encrypted at rest with the server's secret key, and
  decrypted when a job starts. Members with *maintain* access and administrators
  can read their values in the UI; each read is logged (`variable value shown`,
  with user and key). Protected variables reach only pipelines on
  protected branches and tags. Masking hides exact values in job logs; it is not
  a guarantee (a job can always print a secret transformed).
- **Job artifacts** may hold secrets (a Terraform plan with a token in it). They are
  stored unencrypted in the data directory (`artifacts/`), like job logs: protect it and
  its backups. Who may download them is the job's `artifacts:access`: `all` (everyone
  with read access, the default), `developer` (write), `maintainer`, or `none` (nobody,
  administrators included; only the later jobs of the same pipeline that depend on the
  job, with their own job token while they run). Anyone who can push can change
  `.gitlab-ci.yml`, and with it `access` or what a job prints: `access: none` keeps
  people from downloading the file, not a job from revealing its content. Downloads are
  attachments, never cached and never listed; contents are never logged, downloads
  are (`artifacts downloaded`, with the user or job). Expired and deleted artifacts are
  removed from disk; the jobs that need them then fail, and a maintainer's delete cannot
  be undone by the job uploading again. Runners refuse archives that would write outside
  the project directory (absolute paths, `..`, links leading out, writing through links,
  hard links, devices) or into `.git`, cap what they extract, and remove what they
  extracted after the job; they collect files without following links out of the
  project directory. Git on the runner never runs hooks or fsmonitor commands.
  Uploads are bounded per job and for the server (one at a time per job, 16 at once,
  30 minutes, the size limit), since a job script holds its job token. Known limits:
  - Administrators can still reach `access: none` artifacts outside the UI (the data
    directory, or a job they write that depends on the job), and so can anyone holding a
    runner token (it can take jobs and use their tokens). Treat runner tokens and runner
    hosts as able to read every artifact.
  - With the shell executor, jobs run as the runner's user and can read the job tokens of
    other jobs running at the same time on that runner (process environments, the
    runner's files), and with them those jobs' dependencies. Use one job at a time
    (`concurrent = 1`), or the docker executor, on runners that handle such artifacts.
  - The `access` a job's artifacts get comes from the `.gitlab-ci.yml` of the commit the
    job runs: someone who can push can run the same job with a weaker `access` and publish
    a copy. `access` protects one file, not the means to make another.
  - Projects share a builds directory per runner slot: a container that is still running
    after a job (an earlier runner crash) could change files of the next job of the same
    project. Leftovers of extraction are removed after each job, and `.git` is never
    written by artifacts.
- **Run variables** (given when a pipeline is started, in *Run pipeline*, the API,
  or by a job with its `CI_JOB_TOKEN`) cannot be named like predefined variables
  (`CI`, `CI_*`, `GITLAB_*`; refused with `400` or a form error): whoever starts a
  pipeline cannot change who its jobs say ran them (`GITLAB_USER_*`) or what they run
  on. Values marked *secret* (a credential typed when starting a pipeline) are stored
  encrypted with the key of the CI/CD variables, decrypted only when a runner takes a
  job, masked in job logs, and never shown in pages or API answers (not even back in
  *Run pipeline* after a mistake). They are removed from the database as soon as every
  job of the pipeline is finished, or `RUST_AFARIANO_SECRET_RUN_VARIABLES_TTL_HOURS`
  (default 24) after it started, whichever comes first; the key stays, marked
  *purged*. Afterwards its jobs cannot be played or retried (`409`), and a job still
  queued fails (`secret_variables_purged`) rather than run with an empty value. Other
  run variables are stored in plain text: the pipeline page shows only their keys, and
  with *Show variables in the pipeline list* on, the list shows their values to
  everyone who can read the repository. Know the limits:
  - Removal is a Postgres `UPDATE`: the old row versions stay in the table's files until
    `VACUUM` reuses them, and in WAL archives, point-in-time backups and replicas. A
    database backup taken while a pipeline held a secret holds it encrypted, and anyone
    with that backup and the key (the data directory's `secret.key`, or
    `RUST_AFARIANO_SECRET_KEY`) can read it: keep the key out of the database backups,
    and give the credential a short lifetime, as you would anyway.
  - Revoke such a credential in a job that runs before the TTL ends: past the TTL, a
    `when: always` job meant to revoke it fails like every other job of the pipeline
    (`secret_variables_purged`), since it no longer has the value.
  - A pipeline waiting on a manual job keeps its secrets until that job is played and
    done, or the TTL ends: a manual job that may fail (GitLab's default) leaves the
    pipeline *passed* while it can still be played.
  - Only predefined names are refused: a run variable can still set `PATH`, `BASH_ENV`,
    `LD_PRELOAD`, `GIT_STRATEGY` and the like for every job of the pipeline, including
    a manual deployment someone else plays later, who sees only the key of a secret
    one. For deployments that need an approval, protect the environment and keep the
    deployment's inputs in CI/CD variables scoped to it.
  - Masking hides exact values only, as for masked CI/CD variables: a job can always
    print a secret transformed, and anyone who can push can change what jobs do with
    it. Spaces around a secret value are removed when it is given; a value with tabs, or
    several spaces in a row, printed unquoted (`echo $X`) comes out changed and unmasked.
  - A `.gitlab-ci.yml` error that would quote a secret value (a rule matching against
    it) shows `[MASKED]` instead, as it does for masked CI/CD variables.
  - Project CI/CD variables (set by maintainers) and `.gitlab-ci.yml` variables
    (anyone who can push) can still use predefined names, as in GitLab: who can change
    those can change what jobs run anyway.
  - Secret values that earlier versions stored in plain text are encrypted at the first
    start of this version, and removed at once from finished pipelines; older backups
    and the old row versions (see above: `VACUUM FULL pipelines` once after upgrading)
    still hold them in plain text. Run variables with predefined names that earlier
    versions accepted are ignored when their jobs run (with a note in the job log).
  - *Run pipeline* shows a secret value as it is typed (a plain text field).
  - A purge decided by the background task can follow, by a few milliseconds, a retry or
    play it did not see; the retried job then fails at hand-out
    (`secret_variables_purged`) rather than run.
- **Tokens** (personal access tokens, runner tokens, job tokens) are stored as
  SHA-256 hashes. Job tokens are valid only while their job runs, and only for
  their own repository: cloning it, reading its pipelines, and starting a
  pipeline on the job's own branch or tag (`POST …/pipelines`). That pipeline
  sees the variables the job's own pipeline sees, and cannot start another.
- **Pull mirrors** copy a repository from another server (GitHub, Bitbucket, …)
  and refuse pushes, so the upstream decides what runs: anyone who can push to
  the upstream's protected branch reaches the protected variables here. Protect
  that branch on the upstream. Only administrators set a mirror's URL, and only
  `https://` and SSH URLs are accepted (no local paths, `file://`, `ext::` or
  plain http; git runs with `GIT_ALLOW_PROTOCOL=https:ssh`). The mirror's SSH key
  is generated per repository, meant to be read-only on the upstream, and stored
  encrypted like CI/CD variables, as are its HTTPS and commit status tokens and
  webhook secret. The upstream's SSH host key is pinned at the first contact;
  check its fingerprint in *Settings → Mirror*. Webhook calls must be signed with
  the mirror's secret (HMAC-SHA256, compared in constant time); their content is
  never used, they only trigger a fetch.
- **Put TLS in front.** The server speaks plain HTTP; run it behind a reverse
  proxy with HTTPS (see `contrib/nginx.conf.example`) and set
  `RUST_AFARIANO_PUBLIC_URL` to the `https://` address so cookies are marked
  `Secure`.
