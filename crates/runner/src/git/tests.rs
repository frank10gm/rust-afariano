//! Checkouts against a real `git` and a local origin: what one job leaves in its project
//! directory must not decide what the next one runs.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rust_afariano_proto::{GitSpec, JobSpec};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::joblog::{JobLog, Masker};

/// Git as a test (or a job's script) runs it, without the developer's configuration.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("git");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A bare origin with a work tree to commit from, and a builds directory.
struct World {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    url: String,
    work: PathBuf,
}

impl World {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let bare = root.join("origin.git");
        let work = root.join("work");
        git(&root, &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()]);
        git(&root, &["init", "-q", "-b", "main", work.to_str().unwrap()]);
        let url = format!("file://{}", bare.display());
        git(&work, &["remote", "add", "origin", &url]);
        Self { _tmp: tmp, root, url, work }
    }

    /// Commits `files` on `branch` (created from the current one) and pushes; the sha.
    fn commit(&self, branch: &str, files: &[(&str, &str)]) -> String {
        if git(&self.work, &["branch", "--show-current"]) != branch {
            git(&self.work, &["checkout", "-q", "-B", branch]);
        }
        for (name, content) in files {
            let path = self.work.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        git(&self.work, &["add", "-A"]);
        git(&self.work, &["commit", "-q", "-m", &format!("{files:?}")]);
        git(&self.work, &["push", "-q", "-f", "origin", branch]);
        git(&self.work, &["rev-parse", "HEAD"])
    }

    fn project(&self) -> PathBuf {
        self.root.join("builds/0/acme/app")
    }

    fn record(&self) -> PathBuf {
        record_path(&self.root.join("builds"), 0, "acme/app")
    }

    fn spec(&self, sha: &str, branch: &str, protected: Option<bool>) -> JobSpec {
        JobSpec {
            id: 1,
            token: "rfj_test".into(),
            name: "job".into(),
            stage: "test".into(),
            pipeline_id: 1,
            project_path: "acme/app".into(),
            git: GitSpec {
                url: self.url.clone(),
                sha: sha.into(),
                ref_name: branch.into(),
                ref_is_tag: false,
                depth: 20,
                strategy: "fetch".into(),
                ref_protected: protected,
                project_id: protected.map(|_| 1),
            },
            image: None,
            services: Vec::new(),
            before_script: Vec::new(),
            script: Vec::new(),
            after_script: Vec::new(),
            variables: Vec::new(),
            timeout_secs: 60,
            dependencies: Vec::new(),
            artifacts: None,
        }
    }

    /// The runner checks `spec` out in the slot's project directory; the job log.
    async fn checkout(&self, spec: &JobSpec) -> String {
        self.checkout_with(spec, &[]).await
    }

    async fn checkout_with(&self, spec: &JobSpec, env: &[(String, String)]) -> String {
        let tmp = self.root.join("builds/tmp/0-job-1");
        std::fs::create_dir_all(&tmp).unwrap();
        let log = JobLog::new(Masker::default());
        let stopper = Stopper::new(CancellationToken::new(), Duration::from_secs(60));
        let record = self.record();
        match checkout(spec, &self.project(), &tmp, env, &log, &stopper, Some(&record)).await {
            Ok(Checkout::Done) => log.text(),
            Ok(Checkout::Stopped(s)) => panic!("stopped: {s:?}\n{}", log.text()),
            Err(e) => panic!("{e:#}\n{}", log.text()),
        }
    }

    fn file(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.project().join(name)).ok()
    }
}

/// The checkout was reused as it should be: without falling back to a fresh fetch (which
/// would hide what was left behind).
fn assert_reused(log: &str) {
    assert!(log.contains("Reusing the Git checkout of acme/app"), "{log}");
    assert!(!log.contains("fetching everything again") && !log.contains("Initialized an empty"), "{log}");
}

/// What a job's script does to the checkout it runs in (as root in a docker job).
fn job_runs(w: &World, script: &[&[&str]]) {
    for args in script {
        git(&w.project(), args);
    }
}

