//! Run variables end to end, against Postgres (see `crate::testdb`): secret values
//! encrypted at rest and removed when the pipeline is done with them, predefined names
//! refused, and the *Secret* box of *Run pipeline*.

use rust_afariano_proto as proto;
use serde_json::json;
use sqlx::types::Json;

use crate::models::{Pipeline, PipelineVar};
use crate::testdb::{self, TestApp};

const SECRET: &str = "glpat-Adm1n-T0ken-#$&'\"<x>";

fn var<'a>(spec: &'a proto::JobSpec, key: &str) -> Option<&'a proto::Variable> {
    spec.variables.iter().find(|v| v.key == key)
}

/// `pipelines.variables` as stored, as text.
async fn raw(t: &TestApp, p: &Pipeline) -> String {
    sqlx::query_scalar("SELECT variables::text FROM pipelines WHERE id = $1")
        .bind(p.id)
        .fetch_one(&t.state.db)
        .await
        .unwrap()
}

async fn holds_secrets(t: &TestApp, p: &Pipeline) -> bool {
    sqlx::query_scalar("SELECT holds_secrets FROM pipelines WHERE id = $1")
        .bind(p.id)
        .fetch_one(&t.state.db)
        .await
        .unwrap()
}

async fn stored(t: &TestApp, p: &Pipeline) -> Vec<PipelineVar> {
    let Json(vars) = sqlx::query_scalar("SELECT variables FROM pipelines WHERE id = $1")
        .bind(p.id)
        .fetch_one(&t.state.db)
        .await
        .unwrap();
    vars
}

async fn pipelines(t: &TestApp) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM pipelines").fetch_one(&t.state.db).await.unwrap()
}

async fn log(t: &TestApp, job_id: i64) -> String {
    String::from_utf8_lossy(&t.state.logs.read(job_id, 0, 1 << 20).await.unwrap()).into_owned()
}

/// Starts a pipeline on `main` through the API with `ADMIN_TOKEN` (secret) and `TARGET`.
async fn start(t: &TestApp, token: &str) -> Pipeline {
    let body = json!({ "ref": "main", "variables": [
        { "key": "TARGET", "value": "staging" },
        { "key": "ADMIN_TOKEN", "value": SECRET, "secret": true },
    ]});
    let (s, body) = t.api_post(token, "/repos/acme/app/pipelines", body).await;
    assert_eq!(s, 201, "{body}");
    let repo = t.state.repo_by_id(repo_id(t).await).await.unwrap();
    t.pipeline_by_iid(&repo, body["iid"].as_i64().unwrap() as i32).await
}

async fn repo_id(t: &TestApp) -> i64 {
    sqlx::query_scalar("SELECT id FROM repos WHERE name = 'app'").fetch_one(&t.state.db).await.unwrap()
}

/// A build, then a deploy that waits for someone to play it and may fail (GitLab's
/// default for `when: manual`): the pipeline reads `success` while the deploy can still run.
const OPTIONAL_DEPLOY: &str = r#"
stages: [build, deploy]
build:
  stage: build
  script: [echo build]
deploy:
  stage: deploy
  when: manual
  script: [./deploy "$ADMIN_TOKEN"]
"#;

