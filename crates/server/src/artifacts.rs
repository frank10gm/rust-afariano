//! Job artifacts (GitLab's `artifacts:`): one archive per job, uploaded by its runner after
//! the script, downloaded by the later jobs of the same pipeline that depend on it and, as
//! its `access` allows, by people. Semantics in docs/DESIGN.md § Artifacts.
//!
//! The server never looks inside an archive. It stores the bytes under a name of its own
//! (`<data dir>/artifacts/<job id / 1000>/<job id>-<random>.tar.gz`) and hands them out;
//! runners extract them and refuse anything that would land outside the project directory.
//! Archives may hold secrets (a Terraform plan with a token in it): they are never logged,
//! listed or cached, and `access: none` keeps them from everyone but jobs.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use futures_util::StreamExt as _;
use rand::Rng as _;
use rust_afariano_ci::ArtifactsAccess;
use rust_afariano_proto as proto;
use sha2::{Digest, Sha256};
use sqlx::{FromRow, PgConnection, PgPool};
use tokio::io::AsyncWriteExt as _;

use crate::access::Role;
use crate::app::AppState;
use crate::error::{AppError, AppResult, bad};
use crate::models::{JOB_COLS, Job};
use crate::util::ref_slug;

/// `jobs.failure_reason` of a job not run because artifacts it needs are gone (GitLab's).
pub const FAILURE_REASON: &str = "missing_dependency_failure";

/// An upload that sends nothing for this long is dropped.
const UPLOAD_IDLE: Duration = Duration::from_secs(300);
/// An upload may take this long in all (as long as the runner waits for it).
const UPLOAD_DEADLINE: Duration = Duration::from_secs(1800);
/// Uploads received at the same time, all jobs together; others wait for a turn.
const MAX_UPLOADS: usize = 16;
/// How long an upload waits for a turn before `503` (the runner tries again).
const UPLOAD_QUEUE: Duration = Duration::from_secs(60);
/// While receiving, the job must still be running: checked again every this many bytes.
const RECHECK_BYTES: u64 = 16 << 20;

/// Uploads under way (in [`AppState`]).
pub struct Uploads {
    /// Jobs with an upload under way: one at a time each.
    jobs: std::sync::Mutex<std::collections::BTreeSet<i64>>,
    slots: tokio::sync::Semaphore,
}

impl Default for Uploads {
    fn default() -> Self {
        Self { jobs: Default::default(), slots: tokio::sync::Semaphore::new(MAX_UPLOADS) }
    }
}

/// A job's place in [`Uploads::jobs`], given back when dropped (also when the client goes
/// away and the request is dropped).
struct Uploading<'a>(&'a Uploads, i64);

impl<'a> Uploading<'a> {
    fn start(uploads: &'a Uploads, job_id: i64) -> Option<Self> {
        // Not `then_some(Self(..))`: that builds (and drops, releasing the job) a guard
        // even when the job is already uploading.
        let inserted = uploads.jobs.lock().unwrap_or_else(|e| e.into_inner()).insert(job_id);
        inserted.then(|| Self(uploads, job_id))
    }
}

impl Drop for Uploading<'_> {
    fn drop(&mut self) {
        self.0.jobs.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.1);
    }
}

/// A file removed when dropped unless [`Self::keep`] was called: an upload that fails, or
/// whose request is dropped half way, leaves nothing behind.
struct TempFile(Option<PathBuf>);

impl TempFile {
    fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// `expire_in` beyond this counts as this (keeps timestamps in range).
const MAX_EXPIRE_SECS: u64 = 100 * 366 * 86_400;

#[derive(Debug, Clone, FromRow)]
pub struct Artifact {
    pub job_id: i64,
    /// Under [`root`]: `<bucket>/<name>`, a name the server made.
    pub file: String,
    pub filename: String,
    pub size: i64,
    pub sha256: String,
    pub access: String,
    pub expire_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
    pub deleted_reason: Option<String>,
}

pub const ARTIFACT_COLS: &str =
    "job_id, file, filename, size, sha256, access, expire_at, created_at, deleted_at, deleted_reason";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Available,
    Expired,
    Deleted,
}

