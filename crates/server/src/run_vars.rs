//! Run variables: those given when a pipeline is started (*Run pipeline*, the API, or a
//! job with its `CI_JOB_TOKEN`), stored with the pipeline in `pipelines.variables`.
//!
//! - Names: never a predefined variable's (`CI`, `CI_*`, `GITLAB_*`), so whoever starts a
//!   pipeline cannot make its jobs see another `GITLAB_USER_LOGIN` or `CI_COMMIT_REF_NAME`
//!   ([`reserved`]; GitLab allows it unless "restrict pipeline variables" is set).
//! - Which names, per repository ([`Policy`]): any, only those `.gitlab-ci.yml` declares
//!   with a `description`, or none. Checked when a pipeline is created (every path goes
//!   through `pipelines::create`) and again when a runner takes one of its jobs, so a
//!   stricter setting also holds for pipelines started before it.
//! - Secret values are encrypted at rest with the key of the CI/CD variables (an `enc`
//!   entry, `value` empty) and decrypted only when a runner takes a job.
//! - They are removed ([`purge`]) as soon as every job of the pipeline is finished, and
//!   by the background task once the pipeline is older than
//!   `RUST_AFARIANO_SECRET_RUN_VARIABLES_TTL_HOURS` (default 24), finished or not: the
//!   entry keeps its key, with `purged`. A pipeline waiting on a manual job is not
//!   finished, so it keeps them until then.
//! - Afterwards nothing runs with an empty value instead: playing or retrying a job of the
//!   pipeline is refused (`409`, [`SecretsPurged`]), and a job already queued fails when a
//!   runner would take it ([`FAILURE_REASON`]).

use anyhow::Context as _;
use sqlx::types::Json;
use sqlx::{PgExecutor, Postgres, Transaction};

use crate::app::AppState;
use crate::error::AppError;
use crate::models::PipelineVar;
use crate::secrets::Cipher;

/// `jobs.failure_reason` of a job that could not run: its pipeline's secret run variables
/// had been removed when a runner would have taken it.
pub const FAILURE_REASON: &str = "secret_variables_purged";

/// Names a run variable may not have: GitLab's predefined variables, which the server and
/// the runner set (`CI`, `CI_*`, `GITLAB_CI`, `GITLAB_USER_*`, …). Case-sensitive, like
/// variable names.
pub fn reserved(key: &str) -> bool {
    key == "CI" || key.starts_with("CI_") || key.starts_with("GITLAB_")
}

/// Which run variables a repository accepts (`repos.pipeline_variables`, *Settings →
/// General*), like GitLab's "Minimum role to use pipeline variables": a variable can set
/// `BASH_ENV`, `LD_PRELOAD`, `NODE_OPTIONS`, `GIT_*`… and run code before any of the
/// repository's, in jobs that receive protected variables. No deny-list covers them all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// Any name but the predefined ones (as before this setting).
    Any,
    /// Only the top-level `.gitlab-ci.yml` variables with a `description` (those *Run
    /// pipeline* offers), from the commit the pipeline runs; with `options`, one of them.
    Declared,
    /// None at all (GitLab's "No one allowed").
    None,
}

impl Policy {
    pub const ALL: [Policy; 3] = [Policy::Any, Policy::Declared, Policy::None];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::Declared => "declared",
            Self::None => "none",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == s)
    }

    /// Its choice in *Settings*.
    pub fn label(self) -> &'static str {
        match self {
            Self::Any => "Any variable (except predefined names)",
            Self::Declared => "Only those .gitlab-ci.yml declares with a description",
            Self::None => "None",
        }
    }
}

/// `failure_reason` of a job whose pipeline holds run variables the repository no longer
/// accepts (its setting was made stricter after the pipeline started).
pub const NOT_ACCEPTED_REASON: &str = "run_variables_not_accepted";

/// Run variables the repository's [`Policy`] refuses: the answer (`400`, or the form's
/// error) names the keys, never a value.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct NotAccepted(pub String);

fn quoted<'a>(keys: impl IntoIterator<Item = &'a str>) -> String {
    keys.into_iter().map(|k| format!("`{k}`")).collect::<Vec<_>>().join(", ")
}