/// The reviewer's case: a job edits a tracked file and hides the edit from git with
/// `skip-worktree`; `checkout -f` and `clean -ffdx` left it there for the next job.
#[tokio::test]
async fn a_hidden_edit_does_not_reach_the_next_job() {
    let w = World::new();
    let sha = w.commit("main", &[("deploy.sh", "echo original\n")]);
    w.checkout(&w.spec(&sha, "main", Some(false))).await;
    std::fs::write(w.project().join("deploy.sh"), "echo POISON\n").unwrap();
    job_runs(&w, &[&["update-index", "--skip-worktree", "deploy.sh"]]);
    job_runs(&w, &[&["update-index", "--assume-unchanged", "deploy.sh"]]);

    // The next job of the same project and protection reuses the directory, not the index.
    let log = w.checkout(&w.spec(&sha, "main", Some(false))).await;
    assert_reused(&log);
    assert_eq!(w.file("deploy.sh").as_deref(), Some("echo original\n"));
    assert_eq!(git(&w.project(), &["status", "--porcelain"]), "", "clean, no hidden change");
}

/// Objects a job plants under the name of a commit not fetched yet (it can read the
/// repository with its job token) make git believe it has it: they are dropped.
#[tokio::test]
async fn planted_objects_do_not_reach_the_next_job() {
    let w = World::new();
    let first = w.commit("main", &[("deploy.sh", "echo one\n")]);
    w.checkout(&w.spec(&first, "main", Some(true))).await;
    let next = w.commit("main", &[("deploy.sh", "echo two\n")]);

    // The job writes the next commit and its tree as they are, and a blob under the real
    // blob's name holding something else.
    let objects = w.project().join(".git/objects");
    let origin = w.root.join("origin.git");
    let tree = git(&origin, &["rev-parse", &format!("{next}^{{tree}}")]);
    let blob = git(&origin, &["rev-parse", &format!("{next}:deploy.sh")]);
    for (oid, kind) in [(next.as_str(), "commit"), (tree.as_str(), "tree")] {
        let raw = std::process::Command::new("git")
            .arg("-C")
            .arg(&origin)
            .args(["cat-file", kind, oid])
            .output()
            .unwrap()
            .stdout;
        plant(&objects, oid, kind, &raw);
    }
    plant(&objects, &blob, "blob", b"echo FORGED\n");
    assert!(git(&w.project(), &["cat-file", "-p", &format!("{next}:deploy.sh")]).contains("FORGED"));

    let log = w.checkout(&w.spec(&next, "main", Some(true))).await;
    assert_reused(&log);
    assert_eq!(w.file("deploy.sh").as_deref(), Some("echo two\n"));
}

/// A loose object named `oid` holding `kind` `data` (git does not check that they match).
fn plant(objects: &Path, oid: &str, kind: &str, data: &[u8]) {
    use std::io::Write as _;
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    z.write_all(format!("{kind} {}\0", data.len()).as_bytes()).unwrap();
    z.write_all(data).unwrap();
    let dir = objects.join(&oid[..2]);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(&oid[2..]);
    let _ = std::fs::remove_file(&path);
    std::fs::write(path, z.finish().unwrap()).unwrap();
}

/// A pack the runner fetched and a job changed afterwards is not kept: everything is
/// fetched again.
#[tokio::test]
async fn changed_packs_are_fetched_again() {
    let w = World::new();
    let sha = w.commit("main", &[("deploy.sh", "echo original\n")]);
    w.checkout(&w.spec(&sha, "main", Some(true))).await;
    let pack_dir = w.project().join(".git/objects/pack");
    let pack = std::fs::read_dir(&pack_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "pack"))
        .expect("the fetch kept a pack");
    let mut bytes = std::fs::read(&pack).unwrap();
    let at = bytes.len() / 2;
    bytes[at] ^= 0xff;
    // Read-only, which a job running as root ignores.
    std::fs::remove_file(&pack).unwrap();
    std::fs::write(&pack, bytes).unwrap();

    let log = w.checkout(&w.spec(&sha, "main", Some(true))).await;
    assert!(log.contains("A job changed the Git data the runner fetched"), "{log}");
    assert!(log.contains("Initialized an empty Git checkout"), "{log}");
    assert_eq!(w.file("deploy.sh").as_deref(), Some("echo original\n"));
}

