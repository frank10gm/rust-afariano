//! Protected environments end to end, against Postgres (see `crate::testdb`).

use rust_afariano_proto as proto;
use serde_json::json;

use crate::access::Role;
use crate::models::User;
use crate::testdb::{self, TestApp};

/// Who is who in every test: an administrator, a maintainer and a writer who are not
/// deployers, and `dana`, a writer who is.
struct People {
    admin: User,
    mia: User,
    wes: User,
    dana: User,
}

async fn people(t: &TestApp) -> People {
    People {
        admin: t.user("admin@example.com", true).await,
        mia: t.user("mia@example.com", false).await,
        wes: t.user("wes@example.com", false).await,
        dana: t.user("dana@example.com", false).await,
    }
}

async fn members(t: &TestApp, repo_id: i64, p: &People) {
    crate::ops::set_member(&t.state, repo_id, p.mia.id, Role::Maintain).await.unwrap();
    crate::ops::set_member(&t.state, repo_id, p.wes.id, Role::Write).await.unwrap();
    crate::ops::set_member(&t.state, repo_id, p.dana.id, Role::Write).await.unwrap();
}

fn var(spec: &proto::JobSpec, key: &str) -> Option<String> {
    spec.variables.iter().find(|v| v.key == key).map(|v| v.value.clone())
}

async fn log(t: &TestApp, job_id: i64) -> String {
    String::from_utf8_lossy(&t.state.logs.read(job_id, 0, 1 << 20).await.unwrap()).into_owned()
}

const MANUAL: &str = r#"
stages: [build, deploy]
build:
  stage: build
  script: [echo build]
deploy:
  stage: deploy
  needs: []
  when: manual
  environment: production
  script: [echo deploy]
review:
  stage: deploy
  needs: []
  when: manual
  environment:
    name: review/$CI_COMMIT_REF_SLUG
  script: [echo review]
notify:
  stage: deploy
  needs: []
  when: manual
  script: [echo notify]
"#;