/// Whether `policy` accepts the run variables `vars` (`(key, plain value)`) for a pipeline
/// on `ref_name` whose `.gitlab-ci.yml`, at the commit it runs, is `yaml`.
pub fn check<'a>(
    policy: Policy,
    yaml: &str,
    ref_name: &str,
    vars: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<(), NotAccepted> {
    let vars: Vec<(&str, &str)> = vars.into_iter().collect();
    if vars.is_empty() || policy == Policy::Any {
        return Ok(());
    }
    let setting = "(Settings → General → Variables when starting a pipeline)";
    if policy == Policy::None {
        return Err(NotAccepted(format!(
            "{}: this repository accepts no variables when a pipeline is started {setting}",
            quoted(vars.iter().map(|(k, _)| *k))
        )));
    }
    let file = crate::pipelines::CI_FILE;
    let declared = rust_afariano_ci::form_variables(yaml).map_err(|e| {
        NotAccepted(format!(
            "this repository accepts only the variables its {file} declares, and that of `{ref_name}` cannot be \
             read: {e}"
        ))
    })?;
    let undeclared: Vec<&str> =
        vars.iter().map(|(k, _)| *k).filter(|k| !declared.iter().any(|d| d.key == *k)).collect();
    if !undeclared.is_empty() {
        let offered: Vec<&str> = declared.iter().map(|d| d.key.as_str()).filter(|k| !reserved(k)).collect();
        let offered = if offered.is_empty() { "none".to_string() } else { quoted(offered) };
        return Err(NotAccepted(format!(
            "{}: this repository accepts only the variables its {file} declares with a `description` on \
             `{ref_name}` ({offered}) {setting}",
            quoted(undeclared)
        )));
    }
    // A choice among `options` is one of them: values written in the repository.
    for (k, v) in &vars {
        if let Some(d) = declared.iter().find(|d| d.key == *k && !d.options.is_empty())
            && !d.options.iter().any(|o| o == v)
        {
            let options = quoted(d.options.iter().map(String::as_str));
            return Err(NotAccepted(format!("`{k}` must be one of its `options` ({options}) {setting}")));
        }
    }
    Ok(())
}

/// *Run pipeline* ticks *Secret* by default for these names (any case).
const SECRET_SUFFIXES: [&str; 4] = ["_TOKEN", "_PASSWORD", "_SECRET", "_KEY"];

/// Whether *Run pipeline* ticks *Secret* for `key` before anyone touches the box.
pub fn secret_by_name(key: &str) -> bool {
    let key = key.to_ascii_uppercase();
    SECRET_SUFFIXES.iter().any(|s| key.ends_with(s))
}

/// Playing or retrying a job of a pipeline whose secret run variables were removed.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct SecretsPurged(pub String);

/// A failed play or retry as an answer: `409` with the reason when the pipeline's secret
/// run variables were removed, else `otherwise`.
pub fn answer(e: anyhow::Error, otherwise: impl FnOnce(anyhow::Error) -> AppError) -> AppError {
    match e.downcast::<SecretsPurged>() {
        Ok(SecretsPurged(why)) => AppError::Conflict(why),
        Err(e) => otherwise(e),
    }
}

/// Why a job of a pipeline whose secret variables `keys` were removed cannot run.
pub fn purged_note(keys: &[&str], ttl_hours: u32) -> String {
    let keys: Vec<String> = keys.iter().map(|k| format!("`{k}`")).collect();
    format!(
        "The values of this pipeline's secret variables ({}) were removed when it finished, or {ttl_hours} h after \
         it started, so its jobs can no longer run: run a new pipeline.",
        keys.join(", ")
    )
}

/// Refuses to play or retry (or hand out) a job of a pipeline whose secret run variables
/// were removed, or are due to be (`expired`: older than the TTL), whether or not the
/// background task got to them yet. `variables` should be read with the pipeline row
/// locked, so a purge cannot slip in between.
pub fn require_values(variables: &[PipelineVar], expired: bool, ttl_hours: u32) -> Result<(), SecretsPurged> {
    let keys: Vec<&str> =
        variables.iter().filter(|v| v.purged || expired && v.is_secret()).map(|v| v.key.as_str()).collect();
    if keys.is_empty() { Ok(()) } else { Err(SecretsPurged(purged_note(&keys, ttl_hours))) }
}