/// A FIFO in place of a pack would block the runner reading it, a huge sparse file keep it
/// hashing for hours: neither is read, the checkout is fetched again.
#[tokio::test]
async fn packs_that_are_no_longer_files_of_their_length_are_not_read() {
    let w = World::new();
    let sha = w.commit("main", &[("deploy.sh", "echo original\n")]);
    for plant in ["fifo", "longer"] {
        w.checkout(&w.spec(&sha, "main", Some(true))).await;
        let pack = std::fs::read_dir(w.project().join(".git/objects/pack"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "pack"))
            .expect("the fetch kept a pack");
        if plant == "fifo" {
            std::fs::remove_file(&pack).unwrap();
            let c = std::ffi::CString::new(pack.to_str().unwrap()).unwrap();
            // SAFETY: a NUL-terminated path.
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);
        } else {
            let len = std::fs::metadata(&pack).unwrap().len();
            let f = std::fs::OpenOptions::new().write(true).open(&pack);
            let f = f.unwrap_or_else(|_| {
                let bytes = std::fs::read(&pack).unwrap();
                std::fs::remove_file(&pack).unwrap();
                std::fs::write(&pack, bytes).unwrap();
                std::fs::OpenOptions::new().write(true).open(&pack).unwrap()
            });
            f.set_len(len + (1 << 40)).unwrap();
        }
        let log = tokio::time::timeout(Duration::from_secs(30), w.checkout(&w.spec(&sha, "main", Some(true))))
            .await
            .unwrap_or_else(|_| panic!("{plant}: the checkout never finished"));
        assert!(log.contains("A job changed the Git data the runner fetched"), "{plant}: {log}");
        assert_eq!(w.file("deploy.sh").as_deref(), Some("echo original\n"));
    }
}

/// `git clean` does not look inside a submodule's directory: what a job leaves there goes
/// anyway, and the next job sees only what the commit has.
#[tokio::test]
async fn files_left_in_submodule_directories_do_not_reach_the_next_job() {
    let w = World::new();
    let first = w.commit("main", &[("deploy.sh", "echo original\n")]);
    git(&w.work, &["update-index", "--add", "--cacheinfo", &format!("160000,{first},vendor/lib")]);
    git(&w.work, &["commit", "-q", "-m", "submodule"]);
    git(&w.work, &["push", "-q", "origin", "main"]);
    let sha = git(&w.work, &["rev-parse", "HEAD"]);
    w.checkout(&w.spec(&sha, "main", Some(false))).await;
    assert!(w.project().join("vendor/lib").is_dir(), "git makes the submodule's directory");
    std::fs::write(w.project().join("vendor/lib/evil.sh"), "echo planted\n").unwrap();

    let log = w.checkout(&w.spec(&sha, "main", Some(false))).await;
    assert_reused(&log);
    assert!(w.file("vendor/lib/evil.sh").is_none(), "{log}");
    assert_eq!(w.file("deploy.sh").as_deref(), Some("echo original\n"));
}

/// `exec-local --dir`: the caller's own directory, used as it is with `GIT_STRATEGY: none`
/// and never checked out into (that would replace its `.git`).
#[tokio::test]
async fn a_directory_of_yours_is_only_used_with_git_strategy_none() {
    let w = World::new();
    let sha = w.commit("main", &[("deploy.sh", "echo original\n")]);
    std::fs::write(w.work.join("draft"), "unsaved work").unwrap();
    let tmp = w.root.join("builds/tmp/0-job-1");
    std::fs::create_dir_all(&tmp).unwrap();
    let stopper = Stopper::new(CancellationToken::new(), Duration::from_secs(60));
    let mut spec = w.spec(&sha, "main", Some(false));
    let log = JobLog::new(Masker::default());
    let refused = checkout(&spec, &w.work, &tmp, &[], &log, &stopper, None).await;
    let e = refused.err().expect("refused");
    assert!(format!("{e:#}").contains("only with GIT_STRATEGY none"), "{e:#}");
    assert_eq!(git(&w.work, &["rev-parse", "HEAD"]), sha, "its .git untouched");

    spec.git.strategy = "none".into();
    assert!(matches!(checkout(&spec, &w.work, &tmp, &[], &log, &stopper, None).await, Ok(Checkout::Done)));
    assert_eq!(std::fs::read_to_string(w.work.join("draft")).unwrap(), "unsaved work");
}