/// Manual jobs of a protected environment: only deployers play or retry them, whatever
/// their role; unprotected ones work as before; GITLAB_USER_* is who played the job.
#[tokio::test]
async fn only_deployers_play_and_retry_protected_jobs() {
    let Some(t) = testdb::app().await else { return };
    let p = people(&t).await;
    let repo = t.repo(&p.admin, "app", MANUAL).await;
    members(&t, repo.id, &p).await;
    let (admin, mia, wes, dana) =
        (t.token(&p.admin).await, t.token(&p.mia).await, t.token(&p.wes).await, t.token(&p.dana).await);
    let envs = "/repos/acme/app/protected_environments";
    let (s, _) = t.api_put(&mia, &format!("{envs}/production"), json!({ "deployers": ["Dana@example.com"] })).await;
    assert_eq!(s, 200);
    // A pattern; `/` sent encoded.
    let (s, body) =
        t.api_put(&mia, &format!("{envs}/review%2F*"), json!({ "deployers": [p.dana.id.to_string()] })).await;
    assert_eq!((s, body), (200, json!({ "name": "review/*", "deployers": ["dana@example.com"] })));

    let pipeline = t.pipeline(&repo, "web", Some(&p.wes)).await;
    let deploy = t.job(&pipeline, "deploy").await;
    assert_eq!(deploy.status, "manual");
    let play = |id: i64| format!("/repos/acme/app/jobs/{id}/play");
    for (who, token) in [("admin", &admin), ("maintainer", &mia), ("writer", &wes)] {
        let (s, body) = t.api_post(token, &play(deploy.id), json!({})).await;
        assert_eq!(s, 403, "{who} is not a deployer");
        assert!(body["message"].as_str().unwrap().contains("deployers of the protected environment production"));
    }
    let review = t.job(&pipeline, "review").await;
    let (s, body) = t.api_post(&wes, &play(review.id), json!({})).await;
    assert_eq!(s, 403, "review/$CI_COMMIT_REF_SLUG matches review/*");
    assert!(body["message"].as_str().unwrap().contains("(protected as review/*)"), "{body}");
    // Not protected: as before.
    let notify = t.job(&pipeline, "notify").await;
    assert_eq!(t.api_post(&wes, &play(notify.id), json!({})).await.0, 200);

    let (s, body) = t.api_post(&dana, &play(deploy.id), json!({})).await;
    assert_eq!((s, body["status"].as_str()), (200, Some("pending")));
    assert_eq!(t.job(&pipeline, "deploy").await.started_by, Some(p.dana.id));
    assert_eq!(t.api_post(&dana, &play(review.id), json!({})).await.0, 200);

    // Every job runs for who played it, else for who started the pipeline.
    let runner = t.runner(&p.admin).await;
    let mut specs = Vec::new();
    while let Some(spec) = t.take(&runner).await {
        specs.push(spec);
    }
    let spec = |name: &str| specs.iter().find(|s| s.name == name).unwrap_or_else(|| panic!("{name} not handed out"));
    assert_eq!(specs.len(), 4);
    assert_eq!(var(spec("build"), "GITLAB_USER_EMAIL").as_deref(), Some("wes@example.com"));
    assert_eq!(var(spec("build"), "CI_JOB_MANUAL"), None);
    assert_eq!(var(spec("deploy"), "GITLAB_USER_EMAIL").as_deref(), Some("dana@example.com"));
    assert_eq!(var(spec("deploy"), "GITLAB_USER_ID"), Some(p.dana.id.to_string()));
    assert_eq!(var(spec("deploy"), "GITLAB_USER_LOGIN").as_deref(), Some("dana"));
    assert_eq!(var(spec("deploy"), "CI_JOB_MANUAL").as_deref(), Some("true"));
    assert_eq!(var(spec("review"), "GITLAB_USER_EMAIL").as_deref(), Some("dana@example.com"));
    assert_eq!(var(spec("notify"), "GITLAB_USER_EMAIL").as_deref(), Some("wes@example.com"));
    assert_eq!(var(spec("notify"), "CI_JOB_MANUAL").as_deref(), Some("true"));
    for s in &specs {
        t.finish(s, if s.name == "deploy" { "failed" } else { "success" }).await;
    }

    // Retrying: the same rule, for the job and for the whole pipeline.
    let retry = |id: i64| format!("/repos/acme/app/jobs/{id}/retry");
    for token in [&admin, &mia, &wes] {
        assert_eq!(t.api_post(token, &retry(deploy.id), json!({})).await.0, 403);
        let (s, body) =
            t.api_post(token, &format!("/repos/acme/app/pipelines/{}/retry", pipeline.iid), json!({})).await;
        assert_eq!(s, 403);
        assert!(body["message"].as_str().unwrap().contains("nothing was retried"), "{body}");
    }
    assert_eq!(t.job(&pipeline, "deploy").await.id, deploy.id, "nothing was retried");
    assert_eq!(t.api_post(&wes, &retry(notify.id), json!({})).await.0, 200, "unprotected: as before");
    let (s, body) = t.api_post(&dana, &retry(deploy.id), json!({})).await;
    assert_eq!(s, 200);
    let again = t.job(&pipeline, "deploy").await;
    assert_eq!(
        (Some(again.id), again.retry_of, again.started_by),
        (body["id"].as_i64(), Some(deploy.id), Some(p.dana.id))
    );
    let mut specs = Vec::new();
    while let Some(spec) = t.take(&runner).await {
        specs.push(spec);
    }
    let deploy_spec = specs.iter().find(|s| s.name == "deploy").expect("retried deploy runs");
    assert_eq!(var(deploy_spec, "GITLAB_USER_EMAIL").as_deref(), Some("dana@example.com"));
    assert_eq!(var(deploy_spec, "CI_JOB_MANUAL").as_deref(), Some("true"), "a retried manual job is still manual");
    let notify_spec = specs.iter().find(|s| s.name == "notify").expect("retried notify runs");
    assert_eq!(var(notify_spec, "GITLAB_USER_EMAIL").as_deref(), Some("wes@example.com"), "who retried it");
    t.cleanup().await;
}

const AUTOMATIC: &str = r#"
stages: [build, deploy]
build:
  stage: build
  script: [echo build]
deploy:
  stage: deploy
  environment: production
  script: [echo deploy]
"#;

