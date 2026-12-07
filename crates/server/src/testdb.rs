//! Tests against a real Postgres: each test gets a database of its own (migrated), a data
//! directory, and the whole server on a local port, so calls go through the same routes,
//! extractors and access checks as in production.
//!
//! Set `RUST_AFARIANO_TEST_DATABASE_URL` to a Postgres URL whose user may create databases:
//!
//! ```sh
//! docker run -d --name ra-test-pg -e POSTGRES_PASSWORD=test -p 127.0.0.1:55432:5432 postgres:17-alpine
//! RUST_AFARIANO_TEST_DATABASE_URL=postgres://postgres:test@127.0.0.1:55432/postgres cargo test -p rust-afariano
//! ```
//!
//! Without it these tests print a note and pass, so `cargo test` works without a database.

use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use rand::Rng;
use rust_afariano_proto as proto;
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use crate::app::AppState;
use crate::config::Config;
use crate::models::{JOB_COLS, Job, PIPELINE_COLS, Pipeline, RUNNER_COLS, Repo, Runner, User};
use crate::pipelines::{self, Created, NewPipeline};
use crate::util::hash_token;

pub const ENV: &str = "RUST_AFARIANO_TEST_DATABASE_URL";

pub struct TestApp {
    pub state: Arc<AppState>,
    /// The server's base URL (also its public URL).
    pub url: String,
    pub http: reqwest::Client,
    server_opts: PgConnectOptions,
    db_name: String,
    dir: PathBuf,
}

/// A fresh database and server, or `None` (after a note) when no test database is configured.
pub async fn app() -> Option<TestApp> {
    app_with(&[]).await
}

/// [`app`] with more server options (`["--artifacts-max-size-mb", "1"]`).
pub async fn app_with(extra: &[&str]) -> Option<TestApp> {
    let Ok(base) = std::env::var(ENV) else {
        eprintln!("skipped: set {ENV} to run the database tests (see src/testdb.rs)");
        return None;
    };
    let server_opts: PgConnectOptions = base.parse().expect("RUST_AFARIANO_TEST_DATABASE_URL");
    let mut id = [0u8; 8];
    rand::rng().fill_bytes(&mut id);
    let db_name = format!("ra_test_{}", id.iter().map(|b| format!("{b:02x}")).collect::<String>());
    let admin = PgPool::connect_with(server_opts.clone()).await.expect("connecting to the test database server");
    sqlx::query(sql!("CREATE DATABASE {db_name}")).execute(&admin).await.expect("CREATE DATABASE");
    admin.close().await;
    let db = PgPoolOptions::new()
        .max_connections(5)
        .connect_with(server_opts.clone().database(&db_name))
        .await
        .expect("connecting to the test database");
    sqlx::migrate!("./migrations").run(&db).await.expect("migrations");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let dir = std::env::temp_dir().join(&db_name);
    let mut args = vec![
        "rust-afariano",
        "--database-url",
        "postgres://unused",
        "--public-url",
        &url,
        "--data-dir",
        dir.to_str().expect("utf-8 temp dir"),
        "--ssh-addr",
        "",
    ];
    args.extend_from_slice(extra);
    let cfg = Config::parse_from(args).validate().expect("config");
    let state = Arc::new(AppState::new(cfg, db).expect("state"));
    let router = crate::web::router(state.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.expect("serve") });
    let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().expect("http");
    Some(TestApp { state, url, http, server_opts, db_name, dir })
}