/// What git would run or trust (hooks, config, `info/`, alternates, replace refs, a
/// `.git` that is a link) is made again, not reused.
#[tokio::test]
async fn reused_checkouts_keep_only_the_runners_packs() {
    let w = World::new();
    let sha = w.commit("main", &[("deploy.sh", "echo original\n")]);
    w.checkout(&w.spec(&sha, "main", Some(false))).await;
    let packs = |w: &World| -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(w.project().join(".git/objects/pack"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    };
    let fetched = packs(&w);
    let dot_git = w.project().join(".git");
    std::fs::create_dir_all(dot_git.join("hooks")).unwrap();
    std::fs::write(dot_git.join("hooks/post-checkout"), "#!/bin/sh\ntouch /tmp/pwned\n").unwrap();
    std::fs::write(dot_git.join("config"), "[core]\n\tfsmonitor = /tmp/evil\n[include]\n\tpath = /x\n").unwrap();
    std::fs::write(dot_git.join("commondir"), "/elsewhere").unwrap();
    std::fs::create_dir_all(dot_git.join("info")).unwrap();
    std::fs::write(dot_git.join("info/attributes"), "* eol=crlf\n").unwrap();
    std::fs::write(dot_git.join("objects/info/alternates"), w.root.join("elsewhere").display().to_string()).unwrap();
    std::fs::create_dir_all(dot_git.join("refs/replace")).unwrap();
    std::fs::write(dot_git.join("refs/replace").join(&sha), format!("{sha}\n")).unwrap();
    std::fs::write(dot_git.join("objects/pack/pack-extra.keep"), "").unwrap();

    let log = w.checkout(&w.spec(&sha, "main", Some(false))).await;
    assert_reused(&log);
    for gone in ["hooks/post-checkout", "commondir", "info/attributes", "objects/info/alternates", "refs/replace"] {
        assert!(!dot_git.join(gone).exists(), "{gone}");
    }
    let config = std::fs::read_to_string(dot_git.join("config")).unwrap();
    assert!(!config.contains("fsmonitor") && !config.contains("include"), "{config}");
    assert_eq!(packs(&w), fetched, "the runner's own pack is kept, nothing else");
    assert_eq!(git(&w.project(), &["rev-parse", "refs/remotes/origin/main"]), sha);

    // A `.git` that is a link is dropped, never followed.
    std::fs::remove_dir_all(&dot_git).unwrap();
    let outside = w.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("keep"), "keep").unwrap();
    std::os::unix::fs::symlink(&outside, &dot_git).unwrap();
    let log = w.checkout(&w.spec(&sha, "main", Some(false))).await;
    assert!(log.contains("Initialized an empty Git checkout"), "{log}");
    assert!(std::fs::symlink_metadata(&dot_git).unwrap().is_dir());
    assert_eq!(std::fs::read_to_string(outside.join("keep")).unwrap(), "keep");
}