/// Automatic jobs of a protected environment run for deployers only when someone started
/// the pipeline here; push pipelines are not held back; a retry is no way around it.
#[tokio::test]
async fn automatic_deploys_need_a_deployer_behind_them() {
    let Some(t) = testdb::app().await else { return };
    let p = people(&t).await;
    let repo = t.repo(&p.admin, "app", AUTOMATIC).await;
    members(&t, repo.id, &p).await;
    crate::protected::save(&t.state, repo.id, "production", &[p.dana.id]).await.unwrap();
    let runner = t.runner(&p.admin).await;
    // Runs the build with `outcome`, then hands out what comes next.
    let after_build = async |outcome: &str| {
        let build = t.take(&runner).await.expect("build");
        assert_eq!(build.name, "build");
        t.finish(&build, outcome).await;
        t.take(&runner).await
    };

    // Started in the web UI by a writer who is not a deployer (an administrator would fare the same).
    let by_wes = t.pipeline(&repo, "web", Some(&p.wes)).await;
    assert!(after_build("success").await.is_none(), "deploy is not handed out");
    let deploy = t.job(&by_wes, "deploy").await;
    assert_eq!((deploy.status.as_str(), deploy.failure_reason.as_deref()), ("failed", Some("protected_environment")));
    let note = log(&t, deploy.id).await;
    assert!(note.contains("wes@example.com started this pipeline"), "{note}");
    assert!(note.contains("only the deployers of the protected environment production may deploy there"), "{note}");
    assert_eq!(t.pipeline_by_iid(&repo, by_wes.iid).await.status, "failed");

    // Through the API by an administrator who is not a deployer: the same.
    let by_admin = t.pipeline(&repo, "api", Some(&p.admin)).await;
    assert!(after_build("success").await.is_none());
    assert_eq!(t.job(&by_admin, "deploy").await.failure_reason.as_deref(), Some("protected_environment"));

    // Started by a deployer: runs, for them.
    let by_dana = t.pipeline(&repo, "web", Some(&p.dana)).await;
    let spec = after_build("success").await.expect("deploy runs");
    assert_eq!((spec.name.as_str(), var(&spec, "GITLAB_USER_EMAIL").as_deref()), ("deploy", Some("dana@example.com")));
    t.finish(&spec, "success").await;
    assert_eq!(t.pipeline_by_iid(&repo, by_dana.iid).await.status, "success");

    // Pushed by someone who is not a deployer: not held back (who can push decides).
    let pushed = t.pipeline(&repo, "push", Some(&p.wes)).await;
    let spec = after_build("success").await.expect("deploy runs");
    assert_eq!((spec.name.as_str(), var(&spec, "GITLAB_USER_EMAIL").as_deref()), ("deploy", Some("wes@example.com")));
    t.finish(&spec, "success").await;
    assert_eq!(t.pipeline_by_iid(&repo, pushed.iid).await.status, "success");

    // A deployer's pipeline whose build failed: retrying the build does not deploy for
    // whoever retried it unless they are a deployer too.
    let failed = t.pipeline(&repo, "web", Some(&p.dana)).await;
    assert!(after_build("failed").await.is_none());
    assert_eq!(t.job(&failed, "deploy").await.status, "skipped");
    let wes_token = t.token(&p.wes).await;
    let build = t.job(&failed, "build").await;
    assert_eq!(t.api_post(&wes_token, &format!("/repos/acme/app/jobs/{}/retry", build.id), json!({})).await.0, 200);
    assert!(after_build("success").await.is_none(), "deploy is refused");
    let deploy = t.job(&failed, "deploy").await;
    assert_eq!((deploy.failure_reason.as_deref(), deploy.started_by), (Some("protected_environment"), Some(p.wes.id)));
    assert!(log(&t, deploy.id).await.contains("wes@example.com retried an earlier job of this pipeline"));
    // A deployer retries the deploy itself.
    let dana_token = t.token(&p.dana).await;
    assert_eq!(t.api_post(&dana_token, &format!("/repos/acme/app/jobs/{}/retry", deploy.id), json!({})).await.0, 200);
    let spec = t.take(&runner).await.expect("deploy runs");
    assert_eq!((spec.name.as_str(), var(&spec, "GITLAB_USER_EMAIL").as_deref()), ("deploy", Some("dana@example.com")));
    t.finish(&spec, "success").await;

    // Unprotected again: the next pipeline by the same writer deploys as before, for its creator.
    assert_eq!(t.api_delete(&t.token(&p.mia).await, "/repos/acme/app/protected_environments/production").await, 204);
    t.pipeline(&repo, "web", Some(&p.wes)).await;
    let spec = after_build("success").await.expect("deploy runs");
    assert_eq!((spec.name.as_str(), var(&spec, "GITLAB_USER_EMAIL").as_deref()), ("deploy", Some("wes@example.com")));
    t.cleanup().await;
}

