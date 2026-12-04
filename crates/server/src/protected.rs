//! Protected environments, a minimal subset of GitLab's. A repository lists environment
//! names (or patterns with `*`), each with the accounts that may deploy there. A job whose
//! `environment`, as written in `.gitlab-ci.yml` (variables are not expanded), matches an
//! entry runs for someone only if that person is a deployer of every matching entry:
//!
//! - playing a manual job or retrying a job: the person who clicks, refused with 403;
//! - when a runner takes the job: the person it runs for ([`acting_user`]), if any; the
//!   job then fails with `protected_environment` and a note in its log instead.
//!
//! Administrators and maintainers are deployers only when listed. Automatic jobs of a
//! pipeline started by a push or a mirror sync run for nobody and are not held back:
//! who may push decides there (SECURITY.md).

use sqlx::{PgExecutor, Postgres, Transaction};

use crate::app::AppState;
use crate::error::{AppError, AppResult};
use crate::models::{Job, User};
use crate::util::glob_match;

/// `jobs.failure_reason` of a job refused when a runner would have taken it.
pub const FAILURE_REASON: &str = "protected_environment";

/// One protected environment, with the accounts that may deploy there.
#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    /// Deployers whose accounts are not disabled.
    pub deployers: Vec<i64>,
}

impl Entry {
    pub fn matches(&self, environment: &str) -> bool {
        glob_match(&self.name, environment)
    }
}

/// A repository's protected environments.
#[derive(Debug, Clone, Default)]
pub struct Rules(pub Vec<Entry>);

impl Rules {
    pub async fn load<'e>(db: impl PgExecutor<'e>, repo_id: i64) -> sqlx::Result<Self> {
        let rows: Vec<(String, Vec<i64>)> = sqlx::query_as(
            "SELECT e.name, COALESCE(array_agg(d.user_id ORDER BY d.user_id) \
                    FILTER (WHERE d.user_id IS NOT NULL AND NOT u.disabled), '{}') \
             FROM protected_environments e \
             LEFT JOIN protected_environment_deployers d ON d.environment_id = e.id \
             LEFT JOIN users u ON u.id = d.user_id \
             WHERE e.repo_id = $1 GROUP BY e.id, e.name ORDER BY e.name",
        )
        .bind(repo_id)
        .fetch_all(db)
        .await?;
        Ok(Self(rows.into_iter().map(|(name, deployers)| Entry { name, deployers }).collect()))
    }

    /// The first entry protecting `environment`, if any.
    pub fn protecting(&self, environment: &str) -> Option<&Entry> {
        self.0.iter().find(|e| e.matches(environment))
    }

    /// The first entry matching `environment` that does not list `user_id`, if any. With
    /// several matching entries, a deployer must be listed in each of them.
    pub fn refusing(&self, environment: &str, user_id: i64) -> Option<&Entry> {
        self.0.iter().find(|e| e.matches(environment) && !e.deployers.contains(&user_id))
    }

    /// Why `user_id` may not play or retry a job deploying to `environment`; empty if they may.
    pub fn lock(&self, environment: &str, user_id: i64) -> String {
        match self.refusing(environment, user_id) {
            Some(e) => format!(
                "Only the deployers of the protected environment {} can run or retry this job.",
                describe(environment, &e.name)
            ),
            None => String::new(),
        }
    }
}

/// `production`, or `review/app` (protected as `review/*`).
fn describe(environment: &str, pattern: &str) -> String {
    if environment == pattern { environment.to_string() } else { format!("{environment} (protected as {pattern})") }
}

/// How the person a job runs for came to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Actor {
    /// Started the pipeline in the web UI or through the API.
    Creator,
    /// Played the manual job.
    Player,
    /// Retried the job.
    Retrier,
    /// Retried an earlier job of the pipeline that this one waits on.
    Restarter,
}

impl Actor {
    /// Of a job with `started_by` set: what that person did to it.
    pub fn of_started(retry_of: Option<i64>, when: &str) -> Self {
        match (retry_of, when) {
            (Some(_), _) => Actor::Retrier,
            (None, "manual") => Actor::Player,
            (None, _) => Actor::Restarter,
        }
    }