impl Artifact {
    pub fn status(&self) -> Status {
        match (&self.deleted_at, self.deleted_reason.as_deref()) {
            (Some(_), Some("deleted")) => Status::Deleted,
            (Some(_), _) => Status::Expired,
            (None, _) if self.expire_at.is_some_and(|t| t <= Utc::now()) => Status::Expired,
            (None, _) => Status::Available,
        }
    }

    /// An unknown value counts as `none`, the strictest.
    pub fn access(&self) -> ArtifactsAccess {
        ArtifactsAccess::parse(&self.access).unwrap_or(ArtifactsAccess::None)
    }

    /// Why they cannot be downloaded (naming the job), or `None` while they can.
    pub fn gone(&self, job_name: &str) -> Option<String> {
        let what = format!("the artifacts of `{job_name}` (job #{})", self.job_id);
        match self.status() {
            Status::Available => None,
            Status::Deleted => Some(format!("{what} were deleted")),
            Status::Expired => Some(match self.expire_at {
                Some(t) => format!("{what} expired at {} (`artifacts:expire_in`)", t.format("%Y-%m-%d %H:%M UTC")),
                None => format!("{what} expired"),
            }),
        }
    }
}

/// May someone with `role` in the repository download artifacts with this `access`? For
/// `none`, nobody may, administrators included: only the jobs that depend on them.
pub fn may_download(access: ArtifactsAccess, role: Role) -> bool {
    match access {
        ArtifactsAccess::All => role >= Role::Read,
        ArtifactsAccess::Developer => role >= Role::Write,
        ArtifactsAccess::Maintainer => role >= Role::Maintain,
        ArtifactsAccess::None => false,
    }
}

/// Who may download, in words (job page).
pub fn access_label(access: ArtifactsAccess) -> &'static str {
    match access {
        ArtifactsAccess::All => "Everyone who can read the repository",
        ArtifactsAccess::Developer => "Members with write access",
        ArtifactsAccess::Maintainer => "Maintainers",
        ArtifactsAccess::None => "Only the jobs that need them",
    }
}

/// The `403` message for someone `access` keeps out.
pub fn denied(access: ArtifactsAccess) -> AppError {
    AppError::Denied(match access {
        ArtifactsAccess::None => "These artifacts are for jobs only (`artifacts:access: none`).".into(),
        a => format!("Only {} may download these artifacts.", access_label(a).to_lowercase()),
    })
}

pub fn root(data_dir: &Path) -> PathBuf {
    data_dir.join("artifacts")
}

/// Where a stored file is, if `file` has the shape of a name this module makes
/// (`<digits>/<name>`, no other separators): a row can never point elsewhere.
fn path_of(data_dir: &Path, file: &str) -> Option<PathBuf> {
    let safe = |c: &str| {
        !c.is_empty()
            && !c.starts_with('.')
            && c.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    let (bucket, name) = file.split_once('/')?;
    (bucket.bytes().all(|b| b.is_ascii_digit()) && !bucket.is_empty() && safe(name))
        .then(|| root(data_dir).join(bucket).join(name))
}

async fn remove_file(data_dir: &Path, file: &str) {
    if let Some(path) = path_of(data_dir, file)
        && let Err(e) = tokio::fs::remove_file(&path).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(file, "removing an artifacts file: {e}");
    }
}

pub async fn get(db: &PgPool, job_id: i64) -> sqlx::Result<Option<Artifact>> {
    sqlx::query_as(sql!("SELECT {ARTIFACT_COLS} FROM job_artifacts WHERE job_id = $1"))
        .bind(job_id)
        .fetch_optional(db)
        .await
}

/// The artifacts of these jobs (any status).
pub async fn of_jobs(db: &PgPool, job_ids: &[i64]) -> sqlx::Result<Vec<Artifact>> {
    sqlx::query_as(sql!("SELECT {ARTIFACT_COLS} FROM job_artifacts WHERE job_id = ANY($1)"))
        .bind(job_ids)
        .fetch_all(db)
        .await
}