const GATE: &str = r#"
stages: [build, deploy]
gate:
  stage: build
  rules:
    - if: $CI_PIPELINE_SOURCE == "web"
      when: manual
  script: [echo gate]
check:
  stage: build
  rules:
    - if: $CI_PIPELINE_SOURCE == "api"
  script: [echo check]
deploy:
  stage: deploy
  environment: production
  rules:
    - if: $CI_PIPELINE_SOURCE == "api"
  script: [echo deploy]
"#;

/// A pipeline a job starts with its CI_JOB_TOKEN runs for the account the job runs for:
/// who played it, else who started its pipeline.
#[tokio::test]
async fn job_token_pipelines_run_for_the_job_user() {
    let Some(t) = testdb::app().await else { return };
    let p = people(&t).await;
    let repo = t.repo(&p.admin, "app", GATE).await;
    members(&t, repo.id, &p).await;
    crate::protected::save(&t.state, repo.id, "production", &[p.dana.id]).await.unwrap();
    let runner = t.runner(&p.admin).await;
    let trigger = "/repos/acme/app/pipelines";

    // Dana starts the pipeline, Wes (not a deployer) plays its unprotected gate.
    let up = t.pipeline(&repo, "web", Some(&p.dana)).await;
    let gate = t.job(&up, "gate").await;
    let wes = t.token(&p.wes).await;
    assert_eq!(t.api_post(&wes, &format!("/repos/acme/app/jobs/{}/play", gate.id), json!({})).await.0, 200);
    let gate_spec = t.take(&runner).await.expect("gate");
    assert_eq!(var(&gate_spec, "GITLAB_USER_EMAIL").as_deref(), Some("wes@example.com"));
    assert_eq!(var(&gate_spec, "CI_JOB_MANUAL").as_deref(), Some("true"));
    let (s, _) = t.api_post(&gate_spec.token, trigger, json!({ "ref": "release" })).await;
    assert_eq!(s, 400, "only on the job's own ref");
    let (s, body) = t.api_post(&gate_spec.token, trigger, json!({ "ref": "main" })).await;
    assert_eq!(s, 201, "{body}");
    let child = t.pipeline_by_iid(&repo, body["iid"].as_i64().unwrap() as i32).await;
    assert_eq!((child.source.as_str(), child.created_by, child.parent_job_id), ("api", Some(p.wes.id), Some(gate.id)));
    t.finish(&gate_spec, "success").await;

    let check = t.take(&runner).await.expect("check");
    assert_eq!((check.name.as_str(), var(&check, "GITLAB_USER_EMAIL").as_deref()), ("check", Some("wes@example.com")));
    let (s, _) = t.api_post(&check.token, trigger, json!({ "ref": "main" })).await;
    assert_eq!(s, 400, "a pipeline started by a job starts no more");
    let (s, body) = t.api_get(&check.token, &format!("{trigger}/{}", child.iid)).await;
    assert_eq!((s, body["started_by_job"]["id"].as_i64()), (200, Some(gate.id)));
    t.finish(&check, "success").await;
    assert!(t.take(&runner).await.is_none(), "the deploy would run for Wes");
    let deploy = t.job(&child, "deploy").await;
    assert_eq!(deploy.failure_reason.as_deref(), Some("protected_environment"));
    assert!(log(&t, deploy.id).await.contains("wes@example.com started this pipeline"));

    // The same, with the gate played by Dana: her pipeline deploys.
    let up = t.pipeline(&repo, "web", Some(&p.dana)).await;
    let dana = t.token(&p.dana).await;
    assert_eq!(
        t.api_post(&dana, &format!("/repos/acme/app/jobs/{}/play", t.job(&up, "gate").await.id), json!({})).await.0,
        200
    );
    let gate_spec = t.take(&runner).await.expect("gate");
    let (s, body) = t.api_post(&gate_spec.token, trigger, json!({ "ref": "main" })).await;
    assert_eq!(s, 201);
    let child = t.pipeline_by_iid(&repo, body["iid"].as_i64().unwrap() as i32).await;
    assert_eq!(child.created_by, Some(p.dana.id));
    t.finish(&gate_spec, "success").await;
    let check = t.take(&runner).await.expect("check");
    t.finish(&check, "success").await;
    let deploy = t.take(&runner).await.expect("deploy runs");
    assert_eq!(
        (deploy.name.as_str(), var(&deploy, "GITLAB_USER_EMAIL").as_deref()),
        ("deploy", Some("dana@example.com"))
    );
    t.cleanup().await;
}

