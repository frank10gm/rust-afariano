//! Job artifacts end to end, against Postgres (see `crate::testdb`): uploads and downloads
//! through the real routes, who may download, expiry, and runners without the feature.

use std::path::PathBuf;

use reqwest::header::HeaderMap;
use rust_afariano_proto as proto;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::access::Role;
use crate::models::Runner;
use crate::testdb::{self, TestApp};

/// A Terraform-like pair: `plan` keeps a file only jobs may read, `apply` (manual,
/// played later) needs exactly that file.
const PLAN: &str = r#"
stages: [plan, apply]
plan:
  stage: plan
  script: [terraform plan -out=plan.tfplan]
  artifacts:
    paths: [plan.tfplan]
    expire_in: 1 hour
    access: none
lint:
  stage: plan
  script: [echo lint]
apply:
  stage: apply
  when: manual
  dependencies: [plan]
  script: [terraform apply plan.tfplan]
notify:
  stage: apply
  dependencies: []
  script: [echo done]
"#;

fn gz(data: &[u8]) -> Vec<u8> {
    use std::io::Write as _;
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

fn sha(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// `PUT /api/v1/runner/jobs/{id}/artifacts` with `token`.
async fn put(t: &TestApp, job_id: i64, token: &str, body: Vec<u8>) -> (u16, Value) {
    let resp = t
        .http
        .put(format!("{}/api/v1/runner/jobs/{job_id}/artifacts", t.url))
        .bearer_auth(token)
        .header("content-type", "application/gzip")
        .body(body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
}

/// A `GET` with a bearer token (`Some`) or a session cookie: status, headers, body.
async fn get(t: &TestApp, path: &str, token: Option<&str>, cookie: Option<&str>) -> (u16, HeaderMap, Vec<u8>) {
    let mut req = t.http.get(format!("{}{path}", t.url));
    if let Some(token) = token {
        req = req.bearer_auth(token);
    }
    if let Some(cookie) = cookie {
        req = req.header("cookie", cookie);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    (status, headers, resp.bytes().await.unwrap().to_vec())
}

/// What job `token` gets from `GET /api/v1/runner/jobs/{job_id}/artifacts`.
async fn fetch(t: &TestApp, job_id: i64, token: &str) -> (u16, HeaderMap, Vec<u8>) {
    get(t, &format!("/api/v1/runner/jobs/{job_id}/artifacts"), Some(token), None).await
}

fn message(body: &[u8]) -> String {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    v["message"].as_str().unwrap_or_default().to_string()
}

/// The archives stored on disk.
fn stored(t: &TestApp) -> Vec<PathBuf> {
    let root = super::root(&t.state.cfg.data_dir);
    let mut out = Vec::new();
    for bucket in std::fs::read_dir(&root).unwrap().flatten() {
        if bucket.file_name() == "tmp" || !bucket.path().is_dir() {
            continue;
        }
        out.extend(std::fs::read_dir(bucket.path()).unwrap().flatten().map(|f| f.path()));
    }
    out
}

async fn log(t: &TestApp, job_id: i64) -> String {
    String::from_utf8_lossy(&t.state.logs.read(job_id, 0, 1 << 20).await.unwrap()).into_owned()
}

/// Takes jobs until `name` comes, finishing the others as successful.
async fn take_named(t: &TestApp, runner: &Runner, name: &str) -> proto::JobSpec {
    for _ in 0..10 {
        let spec = t.take(runner).await.unwrap_or_else(|| panic!("no job while waiting for {name}"));
        if spec.name == name {
            return spec;
        }
        t.finish(&spec, "success").await;
    }
    panic!("{name} never came");
}

/// `POST /api/v1/runner/jobs/request` as a runner that says `hello`.
async fn request(t: &TestApp, runner_token: &str, hello: Value) -> Option<proto::JobSpec> {
    let resp = t
        .http
        .post(format!("{}/api/v1/runner/jobs/request", t.url))
        .bearer_auth(runner_token)
        .json(&hello)
        .send()
        .await
        .unwrap();
    match resp.status().as_u16() {
        200 => Some(resp.json().await.unwrap()),
        204 => None,
        s => panic!("request: HTTP {s}"),
    }
}

/// Upload by the job itself only, while it runs; download by the later jobs of the same
/// pipeline that depend on it, and by no other job.
#[tokio::test]
async fn jobs_get_the_artifacts_of_their_dependencies_only() {
    let Some(t) = testdb::app().await else { return };
    let admin = t.user("admin@example.com", true).await;
    let pat = t.token(&admin).await;
    let repo = t.repo(&admin, "app", PLAN).await;
    let runner = t.runner(&admin).await;
    let p = t.pipeline(&repo, "push", Some(&admin)).await;

    let plan = t.take(&runner).await.unwrap();
    assert_eq!(plan.name, "plan");
    let art = plan.artifacts.clone().expect("plan keeps artifacts");
    assert_eq!(art.paths, ["plan.tfplan"]);
    assert_eq!(art.when, proto::ArtifactsWhen::OnSuccess);
    assert_eq!(art.max_size, 100 << 20);
    assert!(plan.dependencies.is_empty());
    let lint = t.take(&runner).await.unwrap();
    assert_eq!(lint.name, "lint");
    assert!(lint.artifacts.is_none());

    let first = gz(b"plan v1, with a token in it");
    // Only the job itself, with the token of a running job.
    assert_eq!(put(&t, plan.id, &lint.token, first.clone()).await.0, 403);
    assert_eq!(put(&t, plan.id, "rfj_not-a-token", first.clone()).await.0, 401);
    assert_eq!(put(&t, plan.id, &pat, first.clone()).await.0, 401);
    // Nothing to keep, or not an archive.
    let (s, v) = put(&t, lint.id, &lint.token, first.clone()).await;
    assert_eq!(s, 400, "{v}");
    let (s, v) = put(&t, plan.id, &plan.token, b"plain text".to_vec()).await;
    assert_eq!((s, v["message"].as_str().unwrap()), (400, "artifacts must be a gzip-compressed tar archive"));
    assert!(stored(&t).is_empty());

    let (s, v) = put(&t, plan.id, &plan.token, first.clone()).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(v["size"], first.len());
    assert_eq!(v["sha256"], sha(&first));
    assert!(v["expire_at"].is_string());
    // A second upload replaces the first, file included.
    let plan_file = gz(b"plan v2, with a token in it");
    assert_eq!(put(&t, plan.id, &plan.token, plan_file.clone()).await.0, 201);
    assert_eq!(stored(&t).len(), 1);
    t.finish(&plan, "success").await;
    t.finish(&lint, "success").await;
    // Over: the token is no longer valid.
    assert_eq!(put(&t, plan.id, &plan.token, first.clone()).await.0, 401);

    // `dependencies: []`: downloads nothing, and may not.
    let notify = t.take(&runner).await.unwrap();
    assert_eq!(notify.name, "notify");
    assert!(notify.dependencies.is_empty());
    assert_eq!(fetch(&t, plan.id, &notify.token).await.0, 404);
    t.finish(&notify, "success").await;

    // `apply`, played later, gets exactly `plan`'s file.
    let apply_job = t.job(&p, "apply").await;
    let (s, v) = t.api_post(&pat, &format!("/repos/acme/app/jobs/{}/play", apply_job.id), json!({})).await;
    assert_eq!(s, 200, "{v}");
    let apply = t.take(&runner).await.unwrap();
    assert_eq!(apply.name, "apply");
    assert_eq!(
        apply.dependencies,
        [proto::ArtifactDownload {
            job_id: plan.id,
            job_name: "plan".into(),
            size: plan_file.len() as u64,
            sha256: sha(&plan_file),
        }]
    );
    let (s, h, body) = fetch(&t, plan.id, &apply.token).await;
    assert_eq!(s, 200);
    assert_eq!(body, plan_file);
    assert_eq!(h["content-type"], "application/gzip");
    assert_eq!(h["cache-control"], "private, no-store");
    assert_eq!(h["content-disposition"], "attachment; filename=\"artifacts.tar.gz\"");
    assert_eq!(h["x-content-type-options"], "nosniff");
    // Not a dependency (and nothing kept).
    assert_eq!(fetch(&t, lint.id, &apply.token).await.0, 404);
    assert_eq!(fetch(&t, apply.id, &apply.token).await.0, 404);

    // Jobs of another pipeline, or of another repository: as if there were nothing.
    let _p2 = t.pipeline(&repo, "push", Some(&admin)).await;
    let other_pipeline = t.take(&runner).await.unwrap();
    assert_ne!(other_pipeline.pipeline_id, p.id);
    assert_eq!(fetch(&t, plan.id, &other_pipeline.token).await.0, 404);
    let _ = t.take(&runner).await.unwrap();
    let other = t.repo(&admin, "other", PLAN).await;
    let _ = t.pipeline(&other, "push", Some(&admin)).await;
    let other_repo = t.take(&runner).await.unwrap();
    assert_ne!(other_repo.project_path, apply.project_path);
    assert_eq!(fetch(&t, plan.id, &other_repo.token).await.0, 404);

    // Finished, unknown or personal tokens: 401.
    assert_eq!(fetch(&t, plan.id, &notify.token).await.0, 401);
    assert_eq!(fetch(&t, plan.id, "rfj_not-a-token").await.0, 401);
    assert_eq!(fetch(&t, plan.id, &pat).await.0, 401);
    t.cleanup().await;
}

/// The size limit holds whether the runner announces the size or not, and a refused
/// upload leaves nothing behind.
#[tokio::test]
async fn uploads_stop_at_the_size_limit() {
    let Some(t) = testdb::app_with(&["--artifacts-max-size-mb", "1"]).await else { return };
    let admin = t.user("admin@example.com", true).await;
    let repo = t.repo(&admin, "app", PLAN).await;
    let runner = t.runner(&admin).await;
    let _p = t.pipeline(&repo, "push", Some(&admin)).await;
    let plan = t.take(&runner).await.unwrap();
    assert_eq!(plan.artifacts.as_ref().unwrap().max_size, 1 << 20);

    let mut big = vec![0u8; (1 << 20) + 1];
    big[..2].copy_from_slice(&[0x1f, 0x8b]);
    let (s, v) = put(&t, plan.id, &plan.token, big.clone()).await;
    assert_eq!(s, 413);
    assert!(v["message"].as_str().unwrap().contains("larger than the 1 MiB"), "{v}");
    // Streamed with no length: cut off on the way.
    let chunks: Vec<Result<Vec<u8>, std::io::Error>> = big.chunks(64 << 10).map(|c| Ok(c.to_vec())).collect();
    let body = axum::body::Body::from_stream(futures_util::stream::iter(chunks));
    let err = super::upload(&t.state, plan.id, body, None).await.unwrap_err();
    assert!(matches!(err, crate::error::AppError::TooLarge(_)), "{err:?}");
    assert!(stored(&t).is_empty());
    let tmp = super::root(&t.state.cfg.data_dir).join("tmp");
    assert_eq!(std::fs::read_dir(tmp).map(|d| d.count()).unwrap_or(0), 0);
    assert!(super::get(&t.state.db, plan.id).await.unwrap().is_none());
    // Up to the limit is fine.
    big.truncate(1 << 20);
    assert_eq!(put(&t, plan.id, &plan.token, big).await.0, 201);
    t.cleanup().await;
}

const ACCESS: &str = r#"
everyone:
  script: [make]
  artifacts: {paths: [out], name: "$CI_JOB_NAME-$CI_COMMIT_REF_SLUG"}
developers:
  script: [make]
  artifacts: {paths: [out], access: developer}
maintainers:
  script: [make]
  artifacts: {paths: [out], access: maintainer}
nobody:
  script: [make]
  artifacts: {paths: [out], access: none}
"#;

/// People download as `artifacts:access` allows, on the web and through the API;
/// `none` keeps out everyone, administrators included. Maintainers delete.
#[tokio::test]
async fn people_download_as_access_allows() {
    let Some(t) = testdb::app().await else { return };
    let admin = t.user("admin@example.com", true).await;
    let mia = t.user("mia@example.com", false).await;
    let wes = t.user("wes@example.com", false).await;
    let rita = t.user("rita@example.com", false).await;
    let olga = t.user("olga@example.com", false).await;
    let repo = t.repo(&admin, "app", ACCESS).await;
    for (u, role) in [(&mia, Role::Maintain), (&wes, Role::Write), (&rita, Role::Read)] {
        crate::ops::set_member(&t.state, repo.id, u.id, role).await.unwrap();
    }
    let runner = t.runner(&admin).await;
    let p = t.pipeline(&repo, "push", Some(&admin)).await;
    let mut ids = std::collections::HashMap::new();
    for _ in 0..4 {
        let spec = t.take(&runner).await.unwrap();
        assert_eq!(put(&t, spec.id, &spec.token, gz(spec.name.as_bytes())).await.0, 201);
        t.finish(&spec, "success").await;
        ids.insert(spec.name.clone(), spec.id);
    }

    let people = [("admin", &admin), ("mia", &mia), ("wes", &wes), ("rita", &rita), ("olga", &olga)];
    let mut tokens = std::collections::HashMap::new();
    let mut cookies = std::collections::HashMap::new();
    for (name, u) in people {
        tokens.insert(name, t.token(u).await);
        cookies.insert(name, t.cookie(u).await);
    }
    for (job, expected) in [
        ("everyone", [200, 200, 200, 200, 404]),
        ("developers", [200, 200, 200, 403, 404]),
        ("maintainers", [200, 200, 403, 403, 404]),
        ("nobody", [403, 403, 403, 403, 404]),
    ] {
        let id = ids[job];
        for ((who, _), want) in people.iter().zip(expected) {
            let (s, h, body) =
                get(&t, &format!("/api/v1/repos/acme/app/jobs/{id}/artifacts"), Some(&tokens[who]), None).await;
            assert_eq!(s, want, "API: {who} downloading {job}");
            let (s, _, _) = get(&t, &format!("/acme/app/-/jobs/{id}/artifacts"), None, Some(&cookies[who])).await;
            assert_eq!(s, want, "web: {who} downloading {job}");
            if want == 200 {
                assert_eq!(body, gz(job.as_bytes()));
                assert_eq!(h["cache-control"], "private, no-store");
            } else {
                assert!(!body.starts_with(&[0x1f, 0x8b]), "{who} got {job}'s archive");
            }
        }
    }
    // `artifacts:name`, made safe.
    let (_, h, _) =
        get(&t, &format!("/acme/app/-/jobs/{}/artifacts", ids["everyone"]), None, Some(&cookies["rita"])).await;
    assert_eq!(h["content-disposition"], "attachment; filename=\"everyone-main.tar.gz\"");

    // The job page: a download button for those who may, delete for maintainers.
    let page = |who: &'static str, job: &'static str| {
        let (t, cookies, ids) = (&t, &cookies, &ids);
        async move { t.page(&cookies[who], &format!("/acme/app/-/jobs/{}", ids[job])).await.1 }
    };
    let download = |job: &str| format!("/acme/app/-/jobs/{}/artifacts\"", ids[job]);
    let delete = |job: &str| format!("/acme/app/-/jobs/{}/artifacts/delete\"", ids[job]);
    let html = page("rita", "everyone").await;
    assert!(html.contains("Job artifacts") && html.contains(&download("everyone")), "{html}");
    assert!(!html.contains(&delete("everyone")));
    let html = page("mia", "nobody").await;
    assert!(html.contains("Only the jobs that need them"));
    assert!(!html.contains(&download("nobody")) && html.contains(&delete("nobody")));
    let html = page("admin", "nobody").await;
    assert!(!html.contains(&download("nobody")));
    // The API's pipeline shows them.
    let (_, v) = t.api_get(&tokens["rita"], &format!("/repos/acme/app/pipelines/{}", p.iid)).await;
    let nobody = v["jobs"].as_array().unwrap().iter().find(|j| j["name"] == "nobody").unwrap().clone();
    assert_eq!(nobody["artifacts"]["access"], "none");
    assert_eq!(nobody["artifacts"]["status"], "available");

    // Delete: maintainers only, then they are gone for everyone.
    let api = |job: &str| format!("/repos/acme/app/jobs/{}/artifacts", ids[job]);
    assert_eq!(t.api_delete(&tokens["wes"], &api("nobody")).await, 403);
    assert_eq!(t.api_delete(&tokens["mia"], &api("nobody")).await, 204);
    assert_eq!(t.api_delete(&tokens["mia"], &api("nobody")).await, 404);
    let (s, _) = t.form(&cookies["wes"], &format!("/acme/app/-/jobs/{}/artifacts/delete", ids["everyone"]), &[]).await;
    assert_eq!(s, 403);
    let (s, _) = t.form(&cookies["mia"], &format!("/acme/app/-/jobs/{}/artifacts/delete", ids["everyone"]), &[]).await;
    assert_eq!(s, 303);
    let (s, _, body) = get(&t, &format!("/api/v1{}", api("everyone")), Some(&tokens["rita"]), None).await;
    assert_eq!(s, 410);
    assert!(message(&body).contains("were deleted"), "{}", message(&body));
    assert_eq!(stored(&t).len(), 2);
    t.cleanup().await;
}

/// GitLab's approval window: when `apply` is played after `plan`'s `expire_in`, it fails
/// instead of running without the plan, and its log says why.
#[tokio::test]
async fn expired_artifacts_fail_the_jobs_that_need_them() {
    let Some(t) = testdb::app().await else { return };
    let admin = t.user("admin@example.com", true).await;
    let pat = t.token(&admin).await;
    let repo = t.repo(&admin, "app", PLAN).await;
    let runner = t.runner(&admin).await;
    let p = t.pipeline(&repo, "push", Some(&admin)).await;
    let plan = take_named(&t, &runner, "plan").await;
    assert_eq!(put(&t, plan.id, &plan.token, gz(b"plan")).await.0, 201);
    t.finish(&plan, "success").await;
    let notify = take_named(&t, &runner, "notify").await;
    t.finish(&notify, "success").await;

    // Played in time: it runs; then the artifacts expire while it runs.
    let apply_job = t.job(&p, "apply").await;
    t.api_post(&pat, &format!("/repos/acme/app/jobs/{}/play", apply_job.id), json!({})).await;
    let apply = t.take(&runner).await.unwrap();
    assert_eq!(fetch(&t, plan.id, &apply.token).await.0, 200);
    sqlx::query("UPDATE job_artifacts SET expire_at = now() - interval '1 minute'").execute(&t.state.db).await.unwrap();
    let (s, _, body) = fetch(&t, plan.id, &apply.token).await;
    assert_eq!(s, 410);
    let why = message(&body);
    assert!(why.starts_with(&format!("the artifacts of `plan` (job #{}) expired at ", plan.id)), "{why}");
    t.finish(&apply, "failed").await;

    // Retried (or played) after expiry: not run.
    let (s, v) = t.api_post(&pat, &format!("/repos/acme/app/jobs/{}/retry", apply.id), json!({})).await;
    assert_eq!(s, 200, "{v}");
    assert!(t.take(&runner).await.is_none());
    let retried = t.job(&p, "apply").await;
    assert_eq!(retried.status, "failed");
    assert_eq!(retried.failure_reason.as_deref(), Some("missing_dependency_failure"));
    let text = log(&t, retried.id).await;
    assert!(text.contains(&format!("Not run: the artifacts of `plan` (job #{}) expired at", plan.id)), "{text}");

    // The background task removes the file; the row stays, so jobs keep failing.
    assert_eq!(stored(&t).len(), 1);
    super::expire(&t.state).await.unwrap();
    assert!(stored(&t).is_empty());
    let a = super::get(&t.state.db, plan.id).await.unwrap().unwrap();
    assert_eq!(a.deleted_reason.as_deref(), Some("expired"));
    t.api_post(&pat, &format!("/repos/acme/app/jobs/{}/retry", retried.id), json!({})).await;
    assert!(t.take(&runner).await.is_none());
    assert_eq!(t.job(&p, "apply").await.failure_reason.as_deref(), Some("missing_dependency_failure"));
    t.cleanup().await;
}

const GATED: &str = r#"
stages: [build, test]
build:
  stage: build
  script: [make]
  artifacts: {paths: [dist]}
lint:
  stage: build
  script: [lint]
unit:
  stage: test
  script: [make test]
docs:
  stage: test
  dependencies: []
  script: [make docs]
smoke:
  stage: test
  needs: [lint]
  script: [make smoke]
"#;

/// A runner from before artifacts (the Mac Studio's 0.5.0) keeps getting the other jobs;
/// those that upload or download artifacts wait for a runner that declares the feature,
/// and their page says so.
#[tokio::test]
async fn runners_without_artifacts_support_leave_those_jobs_pending() {
    let Some(t) = testdb::app().await else { return };
    let admin = t.user("admin@example.com", true).await;
    let pat = t.token(&admin).await;
    let cookie = t.cookie(&admin).await;
    let repo = t.repo(&admin, "app", GATED).await;
    let (old, old_token) = t.runner_with_token(&admin).await;
    let (_new, new_token) = t.runner_with_token(&admin).await;
    let p = t.pipeline(&repo, "push", Some(&admin)).await;

    // What a 0.5.0 runner sends: no `features`.
    let hello_old = json!({"version": "0.5.0", "platform": "darwin/arm64", "executor": "shell", "hostname": "studio"});
    let lint = request(&t, &old_token, hello_old.clone()).await.expect("lint for the old runner");
    assert_eq!(lint.name, "lint");
    let build = t.job(&p, "build").await;
    assert_eq!(build.status, "pending");
    let (_, html) = t.page(&cookie, &format!("/acme/app/-/jobs/{}", build.id)).await;
    assert!(html.contains("no runner online supports them"), "{html}");
    let (_, runners) = t.api_get(&pat, "/runners").await;
    assert!(runners.as_array().unwrap().iter().all(|r| r["features"] == json!([])), "{runners}");

    let hello_new = json!({"version": "0.9.0", "platform": "linux/amd64", "executor": "docker", "hostname": "ci",
                           "features": ["artifacts"]});
    let build = request(&t, &new_token, hello_new.clone()).await.expect("build for the new runner");
    assert_eq!(build.name, "build");
    assert_eq!(put(&t, build.id, &build.token, gz(b"dist")).await.0, 201);
    t.finish(&build, "success").await;
    t.finish(&lint, "success").await;
    let (_, runners) = t.api_get(&pat, "/runners").await;
    assert!(runners.as_array().unwrap().iter().any(|r| r["features"] == json!(["artifacts"])), "{runners}");

    // `unit` downloads `build`'s artifacts; `docs` and `smoke` (needs a job that kept
    // nothing) do not: the old runner gets those two, never `unit`.
    let mut got = Vec::new();
    while let Some(spec) = t.take_as(&old, &[]).await {
        got.push(spec.name.clone());
        t.finish(&spec, "success").await;
    }
    assert_eq!(got, ["docs", "smoke"]);
    let unit = t.job(&p, "unit").await;
    assert_eq!(unit.status, "pending");
    // The page says why, while no runner with the feature is online.
    sqlx::query("UPDATE runners SET contacted_at = now() - interval '1 hour'").execute(&t.state.db).await.unwrap();
    let (_, html) = t.page(&cookie, &format!("/acme/app/-/jobs/{}", unit.id)).await;
    assert!(html.contains("no runner online supports them"), "{html}");

    let unit = request(&t, &new_token, hello_new).await.expect("unit for the new runner");
    assert_eq!(unit.name, "unit");
    assert_eq!(unit.dependencies.len(), 1);
    assert_eq!(unit.dependencies[0].job_name, "build");
    t.cleanup().await;
}

/// A retried job's new run makes new artifacts, and later jobs get those.
#[tokio::test]
async fn later_jobs_get_the_latest_attempt() {
    let Some(t) = testdb::app().await else { return };
    let admin = t.user("admin@example.com", true).await;
    let pat = t.token(&admin).await;
    let repo = t.repo(&admin, "app", PLAN).await;
    let runner = t.runner(&admin).await;
    let p = t.pipeline(&repo, "push", Some(&admin)).await;
    let first = take_named(&t, &runner, "plan").await;
    assert_eq!(put(&t, first.id, &first.token, gz(b"first")).await.0, 201);
    t.finish(&first, "success").await;

    let (s, v) = t.api_post(&pat, &format!("/repos/acme/app/jobs/{}/retry", first.id), json!({})).await;
    assert_eq!(s, 200, "{v}");
    let second = take_named(&t, &runner, "plan").await;
    assert_ne!(second.id, first.id);
    let latest = gz(b"second");
    assert_eq!(put(&t, second.id, &second.token, latest.clone()).await.0, 201);
    t.finish(&second, "success").await;

    let apply_job = t.job(&p, "apply").await;
    t.api_post(&pat, &format!("/repos/acme/app/jobs/{}/play", apply_job.id), json!({})).await;
    let apply = take_named(&t, &runner, "apply").await;
    assert_eq!(apply.dependencies.len(), 1);
    assert_eq!((apply.dependencies[0].job_id, &apply.dependencies[0].sha256), (second.id, &sha(&latest)));
    assert_eq!(fetch(&t, second.id, &apply.token).await.2, latest);
    assert_eq!(fetch(&t, first.id, &apply.token).await.0, 404);
    t.cleanup().await;
}

/// Deleting a repository removes its archives; files no row refers to go at startup.
#[tokio::test]
async fn deleting_a_repository_removes_its_artifacts() {
    let Some(t) = testdb::app().await else { return };
    let admin = t.user("admin@example.com", true).await;
    let cookie = t.cookie(&admin).await;
    let repo = t.repo(&admin, "app", PLAN).await;
    let runner = t.runner(&admin).await;
    let _p = t.pipeline(&repo, "push", Some(&admin)).await;
    let plan = take_named(&t, &runner, "plan").await;
    assert_eq!(put(&t, plan.id, &plan.token, gz(b"plan")).await.0, 201);
    t.finish(&plan, "success").await;
    assert_eq!(stored(&t).len(), 1);

    let (s, _) = t.form(&cookie, "/acme/app/-/settings/delete", &[("confirm", "acme/app")]).await;
    assert_eq!(s, 303);
    assert!(stored(&t).is_empty());
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM job_artifacts").fetch_one(&t.state.db).await.unwrap();
    assert_eq!(count, 0);

    let orphan = super::root(&t.state.cfg.data_dir).join("7");
    std::fs::create_dir_all(&orphan).unwrap();
    std::fs::write(orphan.join("7001-00.tar.gz"), b"left behind").unwrap();
    super::sweep(&t.state).await.unwrap();
    assert!(stored(&t).is_empty());
    t.cleanup().await;
}

/// A dependency retried after its dependent was played: the dependent waits for the new
/// run instead of taking the old plan, and fails if the new run ends without artifacts.
#[tokio::test]
async fn jobs_wait_for_a_retried_dependency_to_finish() {
    let Some(t) = testdb::app().await else { return };
    let admin = t.user("admin@example.com", true).await;
    let pat = t.token(&admin).await;
    let cookie = t.cookie(&admin).await;
    let repo = t.repo(&admin, "app", PLAN).await;
    let runner = t.runner(&admin).await;
    let p = t.pipeline(&repo, "push", Some(&admin)).await;
    let first = take_named(&t, &runner, "plan").await;
    assert_eq!(put(&t, first.id, &first.token, gz(b"first")).await.0, 201);
    t.finish(&first, "success").await;
    let notify = take_named(&t, &runner, "notify").await;
    t.finish(&notify, "success").await;

    // `plan` retried, `apply` played before the new run is taken.
    let (s, v) = t.api_post(&pat, &format!("/repos/acme/app/jobs/{}/retry", first.id), json!({})).await;
    assert_eq!(s, 200, "{v}");
    let second_job = t.job(&p, "plan").await;
    assert_ne!(second_job.id, first.id);
    let apply_job = t.job(&p, "apply").await;
    let (s, v) = t.api_post(&pat, &format!("/repos/acme/app/jobs/{}/play", apply_job.id), json!({})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(t.job(&p, "apply").await.status, "pending");
    let (_, html) = t.page(&cookie, &format!("/acme/app/-/jobs/{}", apply_job.id)).await;
    assert!(html.contains(&format!("This job waits for `plan` (job #{}) to finish", second_job.id)), "{html}");
    let second = t.take(&runner).await.expect("the new plan");
    assert_eq!((second.name.as_str(), second.id), ("plan", second_job.id));
    // Still running: `apply` waits.
    assert!(t.take(&runner).await.is_none());
    let latest = gz(b"second");
    assert_eq!(put(&t, second.id, &second.token, latest.clone()).await.0, 201);
    t.finish(&second, "success").await;
    let apply = t.take(&runner).await.expect("apply, once the new plan is done");
    assert_eq!(apply.name, "apply");
    assert_eq!((apply.dependencies[0].job_id, &apply.dependencies[0].sha256), (second.id, &sha(&latest)));
    t.finish(&apply, "success").await;

    // A newer run canceled before it kept anything: the earlier plans are not used.
    t.api_post(&pat, &format!("/repos/acme/app/jobs/{}/retry", second.id), json!({})).await;
    let third = t.take(&runner).await.expect("the third plan");
    assert_eq!(third.name, "plan");
    t.finish(&third, "canceled").await;
    let (s, v) = t.api_post(&pat, &format!("/repos/acme/app/jobs/{}/retry", apply.id), json!({})).await;
    assert_eq!(s, 200, "{v}");
    assert!(t.take(&runner).await.is_none());
    let retried = t.job(&p, "apply").await;
    assert_eq!(retried.status, "failed");
    assert_eq!(retried.failure_reason.as_deref(), Some("missing_dependency_failure"));
    let text = log(&t, retried.id).await;
    assert!(
        text.contains(&format!("the latest run of `plan` (job #{}) ended canceled without artifacts", third.id)),
        "{text}"
    );
    t.cleanup().await;
}

/// The part files of uploads under way, in the server's temporary directory.
fn parts(t: &TestApp) -> usize {
    let tmp = super::root(&t.state.cfg.data_dir).join("tmp");
    std::fs::read_dir(tmp).map(|d| d.count()).unwrap_or(0)
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..100 {
        if done() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

/// One upload per job at a time; an upload whose client goes away leaves no file behind;
/// a maintainer's delete is not undone by the job uploading again.
#[tokio::test]
async fn uploads_take_turns_and_deletes_hold() {
    use tokio::io::AsyncWriteExt as _;
    let Some(t) = testdb::app().await else { return };
    let admin = t.user("admin@example.com", true).await;
    let pat = t.token(&admin).await;
    let repo = t.repo(&admin, "app", PLAN).await;
    let runner = t.runner(&admin).await;
    let p = t.pipeline(&repo, "push", Some(&admin)).await;
    let plan = take_named(&t, &runner, "plan").await;

    // A slow upload: the headers and part of the body, then nothing.
    let addr = t.url.trim_start_matches("http://").to_string();
    let mut slow = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let head = format!(
        "PUT /api/v1/runner/jobs/{}/artifacts HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {}\r\n\
         Content-Type: application/gzip\r\nContent-Length: 100000\r\n\r\n",
        plan.id, plan.token
    );
    slow.write_all(head.as_bytes()).await.unwrap();
    slow.write_all(&gz(b"partial")).await.unwrap();
    until("the slow upload to start", || parts(&t) == 1).await;
    let (s, v) = put(&t, plan.id, &plan.token, gz(b"plan")).await;
    assert_eq!((s, v["message"].as_str().unwrap()), (409, "an upload of this job's artifacts is already under way"));
    // The client goes away: its part file goes, and the job may upload again.
    drop(slow);
    until("the part file to be removed", || parts(&t) == 0).await;
    assert!(stored(&t).is_empty());
    assert_eq!(put(&t, plan.id, &plan.token, gz(b"plan")).await.0, 201);
    assert_eq!(stored(&t).len(), 1);

    // A maintainer deletes the plan while the job still runs: uploading again is refused.
    assert_eq!(t.api_delete(&pat, &format!("/repos/acme/app/jobs/{}/artifacts", plan.id)).await, 204);
    assert!(stored(&t).is_empty());
    let (s, v) = put(&t, plan.id, &plan.token, gz(b"plan again")).await;
    assert_eq!(s, 410, "{v}");
    assert!(v["message"].as_str().unwrap().contains("a maintainer deleted this job's artifacts"), "{v}");
    assert!(stored(&t).is_empty());
    assert_eq!(parts(&t), 0);
    t.finish(&plan, "success").await;

    // `apply` does not run without it.
    let notify = take_named(&t, &runner, "notify").await;
    t.finish(&notify, "success").await;
    let apply_job = t.job(&p, "apply").await;
    t.api_post(&pat, &format!("/repos/acme/app/jobs/{}/play", apply_job.id), json!({})).await;
    assert!(t.take(&runner).await.is_none());
    assert_eq!(t.job(&p, "apply").await.failure_reason.as_deref(), Some("missing_dependency_failure"));
    t.cleanup().await;
}