    /// Shown next to the person on the job page.
    pub fn label(self) -> &'static str {
        match self {
            Actor::Creator => "Started by",
            Actor::Player => "Played by",
            Actor::Retrier => "Retried by",
            Actor::Restarter => "Started by",
        }
    }

    fn did(self) -> &'static str {
        match self {
            Actor::Creator => "started this pipeline",
            Actor::Player => "ran this job",
            Actor::Retrier => "retried this job",
            Actor::Restarter => "retried an earlier job of this pipeline that this one waits on",
        }
    }
}

/// The person a job runs for, as protected environments see it: who played or retried it
/// (or retried a job it waits on), else who started its pipeline in the web UI or through
/// the API (a job token's pipeline counts as the API). The person is `None` when that
/// account has been deleted since. `None` for the automatic jobs of a pipeline started by a
/// push or a mirror sync, or by one of their jobs with its token.
pub fn acting_user(
    started_by: Option<i64>,
    retry_of: Option<i64>,
    when: &str,
    source: &str,
    created_by: Option<i64>,
    parent_job_id: Option<i64>,
) -> Option<(Option<i64>, Actor)> {
    match started_by {
        Some(id) => Some((Some(id), Actor::of_started(retry_of, when))),
        None if matches!(source, "web" | "api") => match (created_by, parent_job_id) {
            (Some(id), _) => Some((Some(id), Actor::Creator)),
            (None, None) => Some((None, Actor::Creator)),
            (None, Some(_)) => None,
        },
        None => None,
    }
}