/// The value is encrypted in the database, decrypted for the jobs (masked in their logs),
/// and in no answer or page; once every job is finished it is removed, and nothing of the
/// pipeline can run any more.
#[tokio::test]
async fn secret_values_are_encrypted_then_removed_when_the_pipeline_finishes() {
    let Some(t) = testdb::app().await else { return };
    let admin = t.user("admin@example.com", true).await;
    let pat = t.token(&admin).await;
    let repo = t.repo(&admin, "app", OPTIONAL_DEPLOY).await;
    sqlx::query("UPDATE repos SET list_shows_variables = TRUE").execute(&t.state.db).await.unwrap();
    let runner = t.runner(&admin).await;
    let p = start(&t, &pat).await;

    let text = raw(&t, &p).await;
    assert!(!text.contains("Adm1n") && text.contains("enc:v1:") && text.contains("staging"), "{text}");
    assert!(holds_secrets(&t, &p).await);

    let build = t.take(&runner).await.expect("build");
    let token = var(&build, "ADMIN_TOKEN").expect("the job gets it");
    assert_eq!((token.value.as_str(), token.masked), (SECRET, true));
    assert_eq!(var(&build, "TARGET").map(|v| (v.value.as_str(), v.masked)), Some(("staging", false)));

    // Nowhere for people: API, pipeline page, pipeline list (values on), job page.
    let (s, json) = t.api_get(&pat, &format!("/repos/acme/app/pipelines/{}", p.iid)).await;
    assert_eq!(s, 200);
    assert_eq!(
        json["variables"],
        json!([{ "key": "TARGET", "secret": false, "purged": false }, { "key": "ADMIN_TOKEN", "secret": true, "purged": false }])
    );
    let cookie = t.cookie(&admin).await;
    for path in ["/acme/app/-/pipelines/1", "/acme/app/-/pipelines"] {
        let (s, html) = t.page(&cookie, path).await;
        assert_eq!(s, 200, "{path}");
        assert!(html.contains("ADMIN_TOKEN") && !html.contains("Adm1n"), "{path}");
    }
    let (_, html) = t.page(&cookie, "/acme/app/-/pipelines/1").await;
    assert!(html.contains("<code>ADMIN_TOKEN</code> <span class=\"hint\">(secret)</span>"));
    let (s, html) = t.page(&cookie, &format!("/acme/app/-/jobs/{}", build.id)).await;
    assert!(s == 200 && !html.contains("Adm1n"), "job page");
    t.finish(&build, "success").await;

    // `success` with a manual job left to play: not finished, so the value stays.
    let after_build = t.pipeline_by_iid(&repo, p.iid).await;
    assert_eq!(after_build.status, "success");
    assert!(holds_secrets(&t, &p).await, "the deploy may still be played");
    let deploy = t.job(&p, "deploy").await;
    let (s, _) = t.api_post(&pat, &format!("/repos/acme/app/jobs/{}/play", deploy.id), json!({})).await;
    assert_eq!(s, 200);
    let spec = t.take(&runner).await.expect("deploy");
    assert_eq!(var(&spec, "ADMIN_TOKEN").map(|v| v.value.as_str()), Some(SECRET));
    assert!(holds_secrets(&t, &p).await, "still running");
    t.finish(&spec, "failed").await;

    // Every job finished: removed, key and flag kept.
    assert!(!holds_secrets(&t, &p).await);
    let text = raw(&t, &p).await;
    assert!(!text.contains("enc:v1:") && !text.contains("Adm1n"), "{text}");
    let vars = stored(&t, &p).await;
    assert_eq!(vars[1].key, "ADMIN_TOKEN");
    assert!(vars[1].purged && vars[1].is_secret() && vars[1].value.is_empty() && vars[1].enc.is_none());
    assert!(!vars[0].purged && vars[0].value == "staging", "the other one stays readable");
    let (_, json) = t.api_get(&pat, &format!("/repos/acme/app/pipelines/{}", p.iid)).await;
    assert_eq!(json["variables"][1], json!({ "key": "ADMIN_TOKEN", "secret": true, "purged": true }));
    let (_, html) = t.page(&cookie, "/acme/app/-/pipelines").await;
    assert!(html.contains(
        r#"<b>ADMIN_TOKEN</b>=<span class="vv" title="Secret value, removed when the pipeline finished">purged</span>"#
    ));

    // Retrying (job or pipeline) or playing: refused, naming the variable; nothing runs.
    let deploy = t.job(&p, "deploy").await;
    let (s, body) = t.api_post(&pat, &format!("/repos/acme/app/jobs/{}/retry", deploy.id), json!({})).await;
    assert_eq!(s, 409, "{body}");
    let why = body["message"].as_str().unwrap();
    assert!(
        why.contains("secret variables (`ADMIN_TOKEN`) were removed") && why.contains("run a new pipeline"),
        "{why}"
    );
    let (s, _) = t.api_post(&pat, &format!("/repos/acme/app/pipelines/{}/retry", p.iid), json!({})).await;
    assert_eq!(s, 409);
    let (s, html) = t.form(&cookie, &format!("/acme/app/-/jobs/{}/retry", deploy.id), &[]).await;
    assert_eq!(s, 409);
    assert!(html.contains("(`ADMIN_TOKEN`) were removed"));
    let (s, _) = t.form(&cookie, "/acme/app/-/pipelines/1/retry", &[]).await;
    assert_eq!(s, 409);
    assert_eq!(t.job(&p, "deploy").await.id, deploy.id, "nothing was retried");
    assert!(t.take(&runner).await.is_none());
    // The pages say why instead of offering the buttons.
    let (_, html) = t.page(&cookie, &format!("/acme/app/-/jobs/{}", deploy.id)).await;
    assert!(
        html.contains("disabled title=\"The values of this pipeline&#x27;s secret variables")
            || html.contains("disabled title=\"The values of this pipeline&#39;s secret variables"),
        "job page"
    );
    assert!(!html.contains(&format!("action=\"/acme/app/-/jobs/{}/retry\"", deploy.id)));
    let (_, html) = t.page(&cookie, "/acme/app/-/pipelines/1").await;
    assert!(html.contains("(secret, purged)") && !html.contains("/acme/app/-/pipelines/1/retry\""), "pipeline page");
    t.cleanup().await;
}