impl TestApp {
    /// Drops the database and the data directory (left behind when a test fails).
    pub async fn cleanup(self) {
        self.state.db.close().await;
        if let Ok(admin) = PgPool::connect_with(self.server_opts.clone()).await {
            let _ = sqlx::query(sql!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.db_name)).execute(&admin).await;
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    pub async fn user(&self, email: &str, admin: bool) -> User {
        let id = crate::accounts::create_user(&self.state.db, email, "", None, admin).await.expect("user");
        User { id, email: email.into(), name: String::new(), is_admin: admin }
    }

    /// A personal access token of `user`.
    pub async fn token(&self, user: &User) -> String {
        crate::ops::create_token(&self.state, user.id, "test", None).await.expect("token").expect("valid token")
    }

    /// A session cookie (`name=value`) signing `user` in to the web UI.
    pub async fn cookie(&self, user: &User) -> String {
        let token = crate::util::new_token("");
        sqlx::query(
            "INSERT INTO sessions (token_hash, user_id, expires_at) VALUES ($1, $2, now() + interval '1 hour')",
        )
        .bind(hash_token(&token))
        .bind(user.id)
        .execute(&self.state.db)
        .await
        .expect("session");
        format!("{}={token}", crate::auth::SESSION_COOKIE)
    }

    /// A repository created by `owner`, with `yaml` as `.gitlab-ci.yml` on `main`.
    pub async fn repo(&self, owner: &User, name: &str, yaml: &str) -> Repo {
        let id = crate::ops::create_repo(&self.state, owner, "acme", name, "", "main")
            .await
            .expect("create repo")
            .expect("valid repo");
        self.commit(id, "main", yaml);
        self.state.repo_by_id(id).await.expect("repo")
    }

    /// Commits `yaml` as `.gitlab-ci.yml` on `branch` of repository `repo_id`; its sha.
    pub fn commit(&self, repo_id: i64, branch: &str, yaml: &str) -> String {
        let git_dir = crate::git::repo_dir(&self.state.cfg.data_dir, repo_id);
        let git = |args: &[&str], input: Option<&str>| -> String {
            use std::io::Write as _;
            let mut child = std::process::Command::new("git")
                .arg("--git-dir")
                .arg(&git_dir)
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("HOME", &self.dir)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("git");
            child.stdin.take().expect("stdin").write_all(input.unwrap_or("").as_bytes()).expect("git stdin");
            let out = child.wait_with_output().expect("git");
            assert!(out.status.success(), "git {args:?} failed");
            String::from_utf8(out.stdout).expect("utf-8").trim().to_string()
        };
        let blob = git(&["hash-object", "-w", "--stdin"], Some(yaml));
        let tree = git(&["mktree"], Some(&format!("100644 blob {blob}\t.gitlab-ci.yml\n")));
        let commit = git(&["commit-tree", &tree, "-m", "Add .gitlab-ci.yml"], None);
        git(&["update-ref", &format!("refs/heads/{branch}"), &commit], None);
        commit
    }

    /// Starts a pipeline on `main` as the push, *Run pipeline* or API call of `user` would.
    pub async fn pipeline(&self, repo: &Repo, source: &'static str, user: Option<&User>) -> Pipeline {
        let sha = self.state.git(repo.id).resolve("refs/heads/main").await.expect("resolve").expect("main");
        let np = NewPipeline {
            repo,
            ref_name: "main".into(),
            is_tag: false,
            sha,
            before_sha: crate::git::ZERO_SHA.into(),
            source,
            user,
            variables: Vec::new(),
            parent_job_id: None,
        };
        let Created::Pipeline(iid) = pipelines::create(&self.state, np).await.expect("create pipeline") else {
            panic!("no pipeline created");
        };
        self.pipeline_by_iid(repo, iid).await
    }

    pub async fn pipeline_by_iid(&self, repo: &Repo, iid: i32) -> Pipeline {
        sqlx::query_as(sql!("SELECT {PIPELINE_COLS} FROM pipelines WHERE repo_id = $1 AND iid = $2"))
            .bind(repo.id)
            .bind(iid)
            .fetch_one(&self.state.db)
            .await
            .expect("pipeline")
    }

    /// The pipeline's current job called `name` (the latest retry).
    pub async fn job(&self, pipeline: &Pipeline, name: &str) -> Job {
        sqlx::query_as(sql!("SELECT {JOB_COLS} FROM jobs WHERE pipeline_id = $1 AND name = $2 AND NOT retried"))
            .bind(pipeline.id)
            .bind(name)
            .fetch_one(&self.state.db)
            .await
            .expect("job")
    }

    pub async fn runner(&self, admin: &User) -> Runner {
        self.runner_with_token(admin).await.0
    }

    /// A runner and its token (for the runner API).
    pub async fn runner_with_token(&self, admin: &User) -> (Runner, String) {
        let (id, token) = crate::ops::create_runner(&self.state, admin, "test", Vec::new(), true)
            .await
            .expect("runner")
            .expect("valid runner");
        let runner = sqlx::query_as(sql!("SELECT {RUNNER_COLS} FROM runners WHERE id = $1"))
            .bind(id)
            .fetch_one(&self.state.db)
            .await
            .expect("runner row");
        (runner, token)
    }

    /// What the runner (of this version, with artifacts) gets when it asks for work now.
    pub async fn take(&self, runner: &Runner) -> Option<proto::JobSpec> {
        self.take_as(runner, &[proto::FEATURE_ARTIFACTS]).await
    }

    /// What a runner that declares `features` gets (`&[]`: one from before artifacts).
    pub async fn take_as(&self, runner: &Runner, features: &[&str]) -> Option<proto::JobSpec> {
        let features: Vec<String> = features.iter().map(|f| f.to_string()).collect();
        pipelines::assign(&self.state, runner, &features).await.expect("assign")
    }

    /// The runner reports the job done.
    pub async fn finish(&self, spec: &proto::JobSpec, status: &str) {
        pipelines::finish(&self.state, spec.id, status, Some(i32::from(status != "success")), None)
            .await
            .expect("finish");
    }

    /// `POST {path}` on the JSON API with `token`; the status and the JSON answer.
    pub async fn api_post(&self, token: &str, path: &str, body: serde_json::Value) -> (u16, serde_json::Value) {
        let resp = self.http.post(format!("{}/api/v1{path}", self.url)).bearer_auth(token).json(&body).send().await;
        answer(resp.expect("request")).await
    }

    pub async fn api_put(&self, token: &str, path: &str, body: serde_json::Value) -> (u16, serde_json::Value) {
        let resp = self.http.put(format!("{}/api/v1{path}", self.url)).bearer_auth(token).json(&body).send().await;
        answer(resp.expect("request")).await
    }

    pub async fn api_patch(&self, token: &str, path: &str, body: serde_json::Value) -> (u16, serde_json::Value) {
        let resp = self.http.patch(format!("{}/api/v1{path}", self.url)).bearer_auth(token).json(&body).send().await;
        answer(resp.expect("request")).await
    }

    pub async fn api_get(&self, token: &str, path: &str) -> (u16, serde_json::Value) {
        let resp = self.http.get(format!("{}/api/v1{path}", self.url)).bearer_auth(token).send().await;
        answer(resp.expect("request")).await
    }

    pub async fn api_delete(&self, token: &str, path: &str) -> u16 {
        let resp = self.http.delete(format!("{}/api/v1{path}", self.url)).bearer_auth(token).send().await;
        resp.expect("request").status().as_u16()
    }

    /// A page of the web UI as `cookie`'s user: status and HTML.
    pub async fn page(&self, cookie: &str, path: &str) -> (u16, String) {
        let resp = self.http.get(format!("{}{path}", self.url)).header("cookie", cookie).send().await.expect("page");
        (resp.status().as_u16(), resp.text().await.expect("body"))
    }

    /// A form posted from our own pages as `cookie`'s user: status and body.
    pub async fn form(&self, cookie: &str, path: &str, fields: &[(&str, &str)]) -> (u16, String) {
        let body: Vec<String> = fields
            .iter()
            .map(|(k, v)| format!("{}={}", crate::auth::urlencode(k), crate::auth::urlencode(v)))
            .collect();
        let resp = self
            .http
            .post(format!("{}{path}", self.url))
            .header("cookie", cookie)
            .header("origin", &self.url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body.join("&"))
            .send()
            .await
            .expect("form");
        (resp.status().as_u16(), resp.text().await.expect("body"))
    }
}

async fn answer(resp: reqwest::Response) -> (u16, serde_json::Value) {
    let status = resp.status().as_u16();
    let text = resp.text().await.expect("body");
    (status, serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text)))
}