/// SQL, with the TTL in hours as `$2`: is the pipeline (`created_at`) past it?
pub const EXPIRED: &str = "created_at < now() - make_interval(hours => $2)";

/// The variables as `pipelines.variables` stores them: secret values encrypted, or, when no
/// job will ever run (a `.gitlab-ci.yml` error), not kept at all.
pub fn to_store(cipher: &Cipher, vars: &[PipelineVar], jobs_will_run: bool) -> Vec<PipelineVar> {
    vars.iter()
        .map(|v| {
            if !v.is_secret() {
                return v.clone();
            }
            PipelineVar {
                key: v.key.clone(),
                value: String::new(),
                secret: Some(true),
                enc: jobs_will_run.then(|| cipher.encrypt(&v.value)),
                purged: !jobs_will_run,
            }
        })
        .collect()
}

/// The value a job gets for run variable `v` (`job_spec` refuses removed ones before).
pub fn job_value(cipher: &Cipher, v: &PipelineVar) -> anyhow::Result<String> {
    if v.purged {
        return Err(SecretsPurged(format!("the value of the secret variable `{}` was removed", v.key)).into());
    }
    match &v.enc {
        Some(enc) => cipher.decrypt(enc).with_context(|| format!("decrypting the run variable `{}`", v.key)),
        None => Ok(v.value.clone()),
    }
}

/// `text` (a `.gitlab-ci.yml` error shown on the pipeline page) with `secrets` replaced by
/// `[MASKED]`: a rule like `$A =~ $TOKEN` quotes the value of `$TOKEN` when it is not a
/// valid pattern.
pub fn mask(text: &str, secrets: &[&str]) -> String {
    // A value written `/re/flags` is quoted as the pattern `re` (`\/` unescaped), as
    // `rust_afariano_ci` compiles it; shorter ones would garble the text (as in job logs).
    let mut secrets: Vec<String> = secrets
        .iter()
        .flat_map(|s| [Some(s.to_string()), pattern_source(s)])
        .flatten()
        .filter(|s| s.len() >= 4)
        .collect();
    // Longest first, so a secret that contains another is masked whole.
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    secrets.iter().fold(text.to_string(), |t, s| t.replace(s.as_str(), "[MASKED]"))
}

/// `/re/flags` → `re`, as `rust_afariano_ci` reads a variable holding a pattern.
fn pattern_source(s: &str) -> Option<String> {
    let rest = s.strip_prefix('/')?;
    let end = rest.rfind('/')?;
    rest[end + 1..].chars().all(|c| c.is_ascii_alphabetic()).then(|| rest[..end].replace("\\/", "/"))
}

/// SQL: the pipeline's `variables` with every secret entry's value (encrypted or, from an
/// earlier version, in plain text) removed; key and order stay.
const PURGED: &str = "(SELECT COALESCE(jsonb_agg(CASE WHEN e->>'secret' = 'true' \
     THEN (e - 'enc') || '{\"value\": \"\", \"purged\": true}'::jsonb ELSE e END ORDER BY n), '[]'::jsonb) \
     FROM jsonb_array_elements(variables) WITH ORDINALITY AS t(e, n))";

/// Removes the secret run variable values of `pipeline_id`, if it holds any. Called by
/// `advance` (pipeline row locked) once every job of the pipeline is finished.
pub async fn purge(tx: &mut Transaction<'_, Postgres>, pipeline_id: i64) -> sqlx::Result<bool> {
    let n = sqlx::query(sql!(
        "UPDATE pipelines SET variables = {PURGED}, holds_secrets = FALSE WHERE id = $1 AND holds_secrets"
    ))
    .bind(pipeline_id)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    Ok(n > 0)
}