/// The jobs of `job`'s pipeline whose artifacts it downloads, each in its latest run (a
/// retried job's new run replaces the old one, as in GitLab): those its plan names
/// (`dependencies`, or `needs`), else every job of an earlier stage.
pub async fn dependency_jobs(conn: &mut PgConnection, job: &Job) -> sqlx::Result<Vec<Job>> {
    let jobs: Vec<Job> = sqlx::query_as(sql!(
        "SELECT {JOB_COLS} FROM jobs WHERE pipeline_id = $1 AND NOT retried AND id <> $2 ORDER BY stage_idx, id"
    ))
    .bind(job.pipeline_id)
    .bind(job.id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(match &job.spec.0.dependencies {
        Some(names) => jobs.into_iter().filter(|j| names.contains(&j.name)).collect(),
        None => jobs.into_iter().filter(|j| j.stage_idx < job.stage_idx).collect(),
    })
}

/// What a job downloads when it starts.
#[derive(Debug, Default)]
pub struct Downloads {
    pub list: Vec<proto::ArtifactDownload>,
    /// Dependencies whose artifacts existed and are gone (expired, deleted, lost), or
    /// whose latest run (a retry) did not finish well and kept none while an earlier run
    /// did: the job must not run. A dependency that kept nothing otherwise (no
    /// `artifacts:`, nothing matched, failed before uploading) is not missing, as in GitLab.
    pub missing: Vec<String>,
    /// Dependencies whose latest run has not finished (a retry, with the job played or
    /// retried meanwhile): the job waits for them, pending, so it gets their artifacts.
    pub waiting: Vec<String>,
}

pub async fn downloads(conn: &mut PgConnection, data_dir: &Path, job: &Job) -> sqlx::Result<Downloads> {
    let deps = dependency_jobs(conn, job).await?;
    let mut out = Downloads::default();
    if deps.is_empty() {
        return Ok(out);
    }
    let ids: Vec<i64> = deps.iter().map(|j| j.id).collect();
    let rows: Vec<Artifact> = sqlx::query_as(sql!("SELECT {ARTIFACT_COLS} FROM job_artifacts WHERE job_id = ANY($1)"))
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await?;
    let names: Vec<&str> = deps.iter().map(|j| j.name.as_str()).collect();
    // Dependencies an earlier (retried) run of which kept artifacts.
    let kept_before: HashSet<String> = sqlx::query_scalar(
        "SELECT DISTINCT j.name FROM jobs j JOIN job_artifacts a ON a.job_id = j.id \
         WHERE j.pipeline_id = $1 AND j.retried AND j.name = ANY($2)",
    )
    .bind(job.pipeline_id)
    .bind(&names)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    for dep in &deps {
        if matches!(dep.status.as_str(), "created" | "pending" | "running") {
            out.waiting.push(format!("`{}` (job #{})", dep.name, dep.id));
            continue;
        }
        let Some(a) = rows.iter().find(|a| a.job_id == dep.id) else {
            if dep.status != "success" && kept_before.contains(&dep.name) {
                out.missing.push(format!(
                    "the latest run of `{}` (job #{}) ended {} without artifacts, and those of its earlier run \
                     are not used",
                    dep.name, dep.id, dep.status
                ));
            }
            continue;
        };
        if let Some(why) = a.gone(&dep.name) {
            out.missing.push(why);
            continue;
        }
        let on_disk = match path_of(data_dir, &a.file) {
            Some(p) => tokio::fs::metadata(&p).await.is_ok_and(|m| m.is_file()),
            None => false,
        };
        if !on_disk {
            out.missing.push(format!("the artifacts of `{}` (job #{}) are missing on the server", dep.name, dep.id));
            continue;
        }
        out.list.push(proto::ArtifactDownload {
            job_id: dep.id,
            job_name: dep.name.clone(),
            size: a.size as u64,
            sha256: a.sha256.clone(),
        });
    }
    Ok(out)
}

/// The job's log note when it is not run for [`Downloads::missing`].
pub fn missing_note(missing: &[String]) -> String {
    format!(
        "Not run: {}. A job runs only with the artifacts of the jobs it depends on; retry those jobs to make \
         new ones, then retry this one.",
        missing.join("; ")
    )
}

/// Only a runner that declared [`proto::FEATURE_ARTIFACTS`] may take this job.
pub fn needs_feature(job: &Job, downloads: &Downloads) -> bool {
    job.spec.0.artifacts.is_some() || !downloads.list.is_empty()
}

/// For the page of a pending job: why no runner takes it, when that is artifacts.
pub async fn waiting_reason(state: &AppState, job: &Job) -> sqlx::Result<Option<String>> {
    if job.status != "pending" {
        return Ok(None);
    }
    let mut conn = state.db.acquire().await?;
    let downloads = downloads(&mut conn, &state.cfg.data_dir, job).await?;
    if !downloads.waiting.is_empty() {
        return Ok(Some(format!(
            "This job waits for {} to finish: it needs the artifacts of the latest run.",
            downloads.waiting.join(", ")
        )));
    }
    if !needs_feature(job, &downloads) {
        return Ok(None);
    }
    let capable: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM runners WHERE $1 = ANY(features) AND NOT paused \
         AND contacted_at > now() - interval '2 minutes')",
    )
    .bind(proto::FEATURE_ARTIFACTS)
    .fetch_one(&mut *conn)
    .await?;
    Ok((!capable).then(|| {
        "This job uploads or downloads artifacts, and no runner online supports them: it waits for one that \
         does (rust-afariano-runner with artifacts support; older runners keep taking the other jobs)."
            .to_string()
    }))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `artifacts:name` as a download file name: predefined variables that hold no secret are