const WAITING: &str = r#"
stages: [build, deploy]
build:
  stage: build
  script: [echo build]
lint:
  stage: build
  script: [echo lint]
deploy:
  stage: deploy
  environment: production
  script: [echo deploy]
trigger:
  stage: deploy
  script: [echo trigger]
notify:
  stage: deploy
  needs: [lint]
  script: [echo notify]
"#;

/// The automatic jobs waiting on a retried job run for whoever retried it, even when they
/// had not been skipped yet, and so do the pipelines they start with their job token; jobs
/// that do not wait on it keep running for the pipeline's creator.
#[tokio::test]
async fn what_waits_on_a_retry_runs_for_the_retrier() {
    let Some(t) = testdb::app().await else { return };
    let p = people(&t).await;
    let repo = t.repo(&p.admin, "app", WAITING).await;
    members(&t, repo.id, &p).await;
    crate::protected::save(&t.state, repo.id, "production", &[p.dana.id]).await.unwrap();
    let runner = t.runner(&p.admin).await;

    // Dana's pipeline: the build fails while lint still runs, so nothing after it is skipped yet.
    let up = t.pipeline(&repo, "web", Some(&p.dana)).await;
    let first = [t.take(&runner).await.expect("job"), t.take(&runner).await.expect("job")];
    let build = first.iter().find(|s| s.name == "build").expect("build");
    let lint = first.iter().find(|s| s.name == "lint").expect("lint");
    t.finish(build, "failed").await;
    assert_eq!(t.job(&up, "deploy").await.status, "created");

    // Wes, not a deployer, retries the build.
    let wes = t.token(&p.wes).await;
    let build_id = t.job(&up, "build").await.id;
    assert_eq!(t.api_post(&wes, &format!("/repos/acme/app/jobs/{build_id}/retry"), json!({})).await.0, 200);
    for (name, by) in [("deploy", Some(p.wes.id)), ("trigger", Some(p.wes.id)), ("notify", None)] {
        assert_eq!(t.job(&up, name).await.started_by, by, "{name}");
    }
    let build = t.take(&runner).await.expect("build again");
    t.finish(&build, "success").await;
    t.finish(lint, "success").await;

    let mut handed = Vec::new();
    while let Some(spec) = t.take(&runner).await {
        handed.push(spec);
    }
    let who = |name: &str| handed.iter().find(|s| s.name == name).and_then(|s| var(s, "GITLAB_USER_EMAIL"));
    assert_eq!(handed.len(), 2, "{:?}", handed.iter().map(|s| &s.name).collect::<Vec<_>>());
    assert_eq!(who("trigger").as_deref(), Some("wes@example.com"));
    assert_eq!(who("notify").as_deref(), Some("dana@example.com"), "does not wait on the build");
    let deploy = t.job(&up, "deploy").await;
    assert_eq!(deploy.failure_reason.as_deref(), Some("protected_environment"));
    let note = log(&t, deploy.id).await;
    assert!(note.contains("wes@example.com retried an earlier job of this pipeline that this one waits on"), "{note}");

    // The pipeline the trigger job starts is Wes's too.
    let trigger = handed.iter().find(|s| s.name == "trigger").expect("trigger");
    let (s, body) = t.api_post(&trigger.token, "/repos/acme/app/pipelines", json!({ "ref": "main" })).await;
    assert_eq!(s, 201, "{body}");
    assert_eq!(t.pipeline_by_iid(&repo, body["iid"].as_i64().unwrap() as i32).await.created_by, Some(p.wes.id));
    t.cleanup().await;
}