const WAITING: &str = r#"
stages: [build, deploy, cleanup]
build:
  stage: build
  script: [echo build]
apply:
  stage: deploy
  when: manual
  allow_failure: false
  script: [./apply "$ADMIN_TOKEN"]
revoke:
  stage: cleanup
  when: always
  script: [./revoke "$ADMIN_TOKEN"]
"#;

/// A pipeline waiting on a manual job keeps the value, but no longer than the TTL; then
/// the manual job cannot be played, and a job already queued fails instead of running
/// with an empty value.
#[tokio::test]
async fn secret_values_are_removed_after_the_ttl() {
    let Some(t) = testdb::app_with(&["--secret-run-variables-ttl-hours", "2"]).await else { return };
    let admin = t.user("admin@example.com", true).await;
    let pat = t.token(&admin).await;
    let repo = t.repo(&admin, "app", WAITING).await;
    let runner = t.runner(&admin).await;
    let cookie = t.cookie(&admin).await;
    let p = start(&t, &pat).await;
    let build = t.take(&runner).await.expect("build");
    t.finish(&build, "success").await;
    assert_eq!(t.pipeline_by_iid(&repo, p.iid).await.status, "manual");

    // Within the TTL the background task leaves it alone.
    super::purge_due(&t.state).await.unwrap();
    assert!(holds_secrets(&t, &p).await);
    // A second pipeline, its build queued but not taken yet.
    let q = start(&t, &pat).await;
    sqlx::query("UPDATE pipelines SET created_at = created_at - interval '2 hours 1 minute' WHERE id = ANY($1)")
        .bind(vec![p.id, q.id])
        .execute(&t.state.db)
        .await
        .unwrap();
    // Past the TTL, refused even before the background task removes the values (it may
    // be failing, or not have run yet).
    let apply = t.job(&p, "apply").await;
    let (s, _) = t.api_post(&pat, &format!("/repos/acme/app/jobs/{}/play", apply.id), json!({})).await;
    assert_eq!(s, 409);
    assert!(holds_secrets(&t, &p).await, "not removed yet");
    super::purge_due(&t.state).await.unwrap();
    assert!(!holds_secrets(&t, &p).await && !holds_secrets(&t, &q).await);
    assert!(!raw(&t, &p).await.contains("enc:v1:"));

    let (s, body) = t.api_post(&pat, &format!("/repos/acme/app/jobs/{}/play", apply.id), json!({})).await;
    assert_eq!(s, 409, "{body}");
    assert!(body["message"].as_str().unwrap().contains("or 2 h after it started"), "{body}");
    let (s, _) = t.form(&cookie, &format!("/acme/app/-/jobs/{}/play", apply.id), &[]).await;
    assert_eq!(s, 409);
    assert_eq!(t.job(&p, "apply").await.status, "manual", "not played");
    let (_, html) = t.page(&cookie, "/acme/app/-/pipelines/1").await;
    assert!(!html.contains(&format!("action=\"/acme/app/-/jobs/{}/play\"", apply.id)), "no play button");

    // The queued build of the second pipeline: failed when a runner asks, with the reason.
    assert!(t.take(&runner).await.is_none(), "nothing runs without its secret");
    let failed = t.job(&q, "build").await;
    assert_eq!((failed.status.as_str(), failed.failure_reason.as_deref()), ("failed", Some(super::FAILURE_REASON)));
    let text = log(&t, failed.id).await;
    assert!(
        text.contains("Not run: The values of this pipeline's secret variables (`ADMIN_TOKEN`) were removed"),
        "{text}"
    );
    // Its `revoke` (when: always) fails the same way rather than running with an empty token.
    assert!(t.take(&runner).await.is_none());
    assert_eq!(t.job(&q, "revoke").await.failure_reason.as_deref(), Some(super::FAILURE_REASON));
    // Cancelling the waiting pipeline still works.
    let (s, _) = t.api_post(&pat, &format!("/repos/acme/app/pipelines/{}/cancel", p.iid), json!({})).await;
    assert_eq!(s, 200);
    t.cleanup().await;
}