/// expanded (others become empty), anything but `[A-Za-z0-9._-]` becomes `_`.
async fn download_name(state: &AppState, job: &Job, template: Option<&str>) -> anyhow::Result<String> {
    let raw = match template {
        None => String::new(),
        Some(t) => {
            let p = crate::pipelines::get_pipeline(state, job.pipeline_id).await?;
            let repo = state.repo_by_id(job.repo_id).await?;
            let short = p.sha.chars().take(8).collect::<String>();
            let mut vars = BTreeMap::new();
            let ref_var = if p.ref_is_tag { "CI_COMMIT_TAG" } else { "CI_COMMIT_BRANCH" };
            for (k, v) in [
                ("CI_JOB_NAME", job.name.clone()),
                ("CI_JOB_NAME_SLUG", ref_slug(&job.name)),
                ("CI_JOB_ID", job.id.to_string()),
                ("CI_JOB_STAGE", job.stage.clone()),
                ("CI_COMMIT_REF_NAME", p.ref_name.clone()),
                ("CI_COMMIT_REF_SLUG", ref_slug(&p.ref_name)),
                (ref_var, p.ref_name.clone()),
                ("CI_COMMIT_SHA", p.sha.clone()),
                ("CI_COMMIT_SHORT_SHA", short),
                ("CI_PIPELINE_ID", p.id.to_string()),
                ("CI_PIPELINE_IID", p.iid.to_string()),
                ("CI_PROJECT_NAME", repo.name.clone()),
            ] {
                vars.insert(k.to_string(), proto::Variable { key: k.into(), value: v, file: false, masked: false });
            }
            crate::pipelines::expand(t, &vars)
        }
    };
    Ok(format!("{}.tar.gz", safe_name(&raw)))
}

fn safe_name(s: &str) -> String {
    let cleaned: String =
        s.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' }).collect();
    let mut name = cleaned.trim_start_matches(['.', '_', '-']).to_string();
    name.truncate(100);
    if name.is_empty() { "artifacts".into() } else { name }
}