/// A job of a ref with other protection, or of another project, gets an empty directory;
/// the record that decides it lives outside the checkout, and a job variable cannot change
/// the protection the runner sees.
#[tokio::test]
async fn protection_changes_start_from_an_empty_directory() {
    let w = World::new();
    let sha = w.commit("main", &[("deploy.sh", "echo original\n")]);
    w.checkout(&w.spec(&sha, "main", Some(false))).await;
    assert!(w.record().exists() && !w.record().starts_with(w.project()));
    std::fs::write(w.project().join("leftover"), "from an unprotected branch").unwrap();
    std::fs::write(w.project().join(".git/planted"), "x").unwrap();

    // Same protection, GIT_STRATEGY none: GitLab's semantics, the directory as it is.
    let mut none = w.spec(&sha, "main", Some(false));
    none.git.strategy = "none".into();
    w.checkout(&none).await;
    assert_eq!(w.file("leftover").as_deref(), Some("from an unprotected branch"));

    // Protected: nothing of it, with GIT_STRATEGY none too.
    none.git.ref_protected = Some(true);
    let log = w.checkout(&none).await;
    assert!(
        log.contains("Starting from an empty project directory: the job that used it last ran on an unprotected"),
        "{log}"
    );
    assert!(w.file("leftover").is_none() && !w.project().join(".git").exists());
    // And back: a protected job's leftovers never reach an unprotected one.
    std::fs::write(w.project().join("plan.out"), "secret plan").unwrap();
    let log = w.checkout(&w.spec(&sha, "main", Some(false))).await;
    assert!(log.contains("ran on a protected branch or tag"), "{log}");
    assert!(w.file("plan.out").is_none());

    // Another project with the same path (deleted and made again), or a server that does
    // not say: empty too.
    std::fs::write(w.project().join("leftover"), "x").unwrap();
    let mut other = w.spec(&sha, "main", Some(false));
    other.git.project_id = Some(2);
    other.git.strategy = "none".into();
    let log = w.checkout(&other).await;
    assert!(log.contains("another project used it last") && w.file("leftover").is_none(), "{log}");
    std::fs::write(w.project().join("leftover"), "x").unwrap();
    let log = w.checkout(&w.spec(&sha, "main", None)).await;
    assert!(log.contains("the server does not say which repository this is and whether `main` is protected"), "{log}");
    assert!(w.file("leftover").is_none());
    assert!(!w.record().exists(), "no record without the server's word: never reused");

    // No record (a crash, or a runner before this one): empty.
    w.checkout(&w.spec(&sha, "main", Some(false))).await;
    std::fs::remove_file(w.record()).unwrap();
    std::fs::write(w.project().join("leftover"), "x").unwrap();
    let log = w.checkout(&w.spec(&sha, "main", Some(false))).await;
    assert!(log.contains("the runner has no record of the job that used it last"), "{log}");
    assert!(w.file("leftover").is_none());
}

/// The record is gone while a checkout runs: one that fails half-way is not reused.
#[tokio::test]
async fn a_failed_checkout_leaves_no_record() {
    let w = World::new();
    let sha = w.commit("main", &[("a", "1\n")]);
    w.checkout(&w.spec(&sha, "main", Some(true))).await;
    assert!(w.record().exists());
    let mut bad = w.spec(&sha, "main", Some(true));
    bad.git.url = format!("file://{}", w.root.join("missing.git").display());
    let tmp = w.root.join("builds/tmp/0-job-1");
    let log = JobLog::new(Masker::default());
    let stopper = Stopper::new(CancellationToken::new(), Duration::from_secs(60));
    let record = w.record();
    let res = checkout(&bad, &w.project(), &tmp, &[], &log, &stopper, Some(&record)).await;
    assert!(res.is_err());
    assert!(!w.record().exists());
}

/// `GIT_STRATEGY: clone` starts from an empty directory every time.
#[tokio::test]
async fn clone_strategy_starts_afresh() {
    let w = World::new();
    let sha = w.commit("main", &[("deploy.sh", "echo original\n")]);
    w.checkout(&w.spec(&sha, "main", Some(true))).await;
    std::fs::write(w.project().join(".git/planted"), "x").unwrap();
    std::fs::write(w.project().join("leftover"), "x").unwrap();
    let mut clone = w.spec(&sha, "main", Some(true));
    clone.git.strategy = "clone".into();
    let log = w.checkout(&clone).await;
    assert!(log.contains("Starting from an empty project directory (GIT_STRATEGY=clone)"), "{log}");
    assert!(log.contains("Initialized an empty Git checkout"), "{log}");
    assert!(!w.project().join(".git/planted").exists() && w.file("leftover").is_none());
    assert_eq!(w.file("deploy.sh").as_deref(), Some("echo original\n"));
    assert!(w.record().exists(), "the next fetch may reuse it");
}