/// When a runner would take job `job_id`: the note for its log if it must not run because
/// the person it runs for may not deploy to its environment.
pub async fn handout_refusal(tx: &mut Transaction<'_, Postgres>, job_id: i64) -> sqlx::Result<Option<String>> {
    type Row = (i64, String, Option<i64>, Option<i64>, String, String, Option<i64>, Option<i64>);
    let row: Option<Row> = sqlx::query_as(
        "SELECT j.repo_id, j.environment, j.started_by, j.retry_of, j.\"when\", p.source, p.created_by, \
         p.parent_job_id FROM jobs j JOIN pipelines p ON p.id = j.pipeline_id \
         WHERE j.id = $1 AND j.environment IS NOT NULL",
    )
    .bind(job_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((repo_id, env, started_by, retry_of, when, source, created_by, parent_job_id)) = row else {
        return Ok(None);
    };
    let Some((user_id, actor)) = acting_user(started_by, retry_of, &when, &source, created_by, parent_job_id) else {
        return Ok(None);
    };
    let rules = Rules::load(&mut **tx, repo_id).await?;
    // A deleted account is a deployer of nothing.
    let refusing = match user_id {
        Some(id) => rules.refusing(&env, id),
        None => rules.protecting(&env),
    };
    let Some(entry) = refusing else { return Ok(None) };
    let email: Option<String> = match user_id {
        Some(id) => {
            sqlx::query_scalar("SELECT email FROM users WHERE id = $1").bind(id).fetch_optional(&mut **tx).await?
        }
        None => None,
    };
    Ok(Some(format!(
        "Not run: {} {}, but only the deployers of the protected environment {} may deploy there \
         (Settings → Protected environments). One of them can retry this job.",
        email.as_deref().unwrap_or("a deleted account"),
        actor.did(),
        describe(&env, &entry.name),
    )))
}

/// Playing or retrying `job` as `user`: `403` with the reason when the job deploys to a
/// protected environment `user` is not a deployer of.
pub async fn require_deployer(state: &AppState, job: &Job, user: &User) -> AppResult<()> {
    let Some(env) = job.environment.as_deref() else { return Ok(()) };
    let rules = Rules::load(&state.db, job.repo_id).await?;
    match rules.refusing(env, user.id) {
        None => Ok(()),
        Some(e) => Err(AppError::Denied(format!(
            "Only the deployers of the protected environment {} may run or retry `{}`, and you are not one of them.",
            describe(env, &e.name),
            job.name
        ))),
    }
}

/// Retrying a whole pipeline as `user`: refused (nothing retried) when one of the jobs it
/// would retry deploys to a protected environment `user` is not a deployer of.
pub async fn require_pipeline_retry(state: &AppState, repo_id: i64, jobs: &[Job], user: &User) -> AppResult<()> {
    let rules = Rules::load(&state.db, repo_id).await?;
    for job in jobs {
        if let Some(env) = job.environment.as_deref()
            && let Some(e) = rules.refusing(env, user.id)
        {
            return Err(AppError::Denied(format!(
                "`{}` deploys to the protected environment {}, and only its deployers may retry it, so nothing \
                 was retried. Retry the other jobs one by one.",
                job.name,
                describe(env, &e.name)
            )));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- settings

/// A protected environment as the settings page and the API show it.
pub struct Listed {
    pub id: i64,
    pub name: String,
    pub deployers: Vec<Deployer>,
}

pub struct Deployer {
    pub email: String,
    pub name: String,
    pub disabled: bool,
}

impl Deployer {
    pub fn display(&self) -> &str {
        if self.name.is_empty() { &self.email } else { &self.name }
    }
}

pub async fn list(state: &AppState, repo_id: i64) -> sqlx::Result<Vec<Listed>> {
    type Row = (i64, String, Option<String>, Option<String>, Option<bool>);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT e.id, e.name, u.email, u.name, u.disabled FROM protected_environments e \
         LEFT JOIN protected_environment_deployers d ON d.environment_id = e.id \
         LEFT JOIN users u ON u.id = d.user_id \
         WHERE e.repo_id = $1 ORDER BY e.name, lower(u.email)",
    )
    .bind(repo_id)
    .fetch_all(&state.db)
    .await?;
    let mut out: Vec<Listed> = Vec::new();
    for (id, name, email, user_name, disabled) in rows {
        if out.last().is_none_or(|l| l.id != id) {
            out.push(Listed { id, name, deployers: Vec::new() });
        }
        if let (Some(email), Some(listed)) = (email, out.last_mut()) {
            listed.deployers.push(Deployer {
                email,
                name: user_name.unwrap_or_default(),
                disabled: disabled.unwrap_or(false),
            });
        }
    }
    Ok(out)
}

/// An environment name or pattern as typed: trimmed, 1 to 255 characters, one line.
pub fn clean_name(name: &str) -> Result<String, &'static str> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 255 || name.chars().any(char::is_control) {
        return Err("Environment: a name as in .gitlab-ci.yml, or a pattern with *, up to 255 characters.");
    }
    Ok(name.to_string())
}

/// Splits a typed list of deployers: commas, semicolons, spaces or new lines.
pub fn split_logins(text: &str) -> Vec<&str> {
    text.split(|c: char| c == ',' || c == ';' || c.is_whitespace()).filter(|s| !s.is_empty()).collect()
}

/// The accounts named by `logins` (emails, or account ids), without repeats. `Ok(Err(msg))`:
/// one is unknown or disabled, or none was given.
pub async fn resolve_deployers<'a>(
    state: &AppState,
    logins: impl IntoIterator<Item = &'a str>,
) -> sqlx::Result<Result<Vec<i64>, String>> {
    let mut ids = Vec::new();
    for login in logins {
        let login = login.trim();
        if login.is_empty() {
            continue;
        }
        let row: Option<(i64, String, bool)> = match login.parse::<i64>() {
            Ok(id) => {
                sqlx::query_as("SELECT id, email, disabled FROM users WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&state.db)
                    .await?
            }
            Err(_) => {
                sqlx::query_as("SELECT id, email, disabled FROM users WHERE lower(email) = lower($1)")
                    .bind(login)
                    .fetch_optional(&state.db)
                    .await?
            }
        };
        match row {
            None => return Ok(Err(format!("There is no account `{login}`."))),
            Some((_, email, true)) => return Ok(Err(format!("The account {email} is disabled."))),
            Some((id, ..)) if !ids.contains(&id) => ids.push(id),
            Some(_) => {}
        }
    }
    if ids.is_empty() {
        return Ok(Err("Name at least one deployer (an account's email).".into()));
    }
    Ok(Ok(ids))
}

/// Protects `name` in `repo_id` with exactly these deployers (replacing the earlier list).
pub async fn save(state: &AppState, repo_id: i64, name: &str, user_ids: &[i64]) -> sqlx::Result<()> {
    let mut tx = state.db.begin().await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO protected_environments (repo_id, name) VALUES ($1, $2) \
         ON CONFLICT (repo_id, name) DO UPDATE SET name = EXCLUDED.name RETURNING id",
    )
    .bind(repo_id)
    .bind(name)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM protected_environment_deployers WHERE environment_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO protected_environment_deployers (environment_id, user_id) \
         SELECT $1, unnest($2::bigint[]) ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(user_ids)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// Unprotects `name`; false if it was not protected.
pub async fn remove(state: &AppState, repo_id: i64, name: &str) -> sqlx::Result<bool> {
    let n = sqlx::query("DELETE FROM protected_environments WHERE repo_id = $1 AND name = $2")
        .bind(repo_id)
        .bind(name)
        .execute(&state.db)
        .await?
        .rows_affected();
    Ok(n > 0)
}

/// Unprotects entry `id` of `repo_id`; its name, if it existed.
pub async fn remove_id(state: &AppState, repo_id: i64, id: i64) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("DELETE FROM protected_environments WHERE repo_id = $1 AND id = $2 RETURNING name")
        .bind(repo_id)
        .bind(id)
        .fetch_optional(&state.db)
        .await
}

