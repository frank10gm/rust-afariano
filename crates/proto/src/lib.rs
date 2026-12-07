//! Wire types shared by `rust-afariano` and `rust-afariano-runner`.
//!
//! Every runner call is JSON over HTTPS, started by the runner (runners never
//! accept connections, so they work behind NAT):
//!
//! | Call | Auth (`Authorization: Bearer …`) | Body → reply |
//! |---|---|---|
//! | `POST /api/v1/runner/verify` | runner token | [`RunnerHello`] → [`RunnerInfo`] |
//! | `POST /api/v1/runner/jobs/request` | runner token | [`RunnerHello`] → `200` [`JobSpec`] or `204` (long poll, ≤ [`REQUEST_LONG_POLL_SECS`]) |
//! | `PUT /api/v1/runner/jobs/{id}/log?offset=N` | job token | raw log bytes → [`LogAck`] (`409` + [`LogAck`] when `N` ≠ server size) |
//! | `POST /api/v1/runner/jobs/{id}/finish` | job token | [`JobResult`] → `204` |
//! | `GET /api/v1/runner/jobs/{id}/artifacts` | job token of a job that depends on `{id}` | → the archive of job `{id}` (`404` outside the job's dependencies, `410` expired or deleted) |
//! | `PUT /api/v1/runner/jobs/{id}/artifacts` | job token of `{id}` | the archive → `201` [`ArtifactsUploaded`] (`413` beyond [`ArtifactsUpload::max_size`]) |
//!
//! The runner clones with HTTPS basic auth: user [`CI_GIT_USER`], password = job token.
//!
//! **Features.** A runner lists what it can do beyond the basics in
//! [`RunnerHello::features`]. Runners from before artifacts send none (the field is
//! new, and missing means empty), and the server gives them no job that needs one:
//! a job that uploads or downloads artifacts waits for a runner with
//! [`FEATURE_ARTIFACTS`]. New fields of [`JobSpec`] only ever reach runners that
//! declared the feature they belong to.

use serde::{Deserialize, Serialize};