/// A pipeline whose creator's account was deleted before its deploy ran deploys nothing:
/// a deleted account is nobody's deployer.
#[tokio::test]
async fn a_deleted_account_deploys_nothing() {
    let Some(t) = testdb::app().await else { return };
    let p = people(&t).await;
    let repo = t.repo(&p.admin, "app", AUTOMATIC).await;
    members(&t, repo.id, &p).await;
    let gone = t.user("gone@example.com", false).await;
    crate::ops::set_member(&t.state, repo.id, gone.id, Role::Write).await.unwrap();
    crate::protected::save(&t.state, repo.id, "production", &[p.dana.id, gone.id]).await.unwrap();
    let runner = t.runner(&p.admin).await;

    let pipeline = t.pipeline(&repo, "web", Some(&gone)).await;
    let build = t.take(&runner).await.expect("build");
    sqlx::query("DELETE FROM users WHERE id = $1").bind(gone.id).execute(&t.state.db).await.unwrap();
    t.finish(&build, "success").await;
    assert!(t.take(&runner).await.is_none(), "deploy is refused");
    let deploy = t.job(&pipeline, "deploy").await;
    assert_eq!(deploy.failure_reason.as_deref(), Some("protected_environment"));
    let note = log(&t, deploy.id).await;
    assert!(note.contains("a deleted account started this pipeline"), "{note}");
    t.cleanup().await;
}

/// Settings through the API: maintainers only, existing active accounts only.
#[tokio::test]
async fn protected_environments_api() {
    let Some(t) = testdb::app().await else { return };
    let p = people(&t).await;
    let repo = t.repo(&p.admin, "app", AUTOMATIC).await;
    members(&t, repo.id, &p).await;
    let outsider = t.user("out@example.com", false).await;
    let gone = t.user("gone@example.com", false).await;
    sqlx::query("UPDATE users SET disabled = TRUE WHERE id = $1").bind(gone.id).execute(&t.state.db).await.unwrap();
    let (mia, wes, out) = (t.token(&p.mia).await, t.token(&p.wes).await, t.token(&outsider).await);
    let envs = "/repos/acme/app/protected_environments";
    let dana = json!({ "deployers": ["dana@example.com"] });

    assert_eq!(t.api_get(&mia, envs).await, (200, json!([])));
    assert_eq!(t.api_put(&wes, &format!("{envs}/production"), dana.clone()).await.0, 403, "write is not maintain");
    assert_eq!(t.api_get(&wes, envs).await.0, 403);
    assert_eq!(t.api_get(&out, envs).await.0, 404, "no role: like a missing repository");
    for (deployers, why) in [
        (json!(["nobody@example.com"]), "There is no account `nobody@example.com`."),
        (json!(["gone@example.com"]), "The account gone@example.com is disabled."),
        (json!([]), "Name at least one deployer (an account's email)."),
    ] {
        let (s, body) = t.api_put(&mia, &format!("{envs}/production"), json!({ "deployers": deployers })).await;
        assert_eq!((s, body["message"].as_str()), (400, Some(why)));
    }
    let both = json!({ "deployers": ["dana@example.com", "mia@example.com", "dana@example.com"] });
    let (s, body) = t.api_put(&mia, &format!("{envs}/production"), both).await;
    assert_eq!((s, body), (200, json!({ "name": "production", "deployers": ["dana@example.com", "mia@example.com"] })));
    // Saving again replaces the list.
    t.api_put(&mia, &format!("{envs}/production"), dana).await;
    t.api_put(&mia, &format!("{envs}/review/*"), json!({ "deployers": ["wes@example.com"] })).await;
    assert_eq!(
        t.api_get(&mia, envs).await,
        (
            200,
            json!([
                { "name": "production", "deployers": ["dana@example.com"] },
                { "name": "review/*", "deployers": ["wes@example.com"] },
            ])
        )
    );
    assert_eq!(t.api_delete(&wes, &format!("{envs}/production")).await, 403);
    assert_eq!(t.api_delete(&mia, &format!("{envs}/review%2F*")).await, 204);
    assert_eq!(t.api_delete(&mia, &format!("{envs}/review%2F*")).await, 404);
    assert_eq!(t.api_get(&mia, envs).await.1.as_array().unwrap().len(), 1);
    t.cleanup().await;
}