/// `CI_*`, `GITLAB_*` and `CI` cannot be set when starting a pipeline: not in the web form,
/// the API, or a pipeline a job starts with its token. Nothing is created.
#[tokio::test]
async fn predefined_variables_cannot_be_overridden() {
    let Some(t) = testdb::app().await else { return };
    let admin = t.user("admin@example.com", true).await;
    let pat = t.token(&admin).await;
    let repo = t.repo(&admin, "app", OPTIONAL_DEPLOY).await;
    let runner = t.runner(&admin).await;
    let cookie = t.cookie(&admin).await;

    let (s, html) = t
        .form(
            &cookie,
            "/acme/app/-/pipelines/new",
            &[("ref", "main"), ("var_key", "GITLAB_USER_LOGIN"), ("var_value", "the-boss")],
        )
        .await;
    assert_eq!(s, 200);
    assert!(html.contains("`GITLAB_USER_LOGIN` is a predefined variable"), "the form says why");
    for key in ["GITLAB_USER_LOGIN", "CI_COMMIT_REF_NAME", "CI"] {
        let body = json!({ "ref": "main", "variables": [{ "key": key, "value": "x" }] });
        let (s, body) = t.api_post(&pat, "/repos/acme/app/pipelines", body).await;
        assert_eq!(s, 400, "{key}");
        assert!(body["message"].as_str().unwrap().contains(&format!("`{key}` is a predefined variable")), "{body}");
    }
    assert_eq!(pipelines(&t).await, 0);

    // A job's own token: the same.
    let p = t.pipeline(&repo, "web", Some(&admin)).await;
    let build = t.take(&runner).await.expect("build");
    let body = json!({ "ref": "main", "variables": [{ "key": "GITLAB_USER_EMAIL", "value": "boss@example.com" }] });
    let (s, body) = t.api_post(&build.token, "/repos/acme/app/pipelines", body).await;
    assert_eq!(s, 400, "{body}");
    assert_eq!(pipelines(&t).await, 1);
    // Other names still work, and jobs see who really started the pipeline.
    let body = json!({ "ref": "main", "variables": [{ "key": "CICD_TARGET", "value": "x" }] });
    assert_eq!(t.api_post(&build.token, "/repos/acme/app/pipelines", body).await.0, 201);
    assert_eq!(var(&build, "GITLAB_USER_LOGIN").map(|v| v.value.as_str()), Some("admin"));
    t.finish(&build, "success").await;
    assert_eq!(t.pipeline_by_iid(&repo, p.iid).await.status, "success");
    t.cleanup().await;
}

const DECLARED: &str = r#"
variables:
  ADMIN_TOKEN:
    value: ""
    description: Customer admin token, valid for one hour
  TARGET:
    value: staging
    description: Where to deploy
  CACHE_KEY:
    value: v1
    options: [v1, v2]
    description: Cache generation
  CI_DEBUG_TRACE:
    value: "false"
    description: Trace the job scripts
build:
  script: [echo "$TARGET"]
"#;