/// `PUT /api/v1/runner/jobs/{id}/artifacts`: the job's archive, streamed to disk (never
/// held in memory) and cut off at the configured size. The caller checked the job token.
/// Access and expiry come from the job's own plan, never from the runner.
pub async fn upload(
    state: &AppState,
    job_id: i64,
    body: Body,
    length: Option<u64>,
) -> AppResult<proto::ArtifactsUploaded> {
    let job = crate::pipelines::get_job(state, job_id).await?;
    let Some(spec) = job.spec.0.artifacts.clone() else {
        return Err(bad("this job has no `artifacts:paths`: nothing to upload"));
    };
    let max = state.cfg.artifacts_max_size();
    let too_large = || {
        AppError::TooLarge(format!(
            "the artifacts are larger than the {} MiB this server accepts (RUST_AFARIANO_ARTIFACTS_MAX_SIZE_MB)",
            state.cfg.artifacts_max_size_mb
        ))
    };
    if length.is_some_and(|l| l > max) {
        return Err(too_large());
    }
    if let Some(a) = get(&state.db, job.id).await?
        && a.status() == Status::Deleted
    {
        return Err(deleted_while_running());
    }
    // One upload per job at a time, a few for all jobs together: a job script holds its
    // job's token and could otherwise open any number of slow uploads.
    let _uploading = Uploading::start(&state.artifact_uploads, job.id)
        .ok_or_else(|| AppError::Conflict("an upload of this job's artifacts is already under way".into()))?;
    let _slot = tokio::time::timeout(UPLOAD_QUEUE, state.artifact_uploads.slots.acquire())
        .await
        .map_err(|_| AppError::Busy("too many artifact uploads at the moment; try again later".into()))?
        .map_err(|e| AppError::Internal(e.into()))?;
    let root = root(&state.cfg.data_dir);
    let mut rnd = [0u8; 8];
    rand::rng().fill_bytes(&mut rnd);
    let name = format!("{}-{}.tar.gz", job.id, hex(&rnd));
    let file = format!("{}/{name}", job.id / 1000);
    let tmp_dir = root.join("tmp");
    tokio::fs::create_dir_all(&tmp_dir).await?;
    let part = tmp_dir.join(format!("{name}.part"));
    let part_guard = TempFile(Some(part.clone()));
    let (size, sha256) = receive(state, job.id, body, &part, max).await?.ok_or_else(too_large)?;
    let dest = path_of(&state.cfg.data_dir, &file).expect("a name made here");
    if let Some(dir) = dest.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let dest_guard = TempFile(Some(dest.clone()));
    tokio::fs::rename(&part, &dest).await?;
    part_guard.keep();
    let filename = download_name(state, &job, spec.name.as_deref()).await?;
    let expire_at = spec.expire_in_secs.map(|s| Utc::now() + chrono::Duration::seconds(s.min(MAX_EXPIRE_SECS) as i64));
    let old = record(state, &job, &file, &filename, size, &sha256, spec.access, expire_at).await??;
    dest_guard.keep();
    if let Some(old) = old.filter(|o| *o != file) {
        remove_file(&state.cfg.data_dir, &old).await;
    }
    Ok(proto::ArtifactsUploaded { size, sha256, expire_at: expire_at.map(|t| t.to_rfc3339()) })
}

fn deleted_while_running() -> AppError {
    AppError::Gone("a maintainer deleted this job's artifacts while it ran: they are not uploaded again".into())
}

/// Streams `body` into `part`, within [`UPLOAD_DEADLINE`] and while job `job_id` runs.
/// `Ok(None)`: it went past `max`.
async fn receive(state: &AppState, job_id: i64, body: Body, part: &Path, max: u64) -> AppResult<Option<(u64, String)>> {
    let deadline = tokio::time::Instant::now() + UPLOAD_DEADLINE;
    let mut f = tokio::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(part).await?;
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut next_check = RECHECK_BYTES;
    let mut magic: Vec<u8> = Vec::with_capacity(2);
    let mut stream = body.into_data_stream();
    loop {
        let wait = UPLOAD_IDLE.min(deadline.saturating_duration_since(tokio::time::Instant::now()));
        let next = tokio::time::timeout(wait, stream.next()).await.map_err(|_| {
            if tokio::time::Instant::now() >= deadline {
                bad("the upload took longer than 30 minutes")
            } else {
                bad("the upload stalled: nothing received for 5 minutes")
            }
        })?;
        let Some(chunk) = next else { break };
        let chunk = chunk.map_err(|e| bad(format!("the upload was interrupted: {e}")))?;
        size += chunk.len() as u64;
        if size > max {
            return Ok(None);
        }
        if size >= next_check {
            next_check = size + RECHECK_BYTES;
            let running: Option<bool> = sqlx::query_scalar("SELECT status = 'running' FROM jobs WHERE id = $1")
                .bind(job_id)
                .fetch_optional(&state.db)
                .await?;
            if running != Some(true) {
                return Err(AppError::Unauthorized);
            }
        }
        if magic.len() < 2 {
            magic.extend(chunk.iter().take(2 - magic.len()));
        }
        hasher.update(&chunk);
        f.write_all(&chunk).await?;
    }
    if magic != [0x1f, 0x8b] {
        return Err(bad("artifacts must be a gzip-compressed tar archive"));
    }
    f.flush().await?;
    f.sync_all().await?;
    Ok(Some((size, hex(&hasher.finalize()))))
}