/// The web UI: play and retry buttons only for deployers, a clear refusal otherwise, who
/// played a job, and the settings section.
#[tokio::test]
async fn web_pages_follow_the_deployers() {
    let Some(t) = testdb::app().await else { return };
    let p = people(&t).await;
    let repo = t.repo(&p.admin, "app", MANUAL).await;
    members(&t, repo.id, &p).await;
    crate::protected::save(&t.state, repo.id, "production", &[p.dana.id]).await.unwrap();
    let pipeline = t.pipeline(&repo, "web", Some(&p.wes)).await;
    let deploy = t.job(&pipeline, "deploy").await;
    let notify = t.job(&pipeline, "notify").await;
    let (wes, dana, admin) = (t.cookie(&p.wes).await, t.cookie(&p.dana).await, t.cookie(&p.admin).await);
    let job_page = format!("/acme/app/-/jobs/{}", deploy.id);
    let play_form = format!(r#"action="/acme/app/-/jobs/{}/play""#, deploy.id);

    for cookie in [&wes, &admin] {
        let (s, html) = t.page(cookie, &job_page).await;
        assert_eq!(s, 200);
        assert!(!html.contains(&play_form), "no Run job button that works");
        assert!(html.contains(r#"<button class="btn" type="button" disabled title="Only the deployers"#));
        assert!(html.contains("Only the deployers of the protected environment production can run or retry this job."));
        let (_, html) = t.page(cookie, &format!("/acme/app/-/pipelines/{}", pipeline.iid)).await;
        assert!(!html.contains(&play_form));
        assert!(html.contains(&format!(r#"action="/acme/app/-/jobs/{}/play""#, notify.id)), "unprotected: as before");
    }
    let (s, html) = t.form(&wes, &format!("{job_page}/play"), &[]).await;
    assert_eq!(s, 403);
    assert!(html.contains("Only the deployers of the protected environment production may run or retry `deploy`"));
    assert_eq!(t.job(&pipeline, "deploy").await.status, "manual");

    let (_, html) = t.page(&dana, &job_page).await;
    assert!(html.contains(&play_form));
    assert!(!html.contains("Only the deployers"));
    let (s, _) = t.form(&dana, &format!("{job_page}/play"), &[]).await;
    assert_eq!(s, 303);
    let (_, html) = t.page(&wes, &job_page).await;
    assert!(html.contains("<dt>Played by</dt><dd>dana@example.com</dd>"), "{html}");

    // Settings → Protected environments.
    let mia = t.cookie(&p.mia).await;
    let (_, html) = t.page(&mia, "/acme/app/-/settings").await;
    assert!(html.contains(r#"<section class="settings-section" id="protected-environments">"#));
    assert!(html.contains(r#"<input type="text" name="deployers" value="dana@example.com""#));
    let settings = "/acme/app/-/settings/protected-environments";
    let (_, html) =
        t.form(&mia, settings, &[("name", "staging"), ("deployers", "dana@example.com, x@example.com")]).await;
    assert!(html.contains("There is no account `x@example.com`."));
    let (s, html) =
        t.form(&mia, settings, &[("name", " staging "), ("deployers", "dana@example.com wes@example.com")]).await;
    assert_eq!(s, 200);
    assert!(html.contains("staging is protected: 2 deployers."), "{html}");
    let rules = crate::protected::Rules::load(&t.state.db, repo.id).await.unwrap();
    assert!(rules.refusing("staging", p.wes.id).is_none() && rules.refusing("staging", p.mia.id).is_some());
    assert_eq!(t.form(&wes, settings, &[("name", "x"), ("deployers", "wes@example.com")]).await.0, 403);
    let id: i64 = sqlx::query_scalar("SELECT id FROM protected_environments WHERE name = 'staging'")
        .fetch_one(&t.state.db)
        .await
        .unwrap();
    let (s, _) = t.form(&mia, &format!("{settings}/{id}/delete"), &[]).await;
    assert_eq!(s, 303);
    assert!(crate::protected::Rules::load(&t.state.db, repo.id).await.unwrap().protecting("staging").is_none());
    t.cleanup().await;
}