fn checkbox(html: &str, value: usize) -> &str {
    let at = html.find(&format!(r#"name="var_secret" value="{value}""#)).unwrap_or_else(|| panic!("box {value}"));
    let end = at + html[at..].find('>').unwrap();
    &html[at..end]
}

/// *Run pipeline*: a *Secret* box for the `.gitlab-ci.yml` variables too, ticked for
/// credential-like names; predefined names are not offered; a secret value is never sent
/// back in the page.
#[tokio::test]
async fn run_pipeline_form_ticks_secret_by_name() {
    let Some(t) = testdb::app().await else { return };
    let admin = t.user("admin@example.com", true).await;
    let repo = t.repo(&admin, "app", DECLARED).await;
    let cookie = t.cookie(&admin).await;
    let (s, html) = t.page(&cookie, "/acme/app/-/pipelines/new").await;
    assert_eq!(s, 200);
    // Rows in file order: ADMIN_TOKEN 0, TARGET 1, CACHE_KEY 2 (a list), then free rows.
    assert!(checkbox(&html, 0).contains("checked"), "ADMIN_TOKEN");
    assert!(!checkbox(&html, 1).contains("checked"), "TARGET");
    assert!(!checkbox(&html, 2).contains("checked"), "CACHE_KEY: a choice among public values");
    assert!(checkbox(&html, 3).contains("data-secret-by-name") && !checkbox(&html, 3).contains("checked"), "free row");
    assert!(!html.contains(r#"value="CI_DEBUG_TRACE""#), "not offered");
    assert!(html.contains("Not offered here") && html.contains("<code>CI_DEBUG_TRACE</code>"));

    // Sent with a mistake elsewhere: the page comes back without the secret.
    let (s, html) = t
        .form(
            &cookie,
            "/acme/app/-/pipelines/new",
            &[
                ("ref", "main"),
                ("vars_from", "main"),
                ("var_key", "ADMIN_TOKEN"),
                ("var_key", "TARGET"),
                ("var_key", "CACHE_KEY"),
                ("var_key", "OTHER_PASSWORD"),
                ("var_key", "bad-name"),
                ("var_value", SECRET),
                ("var_value", "production"),
                ("var_value", "v2"),
                ("var_value", "hunter2-hunter2"),
                ("var_value", "x"),
                ("var_secret", "0"),
                ("var_secret", "3"),
            ],
        )
        .await;
    assert_eq!(s, 200);
    assert!(html.contains("invalid variable name `bad-name`"));
    assert!(html.contains("Secret values are not shown again: type them again."));
    assert!(!html.contains("Adm1n") && !html.contains("hunter2"), "no secret in the page");
    assert!(html.contains(r#"value="production""#) && html.contains(r#"value="OTHER_PASSWORD""#), "the rest stays");
    assert!(checkbox(&html, 0).contains("checked") && checkbox(&html, 3).contains("checked"));

    // Sent right: runs, encrypted.
    let (s, _) = t
        .form(
            &cookie,
            "/acme/app/-/pipelines/new",
            &[
                ("ref", "main"),
                ("var_key", "ADMIN_TOKEN"),
                ("var_key", "TARGET"),
                ("var_value", SECRET),
                ("var_value", "production"),
                ("var_secret", "0"),
            ],
        )
        .await;
    assert_eq!(s, 303);
    let p = t.pipeline_by_iid(&repo, 1).await;
    assert!(!raw(&t, &p).await.contains("Adm1n"));
    assert!(p.variables.0[0].enc.is_some() && p.variables.0[1].value == "production");
    t.cleanup().await;
}

/// A pipeline whose `.gitlab-ci.yml` is not valid runs nothing: the secret is not kept,
/// and the error shown to readers does not quote it.
#[tokio::test]
async fn yaml_errors_keep_and_show_no_secret() {
    let Some(t) = testdb::app().await else { return };
    let admin = t.user("admin@example.com", true).await;
    let pat = t.token(&admin).await;
    let yaml = "build:\n  rules:\n    - if: '$TARGET =~ $ADMIN_TOKEN'\n  script: [echo]\n";
    let repo = t.repo(&admin, "app", yaml).await;
    let body = json!({ "ref": "main", "variables": [
        { "key": "TARGET", "value": "staging" },
        { "key": "ADMIN_TOKEN", "value": "s3cr3t(unclosed", "secret": true },
    ]});
    let (s, body) = t.api_post(&pat, "/repos/acme/app/pipelines", body).await;
    assert_eq!(s, 201, "{body}");
    let p = t.pipeline_by_iid(&repo, 1).await;
    assert_eq!(p.status, "failed");
    let error = p.error.clone().unwrap();
    assert!(error.contains("[MASKED]") && !error.contains("s3cr3t"), "{error}");
    assert!(!raw(&t, &p).await.contains("s3cr3t") && !holds_secrets(&t, &p).await);
    assert!(p.variables.0[1].purged);
    t.cleanup().await;
}

/// Pipelines of earlier versions kept secret values in plain text: at startup they are
/// encrypted, and removed at once from pipelines that are finished.
#[tokio::test]
async fn plain_text_secrets_of_earlier_versions_are_encrypted_at_startup() {
    let Some(t) = testdb::app().await else { return };
    let admin = t.user("admin@example.com", true).await;
    let repo = t.repo(&admin, "app", WAITING).await;
    let runner = t.runner(&admin).await;
    // 0.9.0 also let a run set predefined variables.
    let legacy = json!([
        { "key": "ADMIN_TOKEN", "value": SECRET, "secret": true },
        { "key": "OLD", "value": "1" },
        { "key": "GITLAB_USER_LOGIN", "value": "the-boss", "secret": false },
    ]);
    let waiting = t.pipeline(&repo, "web", Some(&admin)).await;
    let build = t.take(&runner).await.expect("build");
    t.finish(&build, "success").await;
    let done = t.pipeline(&repo, "web", Some(&admin)).await;
    let (s, _) =
        t.api_post(&t.token(&admin).await, &format!("/repos/acme/app/pipelines/{}/cancel", done.iid), json!({})).await;
    assert_eq!(s, 200);
    sqlx::query("UPDATE pipelines SET variables = $1, holds_secrets = FALSE")
        .bind(&legacy)
        .execute(&t.state.db)
        .await
        .unwrap();

    super::encrypt_legacy(&t.state.db, &t.state.cipher).await.unwrap();
    for p in [&waiting, &done] {
        let text = raw(&t, p).await;
        assert!(!text.contains("Adm1n") && text.contains("enc:v1:") && text.contains(r#""value": "1""#), "{text}");
    }
    // What the reaper does next (at startup, then every minute).
    super::purge_due(&t.state).await.unwrap();
    assert!(holds_secrets(&t, &waiting).await, "waiting on `apply`: kept, encrypted");
    assert!(!holds_secrets(&t, &done).await && stored(&t, &done).await[0].purged, "finished: removed");
    // Running twice changes nothing.
    super::encrypt_legacy(&t.state.db, &t.state.cipher).await.unwrap();
    assert!(!raw(&t, &done).await.contains("enc:v1:"));

    let player = t.user("dana@example.com", false).await;
    let apply = t.job(&waiting, "apply").await;
    crate::pipelines::play_job(&t.state, &apply, &player).await.unwrap();
    let spec = t.take(&runner).await.expect("apply");
    assert_eq!(var(&spec, "ADMIN_TOKEN").map(|v| (v.value.as_str(), v.masked)), Some((SECRET, true)));
    assert_eq!(var(&spec, "OLD").map(|v| v.value.as_str()), Some("1"));
    // The stored GITLAB_USER_LOGIN is ignored: the job says who played it, and its log why.
    assert_eq!(var(&spec, "GITLAB_USER_LOGIN").map(|v| v.value.as_str()), Some("dana"));
    let text = log(&t, apply.id).await;
    assert!(
        text.contains("Ignored the run variables `GITLAB_USER_LOGIN`: predefined variables cannot be set"),
        "{text}"
    );

    // Encrypted values whose flag was lost (rolled back, then upgraded again): flagged again.
    sqlx::query("UPDATE pipelines SET holds_secrets = FALSE WHERE id = $1")
        .bind(waiting.id)
        .execute(&t.state.db)
        .await
        .unwrap();
    super::encrypt_legacy(&t.state.db, &t.state.cipher).await.unwrap();
    assert!(holds_secrets(&t, &waiting).await);
    t.cleanup().await;
}