/// Writes the row while the job still runs (its token was checked when the upload began,
/// which may be a while ago). `Ok(Ok(old file))`; `Ok(Err)` when the job is over.
#[allow(clippy::too_many_arguments)]
async fn record(
    state: &AppState,
    job: &Job,
    file: &str,
    filename: &str,
    size: u64,
    sha256: &str,
    access: ArtifactsAccess,
    expire_at: Option<DateTime<Utc>>,
) -> AppResult<Result<Option<String>, AppError>> {
    let mut tx = state.db.begin().await?;
    // Locks the job: its uploads (and its finish) take turns.
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM jobs WHERE id = $1 FOR UPDATE")
        .bind(job.id)
        .fetch_optional(&mut *tx)
        .await?;
    if status.as_deref() != Some("running") {
        return Ok(Err(AppError::Unauthorized));
    }
    let existing: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT file, deleted_reason FROM job_artifacts WHERE job_id = $1")
            .bind(job.id)
            .fetch_optional(&mut *tx)
            .await?;
    // A maintainer's delete holds (e.g. a leaked plan revoked while its job still ran).
    if existing.as_ref().is_some_and(|(_, reason)| reason.as_deref() == Some("deleted")) {
        return Ok(Err(deleted_while_running()));
    }
    let old = existing.filter(|(_, reason)| reason.is_none()).map(|(file, _)| file);
    sqlx::query(
        "INSERT INTO job_artifacts (job_id, file, filename, size, sha256, access, expire_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) \
         ON CONFLICT (job_id) DO UPDATE SET file = EXCLUDED.file, filename = EXCLUDED.filename, \
         size = EXCLUDED.size, sha256 = EXCLUDED.sha256, access = EXCLUDED.access, expire_at = EXCLUDED.expire_at, \
         created_at = now(), deleted_at = NULL, deleted_reason = NULL",
    )
    .bind(job.id)
    .bind(file)
    .bind(filename)
    .bind(size as i64)
    .bind(sha256)
    .bind(access.as_str())
    .bind(expire_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Ok(old))
}

/// The archive as a download: an attachment with a fixed, safe name and type, never
/// cached, never rendered. The caller decided who may have it.
pub async fn response(state: &AppState, a: &Artifact, job_name: &str) -> AppResult<Response> {
    if let Some(why) = a.gone(job_name) {
        return Err(AppError::Gone(why));
    }
    let missing =
        || AppError::Gone(format!("the artifacts of `{job_name}` (job #{}) are missing on the server", a.job_id));
    let path = path_of(&state.cfg.data_dir, &a.file).ok_or_else(missing)?;
    let f = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(missing()),
        Err(e) => return Err(e.into()),
    };
    let len = f.metadata().await?.len();
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{}\"", safe_name(&a.filename)))
        .map_err(|e| AppError::Internal(e.into()))?;
    Ok((
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(proto::ARTIFACTS_CONTENT_TYPE)),
            (header::CONTENT_LENGTH, HeaderValue::from(len)),
            (header::CONTENT_DISPOSITION, disposition),
            (header::CACHE_CONTROL, HeaderValue::from_static("private, no-store")),
            (header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("default-src 'none'; sandbox")),
        ],
        Body::from_stream(tokio_util::io::ReaderStream::new(f)),
    )
        .into_response())
}

/// Removes the file of a job's artifacts; the row stays (`deleted`), so the jobs that need
/// them fail. `false` when there was nothing to delete.
pub async fn delete(state: &AppState, job_id: i64) -> sqlx::Result<bool> {
    let file: Option<String> = sqlx::query_scalar(
        "UPDATE job_artifacts SET deleted_at = now(), deleted_reason = 'deleted' \
         WHERE job_id = $1 AND deleted_at IS NULL RETURNING file",
    )
    .bind(job_id)
    .fetch_optional(&state.db)
    .await?;
    if let Some(f) = &file {
        remove_file(&state.cfg.data_dir, f).await;
    }
    Ok(file.is_some())
}