/// Background task: removes the secret run variable values of every pipeline older than
/// the TTL, and of finished pipelines `advance` did not get to (encrypted at startup from an
/// earlier version, say).
pub async fn purge_due(state: &AppState) -> anyhow::Result<()> {
    let rows: Vec<(i64, i64, i32, bool)> = sqlx::query_as(sql!(
        "UPDATE pipelines p SET variables = {PURGED}, holds_secrets = FALSE \
         WHERE holds_secrets AND (created_at < now() - make_interval(hours => $1) \
           OR NOT EXISTS (SELECT 1 FROM jobs j WHERE j.pipeline_id = p.id AND NOT j.retried \
                          AND j.status IN ('created', 'pending', 'running', 'manual'))) \
         RETURNING id, repo_id, iid, created_at < now() - make_interval(hours => $1)"
    ))
    .bind(state.cfg.secret_run_variables_ttl_hours as i32)
    .fetch_all(&state.db)
    .await?;
    for (id, repo_id, iid, expired) in rows {
        let why = if expired { "older than RUST_AFARIANO_SECRET_RUN_VARIABLES_TTL_HOURS" } else { "finished" };
        tracing::info!(pipeline = id, repo = repo_id, iid, "secret run variables removed: pipeline {why}");
        state.pipeline_changed(repo_id, id);
    }
    Ok(())
}

/// The secret run variables of `job_id`'s pipeline that were removed, if any: then it must
/// not run (see `pipelines::assign`). Its log note.
pub async fn handout_refusal(
    tx: &mut Transaction<'_, Postgres>,
    job_id: i64,
    ttl_hours: u32,
) -> sqlx::Result<Option<String>> {
    let (Json(vars), expired): (Json<Vec<PipelineVar>>, bool) = sqlx::query_as(sql!(
        "SELECT p.variables, p.{EXPIRED} FROM jobs j JOIN pipelines p ON p.id = j.pipeline_id WHERE j.id = $1"
    ))
    .bind(job_id)
    .bind(ttl_hours as i32)
    .fetch_one(&mut **tx)
    .await?;
    Ok(require_values(&vars, expired, ttl_hours).err().map(|e| format!("Not run: {e}")))
}

/// Encrypts the secret run variable values earlier versions stored in plain text (once, at
/// startup). The pipelines are then handled as if this version had started them: the
/// background task removes the values of those that are finished or older than the TTL.
pub async fn encrypt_legacy<'e>(db: impl PgExecutor<'e> + Copy, cipher: &Cipher) -> anyhow::Result<()> {
    let rows: Vec<(i64, Json<Vec<PipelineVar>>)> = sqlx::query_as(
        "SELECT id, variables FROM pipelines WHERE NOT holds_secrets \
         AND jsonb_path_exists(variables, '$[*] ? (@.secret == true && !(exists(@.enc)) && !(exists(@.purged)))')",
    )
    .fetch_all(db)
    .await?;
    let mut n = 0;
    for (id, Json(mut vars)) in rows {
        for v in vars.iter_mut().filter(|v| v.is_secret() && v.enc.is_none() && !v.purged) {
            v.enc = Some(cipher.encrypt(&v.value));
            v.value = String::new();
            n += 1;
        }
        sqlx::query("UPDATE pipelines SET variables = $2, holds_secrets = TRUE WHERE id = $1")
            .bind(id)
            .bind(Json(&vars))
            .execute(db)
            .await?;
    }
    if n > 0 {
        tracing::info!("encrypted {n} secret run variables stored in plain text");
    }
    // Encrypted values whose flag went missing (rolled back to 0.9.0, which drops the
    // column, then upgraded again): flagged again, so they are removed like the others.
    let lost = sqlx::query(
        "UPDATE pipelines SET holds_secrets = TRUE WHERE NOT holds_secrets AND jsonb_path_exists(variables, '$[*] ? (exists(@.enc))')",
    )
    .execute(db)
    .await?
    .rows_affected();
    if lost > 0 {
        tracing::info!("{lost} pipelines hold encrypted secret run variables again marked for removal");
    }
    Ok(())
}

