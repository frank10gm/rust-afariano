//! Which run variables a repository accepts (`pipeline_variables`) and whether jobs may start
//! its pipelines with their token (`job_token_pipelines`), against Postgres (see
//! `crate::testdb`): on every path that starts a pipeline (*Run pipeline*, the API with a
//! personal access token, and a job's `CI_JOB_TOKEN`).

use serde_json::json;

use crate::testdb::{self, TestApp};

/// `.gitlab-ci.yml` with variables *Run pipeline* offers (a `description`), one a choice
/// among `options`, one named like a predefined variable, and one without a description.
const DECLARED: &str = r#"
variables:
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
  PLAIN: "not offered"
build:
  script: [echo "$TARGET"]
"#;

async fn pipelines(t: &TestApp) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM pipelines").fetch_one(&t.state.db).await.unwrap()
}

fn vars(list: &[(&str, &str)]) -> serde_json::Value {
    json!({ "ref": "main", "variables": list.iter().map(|(k, v)| json!({"key": k, "value": v})).collect::<Vec<_>>() })
}

/// Starts a pipeline through the API with `token` (personal or a job's): status and message.
async fn start(t: &TestApp, token: &str, list: &[(&str, &str)]) -> (u16, String) {
    let (s, body) = t.api_post(token, "/repos/acme/app/pipelines", vars(list)).await;
    (s, body["message"].as_str().unwrap_or_default().to_string())
}

/// *Run pipeline* with these variables (free rows and declared ones are sent alike): the
/// status (`303` when a pipeline started) and the page.
async fn run_form(t: &TestApp, cookie: &str, list: &[(&str, &str)]) -> (u16, String) {
    let mut fields = vec![("ref", "main")];
    fields.extend(list.iter().map(|(k, _)| ("var_key", *k)));
    fields.extend(list.iter().map(|(_, v)| ("var_value", *v)));
    t.form(cookie, "/acme/app/-/pipelines/new", &fields).await
}

async fn set_policy(t: &TestApp, pat: &str, policy: &str) {
    let (s, body) = t.api_patch(pat, "/repos/acme/app", json!({ "pipeline_variables": policy })).await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(body["pipeline_variables"], policy);
}