/// `GIT_DEPTH`: shallow to that depth, `0` for the whole history (also over a shallow
/// checkout); a reused checkout fetches only what is new.
#[tokio::test]
async fn git_depth_limits_history() {
    let w = World::new();
    let mut sha = String::new();
    for i in 0..5 {
        sha = w.commit("main", &[("n", &format!("{i}\n"))]);
    }
    let mut spec = w.spec(&sha, "main", Some(false));
    spec.git.depth = 2;
    let log = w.checkout(&spec).await;
    assert!(log.contains("Fetching changes with git depth set to 2"), "{log}");
    assert_eq!(git(&w.project(), &["rev-list", "--count", "HEAD"]), "2");
    assert!(w.project().join(".git/shallow").exists());

    // Reused: the shallow list comes back with the packs, and history stays consistent.
    let log = w.checkout(&spec).await;
    assert_reused(&log);
    assert_eq!(git(&w.project(), &["rev-list", "--count", "HEAD"]), "2");

    spec.git.depth = 0;
    let log = w.checkout(&spec).await;
    assert_reused(&log);
    assert!(log.contains("Fetching changes..."), "{log}");
    assert_eq!(git(&w.project(), &["rev-list", "--count", "HEAD"]), "5");
    assert!(!w.project().join(".git/shallow").exists());

    // A new commit on a reused full checkout: incremental, and still complete.
    let newer = w.commit("main", &[("n", "5\n")]);
    let packs_before = std::fs::read_dir(w.project().join(".git/objects/pack")).unwrap().count();
    let log = w.checkout(&w.spec(&newer, "main", Some(false))).await;
    assert_reused(&log);
    assert_eq!(git(&w.project(), &["rev-list", "--count", "HEAD"]), "6");
    assert!(std::fs::read_dir(w.project().join(".git/objects/pack")).unwrap().count() > packs_before);
    git(&w.project(), &["fsck", "--no-progress"]);
}

/// Job variables reach the runner's git only from a short list: git runs on the runner's
/// host, where `GIT_CONFIG_*`, `GIT_EXEC_PATH` or `LD_PRELOAD` would run anything.
#[tokio::test]
async fn job_variables_do_not_configure_the_runners_git() {
    let w = World::new();
    let sha = w.commit("main", &[("deploy.sh", "echo original\n"), (".gitattributes", "* filter=evil\n")]);
    let marker = w.root.join("pwned");
    let env: Vec<(String, String)> = [
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "filter.evil.smudge"),
        ("GIT_CONFIG_VALUE_0", &format!("touch {} && cat", marker.display())),
        ("GIT_CONFIG_PARAMETERS", &format!("'filter.evil.smudge'='touch {} && cat'", marker.display())),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    w.checkout_with(&w.spec(&sha, "main", Some(false)), &env).await;
    assert_eq!(w.file("deploy.sh").as_deref(), Some("echo original\n"));
    assert!(!marker.exists(), "a job variable configured the runner's git");
}

#[test]
fn git_never_runs_hooks_or_fsmonitor() {
    let tmp = tempfile::tempdir().unwrap();
    let git = Git { dir: tmp.path(), askpass: tmp.path(), token: "t", env: &[] };
    let cmd = git.cmd(&["status"]);
    let args: Vec<String> = cmd.as_std().get_args().map(|a| a.to_string_lossy().into_owned()).collect();
    assert!(args.windows(2).any(|w| w == ["-c", "core.hooksPath=/dev/null"]), "{args:?}");
    assert!(args.windows(2).any(|w| w == ["-c", "core.fsmonitor=false"]), "{args:?}");
}

#[test]
fn records_are_outside_checkouts_and_sane() {
    let builds = Path::new("/b");
    let a = record_path(builds, 0, "acme/app");
    assert!(a.starts_with("/b/checkouts/0/") && a != record_path(builds, 1, "acme/app"));
    assert_ne!(a, record_path(builds, 0, "acme/app2"));
    let oid = "a".repeat(40);
    let sane = Kept {
        packs: [(format!("pack-{oid}.pack"), Pack { len: 1, sha256: "x".into() })].into(),
        refs: [("refs/remotes/origin/main".to_string(), oid.clone())].into(),
        shallow: format!("{oid}\n"),
    };
    assert!(sane.is_sane());
    for broken in [
        Kept { packs: Default::default(), ..sane.clone() },
        Kept { packs: [("../../x.pack".to_string(), Pack { len: 1, sha256: "x".into() })].into(), ..sane.clone() },
        Kept { refs: [("refs/replace/x".to_string(), oid.clone())].into(), ..sane.clone() },
        Kept { refs: [("refs/remotes/origin/a b".to_string(), oid.clone())].into(), ..sane.clone() },
        Kept { shallow: "not an id\n".into(), ..sane.clone() },
    ] {
        assert!(!broken.is_sane(), "{broken:?}");
    }
}