#[cfg(test)]
mod db_tests;
#[cfg(test)]
mod policy_db_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predefined_names_are_reserved() {
        for k in ["CI", "CI_JOB_TOKEN", "CI_COMMIT_REF_NAME", "CI_", "GITLAB_USER_LOGIN", "GITLAB_CI", "GITLAB_"] {
            assert!(reserved(k), "{k}");
        }
        for k in ["CIX", "CICD_TARGET", "ci_job_token", "Gitlab_user_login", "MY_CI_FLAG", "GITLABX", "DEPLOY_TOKEN"] {
            assert!(!reserved(k), "{k}");
        }
    }

    #[test]
    fn secret_by_suffix() {
        for k in ["ADMIN_TOKEN", "DB_PASSWORD", "CLIENT_SECRET", "SSH_KEY", "api_token", "Ssh_Key"] {
            assert!(secret_by_name(k), "{k}");
        }
        for k in ["TOKEN", "TOKENS", "KEYBOARD", "TARGET_ENV", "KEY_ID", "PASSWORD_HINT", "SECRETARY"] {
            assert!(!secret_by_name(k), "{k}");
        }
    }

    fn cipher() -> Cipher {
        use base64::prelude::*;
        Cipher::load(Some(&BASE64_STANDARD.encode([3u8; 32])), &std::env::temp_dir()).unwrap()
    }

    fn var(key: &str, value: &str, secret: bool) -> PipelineVar {
        PipelineVar { key: key.into(), value: value.into(), secret: Some(secret), ..Default::default() }
    }

    fn given_input() -> crate::models::RunVarInput {
        crate::models::RunVarInput { key: "ADMIN_TOKEN".into(), value: "glpat-s3cr3t-value".into(), secret: None }
    }

    #[test]
    fn secret_values_are_stored_encrypted() {
        let c = cipher();
        let given = [var("TARGET", "staging", false), var("ADMIN_TOKEN", "glpat-s3cr3t-value", true)];
        let stored = to_store(&c, &given, true);
        assert_eq!(stored[0].value, "staging");
        assert!(stored[0].enc.is_none());
        assert_eq!(stored[1].value, "", "no plain text left");
        let enc = stored[1].enc.as_deref().unwrap();
        assert!(Cipher::is_encrypted(enc) && !enc.contains("s3cr3t"));
        let json = serde_json::to_string(&stored).unwrap();
        assert!(!json.contains("s3cr3t"), "{json}");
        assert_eq!(job_value(&c, &stored[1]).unwrap(), "glpat-s3cr3t-value");
        assert_eq!(job_value(&c, &stored[0]).unwrap(), "staging");

        let debug = format!("{stored:?} {:?}", crate::models::RunVarInput { secret: Some(true), ..given_input() });
        assert!(!debug.contains("s3cr3t") && !debug.contains("enc:v1:") && debug.contains("staging"), "{debug}");

        // No job will run (YAML error): nothing kept.
        let stored = to_store(&c, &given, false);
        assert!(stored[1].purged && stored[1].enc.is_none() && stored[1].value.is_empty());
        assert!(job_value(&c, &stored[1]).is_err(), "a purged value is never handed out as empty");
    }

    #[test]
    fn purged_values_refuse_play_and_retry() {
        let mut vars = vec![var("TARGET", "staging", false), var("ADMIN_TOKEN", "", true)];
        assert!(require_values(&vars, false, 24).is_ok());
        // Past the TTL, even before the background task removed them.
        let e = require_values(&vars, true, 24).unwrap_err().to_string();
        assert!(e.contains("(`ADMIN_TOKEN`)"), "{e}");
        assert!(require_values(&vars[..1], true, 24).is_ok(), "nothing secret: nothing to refuse");
        vars[1].purged = true;
        let e = require_values(&vars, false, 24).unwrap_err().to_string();
        assert!(e.contains("(`ADMIN_TOKEN`)") && e.contains("24 h") && e.contains("run a new pipeline"), "{e}");
    }

    #[test]
    fn errors_do_not_quote_secrets() {
        let text = "job `a`: `rules:if` `$A =~ $T`: invalid pattern /s3cr3t(value/: unclosed group s3cr3t(";
        assert_eq!(
            mask(text, &["s3cr3t(", "s3cr3t(value", ""]),
            "job `a`: `rules:if` `$A =~ $T`: invalid pattern /[MASKED]/: unclosed group [MASKED]"
        );
        // Written as a pattern: quoted without slashes and flags, `\/` unescaped.
        let text = "`$A =~ $T`: invalid pattern /ab/c(def/: regex parse error: ab/c(def";
        assert_eq!(
            mask(text, &[r"/ab\/c(def/i"]),
            "`$A =~ $T`: invalid pattern /[MASKED]/: regex parse error: [MASKED]"
        );
        assert_eq!(mask("x /a/ y", &["/a/"]), "x /a/ y", "too short to mask");
    }
}