/// By default nothing changes: any name but the predefined ones, on every path.
#[tokio::test]
async fn any_variable_is_accepted_by_default() {
    let Some(t) = testdb::app().await else { return };
    let admin = t.user("admin@example.com", true).await;
    let pat = t.token(&admin).await;
    let repo = t.repo(&admin, "app", DECLARED).await;
    let runner = t.runner(&admin).await;
    let cookie = t.cookie(&admin).await;
    let (s, json) = t.api_get(&pat, "/repos/acme/app").await;
    assert_eq!(s, 200);
    assert_eq!((json["pipeline_variables"].as_str(), json["job_token_pipelines"].as_bool()), (Some("any"), Some(true)));
    assert_eq!(repo.variables_policy(), super::Policy::Any);

    assert_eq!(start(&t, &pat, &[("BASH_ENV", "/tmp/x")]).await.0, 201);
    assert_eq!(run_form(&t, &cookie, &[("NODE_OPTIONS", "--require /tmp/x")]).await.0, 303);
    let (_, html) = t.page(&cookie, "/acme/app/-/pipelines/new").await;
    assert!(html.contains(r#"placeholder="Key""#), "free rows");
    let build = t.take(&runner).await.expect("a job");
    assert_eq!(start(&t, &build.token, &[("LD_PRELOAD", "/tmp/x.so")]).await.0, 201);
    assert_eq!(pipelines(&t).await, 3);
    t.cleanup().await;
}

/// `declared`: only the variables the commit's `.gitlab-ci.yml` offers (with a `description`),
/// a choice among `options` one of them; everything else is refused, naming the keys, and
/// nothing starts. The same in the form, the API, and with a job's token.
#[tokio::test]
async fn declared_accepts_only_the_variables_the_file_offers() {
    let Some(t) = testdb::app().await else { return };
    let admin = t.user("admin@example.com", true).await;
    let pat = t.token(&admin).await;
    let repo = t.repo(&admin, "app", DECLARED).await;
    let runner = t.runner(&admin).await;
    let cookie = t.cookie(&admin).await;
    set_policy(&t, &pat, "declared").await;

    // API, personal token.
    let (s, msg) = start(&t, &pat, &[("TARGET", "production"), ("BASH_ENV", "$(id)"), ("PLAIN", "x")]).await;
    assert_eq!(s, 400, "{msg}");
    assert!(msg.starts_with("`BASH_ENV`, `PLAIN`: this repository accepts only the variables"), "{msg}");
    assert!(msg.contains("(`TARGET`, `CACHE_KEY`)") && !msg.contains("CI_DEBUG_TRACE"), "offered ones listed: {msg}");
    assert!(!msg.contains("$(id)"), "values never quoted");
    let (s, msg) = start(&t, &pat, &[("CACHE_KEY", "v3")]).await;
    assert_eq!(s, 400);
    assert!(msg.contains("`CACHE_KEY` must be one of its `options` (`v1`, `v2`)"), "{msg}");
    assert_eq!(pipelines(&t).await, 0, "nothing started");
    assert_eq!(start(&t, &pat, &[("TARGET", "production"), ("CACHE_KEY", "v2")]).await.0, 201);
    assert_eq!(start(&t, &pat, &[]).await.0, 201, "no variables: fine");

    // Run pipeline: the declared rows only, no free rows; an undeclared one is refused.
    let (_, html) = t.page(&cookie, "/acme/app/-/pipelines/new").await;
    assert!(html.contains(r#"value="TARGET""#) && !html.contains(r#"placeholder="Key""#), "no free rows");
    assert!(html.contains("accepts only the variables its <code>.gitlab-ci.yml</code> declares"));
    let (s, html) = run_form(&t, &cookie, &[("TARGET", "production"), ("LD_PRELOAD", "/tmp/x.so")]).await;
    assert_eq!(s, 200);
    assert!(html.contains("No pipeline was created: `LD_PRELOAD`: this repository accepts only"), "the form says why");
    assert_eq!(run_form(&t, &cookie, &[("TARGET", "production"), ("CACHE_KEY", "v1")]).await.0, 303);
    assert_eq!(pipelines(&t).await, 3);

    // A job's token: the same check.
    let build = t.take(&runner).await.expect("a job");
    let (s, msg) = start(&t, &build.token, &[("GIT_CONFIG_COUNT", "1")]).await;
    assert_eq!(s, 400);
    assert!(msg.starts_with("`GIT_CONFIG_COUNT`: this repository accepts only"), "{msg}");
    assert_eq!(start(&t, &build.token, &[("TARGET", "staging")]).await.0, 201);
    assert_eq!(pipelines(&t).await, 4);

    // Declared by the commit that runs: a branch whose file offers nothing accepts nothing.
    t.commit(repo.id, "bare", "build:\n  script: [echo]\n");
    let body = json!({ "ref": "bare", "variables": [{ "key": "TARGET", "value": "x" }] });
    let (s, body) = t.api_post(&pat, "/repos/acme/app/pipelines", body).await;
    assert_eq!(s, 400);
    assert!(body["message"].as_str().unwrap().contains("declares with a `description` on `bare` (none)"), "{body}");
    t.cleanup().await;
}

/// `none`: no variables at all, on every path; pipelines without any still start.
#[tokio::test]
async fn none_accepts_no_variables() {
    let Some(t) = testdb::app().await else { return };
    let admin = t.user("admin@example.com", true).await;
    let pat = t.token(&admin).await;
    t.repo(&admin, "app", DECLARED).await;
    let runner = t.runner(&admin).await;
    let cookie = t.cookie(&admin).await;
    set_policy(&t, &pat, "none").await;

    let (s, msg) = start(&t, &pat, &[("TARGET", "production")]).await;
    assert_eq!(s, 400);
    assert!(msg.starts_with("`TARGET`: this repository accepts no variables when a pipeline is started"), "{msg}");
    let (_, html) = t.page(&cookie, "/acme/app/-/pipelines/new").await;
    assert!(!html.contains(r#"name="var_key""#), "no variable rows at all");
    assert!(html.contains("This repository accepts no variables when a pipeline is started"));
    let (s, html) = run_form(&t, &cookie, &[("TARGET", "production")]).await;
    assert_eq!(s, 200);
    assert!(html.contains("`TARGET`: this repository accepts no variables"), "the form says why");
    assert_eq!(pipelines(&t).await, 0);

    assert_eq!(run_form(&t, &cookie, &[]).await.0, 303);
    let build = t.take(&runner).await.expect("a job");
    assert_eq!(start(&t, &build.token, &[("TARGET", "x")]).await.0, 400);
    assert_eq!(start(&t, &build.token, &[]).await.0, 201);
    assert_eq!(start(&t, &pat, &[]).await.0, 201);
    assert_eq!(pipelines(&t).await, 3);
    t.cleanup().await;
}

/// Made stricter after a pipeline started: its jobs do not get variables the repository no
/// longer accepts; they fail when a runner would take them, saying why.
#[tokio::test]
async fn a_stricter_setting_holds_for_pipelines_already_started() {
    let Some(t) = testdb::app().await else { return };
    let admin = t.user("admin@example.com", true).await;
    let pat = t.token(&admin).await;
    let yaml = "variables:\n  TARGET:\n    value: staging\n    description: Where\nbuild:\n  script: [echo]\n";
    let repo = t.repo(&admin, "app", yaml).await;
    let runner = t.runner(&admin).await;
    assert_eq!(start(&t, &pat, &[("BASH_ENV", "$(id)")]).await.0, 201);
    assert_eq!(start(&t, &pat, &[("TARGET", "production")]).await.0, 201);
    set_policy(&t, &pat, "declared").await;

    // The first pipeline's build fails when a runner would take it; the second one's runs
    // with its declared variable.
    assert!(t.take(&runner).await.is_none(), "the first build is not handed out");
    let spec = t.take(&runner).await.expect("the second pipeline's build");
    assert_eq!(spec.variables.iter().find(|v| v.key == "TARGET").map(|v| v.value.as_str()), Some("production"));
    let first = t.pipeline_by_iid(&repo, 1).await;
    let build = t.job(&first, "build").await;
    assert_eq!((build.status.as_str(), build.failure_reason.as_deref()), ("failed", Some(super::NOT_ACCEPTED_REASON)));
    let log = String::from_utf8_lossy(&t.state.logs.read(build.id, 0, 1 << 20).await.unwrap()).into_owned();
    assert!(
        log.contains("Not run: this pipeline was started with variables the repository no longer accepts"),
        "{log}"
    );
    assert!(log.contains("`BASH_ENV`") && !log.contains("$(id)"), "{log}");
    assert_eq!(t.pipeline_by_iid(&repo, 1).await.status, "failed");
    t.cleanup().await;
}

/// `job_token_pipelines: false`: a job cannot start a pipeline with its token (`403`, saying
/// why); people still can. Changed through the API and the settings page, maintainers only.
#[tokio::test]
async fn jobs_can_be_kept_from_starting_pipelines() {
    let Some(t) = testdb::app().await else { return };
    let admin = t.user("admin@example.com", true).await;
    let pat = t.token(&admin).await;
    t.repo(&admin, "app", DECLARED).await;
    let runner = t.runner(&admin).await;
    let cookie = t.cookie(&admin).await;
    let dev = t.user("dev@example.com", false).await;
    let (s, _) = t.api_put(&pat, "/repos/acme/app/members/dev@example.com", json!({ "role": "write" })).await;
    assert_eq!(s, 200);
    let dev_pat = t.token(&dev).await;
    let (s, _) = t.api_patch(&dev_pat, "/repos/acme/app", json!({ "job_token_pipelines": false })).await;
    assert_eq!(s, 403, "maintainers only");
    let (s, body) = t.api_patch(&pat, "/repos/acme/app", json!({ "pipeline_variables": "some" })).await;
    assert_eq!(s, 400, "{body}");

    let (s, body) = t.api_patch(&pat, "/repos/acme/app", json!({ "job_token_pipelines": false })).await;
    assert_eq!((s, body["job_token_pipelines"].as_bool()), (200, Some(false)), "{body}");
    assert_eq!(body["pipeline_variables"], "any", "the other setting is kept");
    assert_eq!(start(&t, &pat, &[]).await.0, 201, "people still can");
    let build = t.take(&runner).await.expect("a job");
    let (s, msg) = start(&t, &build.token, &[]).await;
    assert_eq!(s, 403);
    assert!(msg.contains("does not let jobs start pipelines with their CI_JOB_TOKEN"), "{msg}");
    assert_eq!(pipelines(&t).await, 1);

    // The settings page shows and changes both.
    let (_, html) = t.page(&cookie, "/acme/app/-/settings").await;
    assert!(html.contains(r#"name="job_token_pipelines" value="1">"#), "unticked");
    assert!(html.contains(r#"<option value="any" selected>"#), "{html}");
    let (s, html) = t
        .form(
            &cookie,
            "/acme/app/-/settings",
            &[
                ("description", ""),
                ("default_branch", "main"),
                ("protected_branches", "main"),
                ("pipelines_on_push", "1"),
                ("prevent_outdated_deploys", "1"),
                ("pipeline_variables", "declared"),
                ("job_token_pipelines", "1"),
            ],
        )
        .await;
    assert_eq!(s, 200);
    assert!(html.contains("Settings saved.") && html.contains(r#"<option value="declared" selected>"#));
    let repo = t.state.repo_by_path("acme", "app").await.unwrap().unwrap();
    assert_eq!((repo.variables_policy(), repo.job_token_pipelines), (super::Policy::Declared, true));
    assert_eq!(start(&t, &build.token, &[]).await.0, 201, "allowed again");
    t.cleanup().await;
}

/// Turned off after a job started a pipeline: that pipeline's jobs do not run (a manual
/// deploy job played later included); people's pipelines do.
#[tokio::test]
async fn turning_job_pipelines_off_stops_those_already_started() {
    let Some(t) = testdb::app().await else { return };
    let admin = t.user("admin@example.com", true).await;
    let pat = t.token(&admin).await;
    let repo = t.repo(&admin, "app", DECLARED).await;
    let runner = t.runner(&admin).await;
    assert_eq!(start(&t, &pat, &[]).await.0, 201);
    let build = t.take(&runner).await.expect("a job");
    assert_eq!(start(&t, &build.token, &[]).await.0, 201, "started by a job");
    let (s, _) = t.api_patch(&pat, "/repos/acme/app", json!({ "job_token_pipelines": false })).await;
    assert_eq!(s, 200);
    assert_eq!(start(&t, &pat, &[]).await.0, 201);

    assert!(t.take(&runner).await.is_none(), "the job-started pipeline's build is not handed out");
    let spec = t.take(&runner).await.expect("the person's pipeline");
    assert_eq!(t.pipeline_by_iid(&repo, 3).await.id, spec.pipeline_id);
    let second = t.pipeline_by_iid(&repo, 2).await;
    let job = t.job(&second, "build").await;
    let reason = crate::pipelines::JOB_TOKEN_PIPELINES_OFF_REASON;
    assert_eq!((job.status.as_str(), job.failure_reason.as_deref()), ("failed", Some(reason)));
    let log = String::from_utf8_lossy(&t.state.logs.read(job.id, 0, 1 << 20).await.unwrap()).into_owned();
    assert!(log.contains("Not run: a job started this pipeline with its CI_JOB_TOKEN"), "{log}");
    t.cleanup().await;
}

/// The runner reuses a checkout only for a job of the same repository and protection, and
/// learns them from the server's `project_id` and `ref_protected`, which `.gitlab-ci.yml`
/// cannot change (it can set `CI_PROJECT_ID` and `CI_COMMIT_REF_PROTECTED`, as in GitLab).
#[tokio::test]
async fn runners_learn_protection_from_the_server() {
    let Some(t) = testdb::app().await else { return };
    let admin = t.user("admin@example.com", true).await;
    let pat = t.token(&admin).await;
    let yaml = "variables:\n  CI_COMMIT_REF_PROTECTED: \"true\"\nbuild:\n  script: [echo]\n";
    let repo = t.repo(&admin, "app", yaml).await;
    t.commit(repo.id, "feature", yaml);
    let runner = t.runner(&admin).await;
    for r in ["main", "feature"] {
        let (s, body) = t.api_post(&pat, "/repos/acme/app/pipelines", json!({ "ref": r })).await;
        assert_eq!(s, 201, "{body}");
    }
    let main = t.take(&runner).await.expect("main");
    let feature = t.take(&runner).await.expect("feature");
    assert_eq!((main.git.ref_name.as_str(), main.git.ref_protected), ("main", Some(true)));
    assert_eq!((feature.git.ref_name.as_str(), feature.git.ref_protected), ("feature", Some(false)));
    assert_eq!((main.git.project_id, feature.git.project_id), (Some(repo.id), Some(repo.id)));
    let said = feature.variables.iter().find(|v| v.key == "CI_COMMIT_REF_PROTECTED").map(|v| v.value.as_str());
    assert_eq!(said, Some("true"), "what the YAML says, not what the runner goes by");
    t.cleanup().await;
}