#[cfg(test)]
mod db_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(entries: &[(&str, &[i64])]) -> Rules {
        Rules(entries.iter().map(|(n, d)| Entry { name: n.to_string(), deployers: d.to_vec() }).collect())
    }

    #[test]
    fn deployers_of_every_matching_entry_only() {
        let r = rules(&[("production", &[1]), ("review/*", &[1, 2]), ("prod*", &[1, 3])]);
        assert!(r.refusing("staging", 9).is_none(), "unprotected: anyone");
        assert!(r.refusing("production", 1).is_none());
        // `production` matches two entries: 3 is listed in only one of them.
        assert_eq!(r.refusing("production", 3).map(|e| e.name.as_str()), Some("production"));
        assert_eq!(r.refusing("production", 2).map(|e| e.name.as_str()), Some("production"));
        // Patterns match the name as written, variables included.
        assert!(r.protecting("review/$CI_COMMIT_REF_SLUG").is_some());
        assert!(r.refusing("review/$CI_COMMIT_REF_SLUG", 2).is_none());
        assert!(r.refusing("review/feature-x", 3).is_some());
        assert!(r.lock("production-eu", 3).is_empty(), "prod* lists 3");
        assert_eq!(
            r.lock("review/x", 3),
            "Only the deployers of the protected environment review/x (protected as review/*) can run or retry this job."
        );
        // An entry left without deployers lets nobody deploy.
        assert!(rules(&[("production", &[])]).refusing("production", 1).is_some());
    }

    #[test]
    fn who_a_job_runs_for() {
        // Played, retried, or waiting on a retried job: that person, whatever the source.
        assert_eq!(acting_user(Some(5), None, "manual", "push", Some(1), None), Some((Some(5), Actor::Player)));
        assert_eq!(acting_user(Some(5), Some(40), "on_success", "push", None, None), Some((Some(5), Actor::Retrier)));
        assert_eq!(acting_user(Some(5), Some(40), "manual", "web", Some(1), None), Some((Some(5), Actor::Retrier)));
        assert_eq!(acting_user(Some(5), None, "on_success", "web", Some(1), None), Some((Some(5), Actor::Restarter)));
        // Otherwise who started the pipeline here; a push or a mirror sync is nobody.
        assert_eq!(acting_user(None, None, "on_success", "web", Some(1), None), Some((Some(1), Actor::Creator)));
        assert_eq!(acting_user(None, None, "always", "api", Some(1), Some(7)), Some((Some(1), Actor::Creator)));
        assert_eq!(acting_user(None, None, "on_success", "push", Some(1), None), None);
        // Started with the token of a job that ran for nobody (a push pipeline's): nobody.
        assert_eq!(acting_user(None, None, "on_success", "api", None, Some(7)), None);
        // Started by an account deleted since: someone, who is a deployer of nothing.
        assert_eq!(acting_user(None, None, "on_success", "api", None, None), Some((None, Actor::Creator)));
        assert_eq!(acting_user(None, None, "on_success", "web", None, None), Some((None, Actor::Creator)));
    }

    #[test]
    fn names_and_logins() {
        assert_eq!(clean_name("  review/* "), Ok("review/*".to_string()));
        assert!(clean_name(" ").is_err());
        assert!(clean_name("a\nb").is_err());
        assert!(clean_name(&"x".repeat(256)).is_err());
        assert_eq!(split_logins("ana@x.io, bob@x.io;\ncy@x.io  "), ["ana@x.io", "bob@x.io", "cy@x.io"]);
    }
}