/// Prefix of runner authentication tokens.
pub const RUNNER_TOKEN_PREFIX: &str = "rfr_";
/// Prefix of per-job tokens (valid only while the job runs).
pub const JOB_TOKEN_PREFIX: &str = "rfj_";
/// Prefix of personal access tokens.
pub const PAT_PREFIX: &str = "rfp_";
/// Username a runner uses for git over HTTPS (password = job token).
pub const CI_GIT_USER: &str = "rust-afariano-ci";
/// The server answers `jobs/request` within this many seconds.
pub const REQUEST_LONG_POLL_SECS: u64 = 25;
/// Largest log chunk the server accepts in one `PUT`.
pub const MAX_LOG_CHUNK: usize = 1024 * 1024;
/// A job log is cut (and the job keeps running) beyond this size.
pub const MAX_LOG_SIZE: u64 = 16 * 1024 * 1024;
/// [`RunnerHello::features`] entry: the runner downloads [`JobSpec::dependencies`] and
/// uploads [`JobSpec::artifacts`].
pub const FEATURE_ARTIFACTS: &str = "artifacts";
/// Content type of artifact archives: a gzip-compressed tar, paths relative to the
/// project directory.
pub const ARTIFACTS_CONTENT_TYPE: &str = "application/gzip";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunnerHello {
    /// `rust-afariano-runner` version.
    pub version: String,
    /// e.g. `macos-aarch64`, `linux-x86_64`.
    pub platform: String,
    /// `docker` or `shell`.
    pub executor: String,
    pub hostname: String,
    /// What the runner can do beyond the basics, e.g. [`FEATURE_ARTIFACTS`]. Older
    /// runners do not send it.
    #[serde(default)]
    pub features: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunnerInfo {
    pub id: i64,
    pub name: String,
    pub tags: Vec<String>,
    pub run_untagged: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageSpec {
    pub name: String,
    /// `None` keeps the image's entrypoint; `Some(vec![])` (from `entrypoint: [""]`) clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceSpec {
    pub name: String,
    /// Extra network aliases (`alias:` may list several, comma or space separated).
    /// The runner always adds the ones derived from the image name as GitLab does.
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    /// Service-only variables (`services: [{variables: …}]`), on top of the job's.
    #[serde(default)]
    pub variables: Vec<Variable>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Variable {
    pub key: String,
    pub value: String,
    /// File variable: the runner writes `value` to a file and sets `key` to its path.
    #[serde(default)]
    pub file: bool,
    /// Masked: the runner replaces `value` with `[MASKED]` in the log.
    #[serde(default)]
    pub masked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitSpec {
    /// HTTPS clone URL without credentials, e.g. `https://git.example.com/team/website.git`.
    pub url: String,
    pub sha: String,
    /// Branch or tag name.
    pub ref_name: String,
    pub ref_is_tag: bool,
    /// `GIT_DEPTH`; 0 = full history.
    pub depth: u32,
    /// `GIT_STRATEGY`: `fetch` (default), `clone` or `none`.
    pub strategy: String,
    /// Whether `ref_name` is protected (receives protected variables), as the server
    /// decides it: unlike `CI_COMMIT_REF_PROTECTED`, no job variable can change it. A runner
    /// reuses a checkout only for a job of the same project and the same protection.
    /// `None` from older servers: never reused. Older runners ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_protected: Option<bool>,
    /// The repository's id on the server. A repository deleted and made again under the same
    /// path gets another, so its jobs never reuse the old one's checkout. `None` from older
    /// servers, like `ref_protected`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobSpec {
    pub id: i64,
    /// Job token: bearer for the log/finish calls and git password.
    pub token: String,
    pub name: String,
    pub stage: String,
    pub pipeline_id: i64,
    /// `namespace/name`; the build directory is `<builds_dir>/<project_path>`.
    pub project_path: String,
    pub git: GitSpec,
    /// `None`: runner default image (docker) / ignored (shell).
    pub image: Option<ImageSpec>,
    pub services: Vec<ServiceSpec>,
    pub before_script: Vec<String>,
    pub script: Vec<String>,
    pub after_script: Vec<String>,
    /// Everything the job sees, already merged by precedence (predefined,
    /// YAML global, YAML job, project, pipeline). The runner adds
    /// `CI_PROJECT_DIR`, `CI_BUILDS_DIR` and `CI_RUNNER_*` itself.
    pub variables: Vec<Variable>,
    pub timeout_secs: u64,
    /// Artifacts of earlier jobs to download and extract into the project directory,
    /// in this order, after the checkout and before the script. Only for runners with
    /// [`FEATURE_ARTIFACTS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<ArtifactDownload>,
    /// Files to collect and upload after the script (and `after_script`). Only for
    /// runners with [`FEATURE_ARTIFACTS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<ArtifactsUpload>,
}

/// The artifacts of one earlier job of the same pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactDownload {
    /// `GET /api/v1/runner/jobs/{job_id}/artifacts`, with the downloading job's token.
    pub job_id: i64,
    pub job_name: String,
    /// Archive size in bytes and its SHA-256 (lowercase hex): the runner checks both
    /// before extracting.
    pub size: u64,
    pub sha256: String,
}

/// `artifacts:when`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactsWhen {
    OnSuccess,
    OnFailure,
    Always,
}

/// What the job keeps (`artifacts:` of `.gitlab-ci.yml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactsUpload {
    /// Globs relative to the project directory (`*`, `?`, `[a-z]`, `{a,b}`, `**` for any
    /// depth); a directory matched counts with everything in it. `$VAR`s are expanded by
    /// the runner with the job's variables. Nothing may lead out of the project directory.
    pub paths: Vec<String>,
    /// Globs of files left out, matched against each path on its own (not recursive).
    #[serde(default)]
    pub exclude: Vec<String>,
    pub when: ArtifactsWhen,
    /// Largest archive the server accepts, in bytes.
    pub max_size: u64,
}

/// Answer to an artifacts upload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactsUploaded {
    pub size: u64,
    pub sha256: String,
    /// RFC 3339, or `None`: kept until deleted.
    pub expire_at: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct LogAck {
    /// Bytes the server holds for this log; the next `PUT` must use it as `offset`.
    pub size: u64,
    /// The job was canceled from the UI: stop it and finish with `canceled`.
    pub cancel: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobOutcome {
    Success,
    Failed,
    Canceled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureReason {
    ScriptFailure,
    JobTimeout,
    RunnerSystemFailure,
    /// The artifacts of a job this one depends on are gone (expired or deleted).
    MissingDependencyFailure,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobResult {
    pub outcome: JobOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<FailureReason>,
}

impl FailureReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ScriptFailure => "script_failure",
            Self::JobTimeout => "job_timeout",
            Self::RunnerSystemFailure => "runner_system_failure",
            Self::MissingDependencyFailure => "missing_dependency_failure",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runners from before artifacts send no `features`, and must still be understood.
    #[test]
    fn hello_without_features_means_none() {
        let old = r#"{"version":"0.5.0","platform":"macos-aarch64","executor":"shell","hostname":"studio"}"#;
        let hello: RunnerHello = serde_json::from_str(old).unwrap();
        assert!(hello.features.is_empty());
    }

    /// A job without artifacts serialises exactly as before, so old runners see nothing new.
    #[test]
    fn job_spec_without_artifacts_has_no_new_fields() {
        let spec = JobSpec {
            id: 1,
            token: "rfj_x".into(),
            name: "build".into(),
            stage: "build".into(),
            pipeline_id: 1,
            project_path: "a/b".into(),
            git: GitSpec {
                url: "https://h/a/b.git".into(),
                sha: "0".repeat(40),
                ref_name: "main".into(),
                ref_is_tag: false,
                depth: 20,
                strategy: "fetch".into(),
                ref_protected: None,
                project_id: None,
            },
            image: None,
            services: Vec::new(),
            before_script: Vec::new(),
            script: vec!["true".into()],
            after_script: Vec::new(),
            variables: Vec::new(),
            timeout_secs: 60,
            dependencies: Vec::new(),
            artifacts: None,
        };
        let json = serde_json::to_string(&spec).unwrap();
        assert!(!json.contains("artifacts") && !json.contains("dependencies"), "{json}");
    }
}