/// Deletes the files whose `expire_in` has passed (called every minute). Downloads and
/// hand-outs check the time themselves, so nothing is served late in between.
pub async fn expire(state: &AppState) -> sqlx::Result<()> {
    let expired: Vec<(i64, String)> = sqlx::query_as(
        "UPDATE job_artifacts SET deleted_at = now(), deleted_reason = 'expired' \
         WHERE deleted_at IS NULL AND expire_at <= now() RETURNING job_id, file",
    )
    .fetch_all(&state.db)
    .await?;
    for (job_id, file) in expired {
        remove_file(&state.cfg.data_dir, &file).await;
        tracing::info!(job = job_id, "artifacts expired");
    }
    Ok(())
}

/// The files of a repository's jobs: read before deleting it, removed after
/// ([`remove_files`]); the rows go with the jobs.
pub async fn repo_files(db: &PgPool, repo_id: i64) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT a.file FROM job_artifacts a JOIN jobs j ON j.id = a.job_id WHERE j.repo_id = $1 AND a.deleted_at IS NULL",
    )
    .bind(repo_id)
    .fetch_all(db)
    .await
}

pub async fn remove_files(data_dir: &Path, files: &[String]) {
    for f in files {
        remove_file(data_dir, f).await;
    }
}

/// At startup: drops unfinished uploads, and files no row points to any more (left
/// behind when the server stopped between deleting rows and files).
pub async fn sweep(state: &AppState) -> anyhow::Result<()> {
    let root = root(&state.cfg.data_dir);
    let _ = tokio::fs::remove_dir_all(root.join("tmp")).await;
    let known: HashSet<String> =
        sqlx::query_scalar::<_, String>("SELECT file FROM job_artifacts WHERE deleted_at IS NULL")
            .fetch_all(&state.db)
            .await?
            .into_iter()
            .collect();
    let mut removed = 0usize;
    let mut buckets = tokio::fs::read_dir(&root).await?;
    while let Some(bucket) = buckets.next_entry().await? {
        if !bucket.file_type().await?.is_dir() {
            continue;
        }
        let prefix = bucket.file_name().to_string_lossy().into_owned();
        let mut files = tokio::fs::read_dir(bucket.path()).await?;
        while let Some(f) = files.next_entry().await? {
            let key = format!("{prefix}/{}", f.file_name().to_string_lossy());
            if !known.contains(&key) {
                let _ = tokio::fs::remove_file(f.path()).await;
                removed += 1;
            }
        }
    }
    if removed > 0 {
        tracing::info!(removed, "removed artifacts files no job refers to");
    }
    Ok(())
}

#[cfg(test)]
mod db_tests;

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn stored_names_stay_in_the_artifacts_directory() {
        let d = Path::new("/data");
        assert_eq!(path_of(d, "12/12345-00ff.tar.gz"), Some(PathBuf::from("/data/artifacts/12/12345-00ff.tar.gz")));
        for bad in ["", "12", "../x/y", "12/../y", "12/.hidden", "/etc/passwd", "12/a/b", "x1/a", "12/a b", "12/"] {
            assert_eq!(path_of(d, bad), None, "{bad}");
        }
    }

    #[test]
    fn download_names_are_safe() {
        assert_eq!(safe_name("plan-main"), "plan-main");
        assert_eq!(safe_name(""), "artifacts");
        assert_eq!(safe_name("../../etc/passwd"), "etc_passwd");
        assert_eq!(safe_name("a\"b\r\nc"), "a_b__c");
        assert_eq!(safe_name("…"), "artifacts");
        assert_eq!(safe_name(&"x".repeat(300)).len(), 100);
    }

    #[test]
    fn access_levels() {
        use ArtifactsAccess::*;
        for (access, role, ok) in [
            (All, Role::Read, true),
            (Developer, Role::Read, false),
            (Developer, Role::Write, true),
            (Maintainer, Role::Write, false),
            (Maintainer, Role::Maintain, true),
            (None, Role::Maintain, false),
        ] {
            assert_eq!(may_download(access, role), ok, "{access:?} {role:?}");
        }
    }
}
