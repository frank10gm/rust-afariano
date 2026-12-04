//! Repository checkout on the runner host.

use std::path::Path;

use anyhow::{Result, bail};
use rust_afariano_proto::{CI_GIT_USER, JobSpec};
use tokio::process::Command;

use crate::joblog::JobLog;
use crate::proc::{self, Kill, Stop, Stopper};

/// Answers git's username/password prompts from env vars that only the git
/// process sees, so the token is never on disk or in argv.
const ASKPASS: &str = "#!/bin/sh\ncase \"$1\" in\n  Username*) printf '%s\\n' \"$RUST_AFARIANO_GIT_USERNAME\" ;;\n  *) printf '%s\\n' \"$RUST_AFARIANO_GIT_PASSWORD\" ;;\nesac\n";

pub enum Checkout {
    Done,
    Stopped(Stop),
}

struct Git<'a> {
    dir: &'a Path,
    askpass: &'a Path,
    token: &'a str,
    env: &'a [(String, String)],
}

impl Git<'_> {
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new("git");
        // Hooks and fsmonitor would run programs on this host: never from a checkout.
        c.arg("-C")
            .arg(self.dir)
            .args(["-c", "credential.helper="])
            .args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"])
            .arg("-c")
            .arg(format!("safe.directory={}", self.dir.display()))
            .args(args);
        for (k, v) in self.env {
            c.env(k, v);
        }
        c.env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", self.askpass)
            .env("RUST_AFARIANO_GIT_USERNAME", CI_GIT_USER)
            .env("RUST_AFARIANO_GIT_PASSWORD", self.token);
        c
    }

    async fn run(&self, args: &[&str], log: &JobLog, stopper: &Stopper) -> Result<Result<(), Stop>> {
        let exit = proc::run_logged(self.cmd(args), log, stopper, Kill::ProcessGroup).await?;
        if let Some(stop) = exit.stopped {
            return Ok(Err(stop));
        }
        if exit.code != Some(0) {
            bail!("git {} failed (exit {:?})", args.first().unwrap_or(&""), exit.code);
        }
        Ok(Ok(()))
    }

    async fn ok(&self, args: &[&str]) -> bool {
        let mut c = self.cmd(args);
        c.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).stdin(std::process::Stdio::null());
        matches!(c.status().await, Ok(s) if s.success())
    }
}

/// Fetch and check out `spec.git.sha` into `dir`. `env` are the job's plain
/// variables (e.g. `GIT_LFS_SKIP_SMUDGE`).
pub async fn checkout(
    spec: &JobSpec,
    dir: &Path,
    tmp: &Path,
    env: &[(String, String)],
    log: &JobLog,
    stopper: &Stopper,
) -> Result<Checkout> {
    let g = &spec.git;
    let strategy = g.strategy.as_str();
    if strategy == "none" {
        log.line("Skipping Git repository setup (GIT_STRATEGY=none)");
        return Ok(Checkout::Done);
    }
    if !is_hex_sha(&g.sha) {
        bail!("invalid commit sha {:?}", g.sha);
    }
    if strategy == "clone" && dir.exists() {
        std::fs::remove_dir_all(dir)?;
    }
    std::fs::create_dir_all(dir)?;

    let askpass = tmp.join("askpass.sh");
    crate::job::write_file(&askpass, ASKPASS.as_bytes(), 0o700)?;
    let git = Git { dir, askpass: &askpass, token: &spec.token, env };

    // The project path, not the host directory: logs are shared with everyone
    // who can see the repository and should not reveal the runner's file system.
    if reusable(dir)? {
        log.line(&format!("Reusing the Git checkout of {}", spec.project_path));
    } else {
        log.line(&format!("Initialized an empty Git checkout for {}", spec.project_path));
        if let Err(stop) = git.run(&["init", "-q"], log, stopper).await? {
            return Ok(Checkout::Stopped(stop));
        }
    }
    if let Err(stop) = git.run(&["config", "remote.origin.url", &g.url], log, stopper).await? {
        return Ok(Checkout::Stopped(stop));
    }

    let depth = g.depth;
    if depth > 0 {
        log.line(&format!("Fetching changes with git depth set to {depth}..."));
    } else {
        log.line("Fetching changes...");
    }
    let refspec = if g.ref_is_tag {
        format!("+refs/tags/{0}:refs/tags/{0}", g.ref_name)
    } else {
        format!("+refs/heads/{0}:refs/remotes/origin/{0}", g.ref_name)
    };
    let depth_arg = format!("--depth={depth}");
    let mut fetch: Vec<&str> = vec!["fetch", "--prune", "--no-recurse-submodules", "--quiet"];
    if depth > 0 {
        fetch.push(&depth_arg);
    } else if dir.join(".git").join("shallow").exists() {
        fetch.push("--unshallow");
    }
    fetch.push("origin");

    let mut by_ref = fetch.clone();
    by_ref.push(&refspec);
    if let Err(stop) = git.run(&by_ref, log, stopper).await? {
        return Ok(Checkout::Stopped(stop));
    }
    let commit = format!("{}^{{commit}}", g.sha);
    if !git.ok(&["cat-file", "-e", &commit]).await {
        // The ref moved past this commit (or depth is too small): ask for it directly.
        let mut by_sha = fetch.clone();
        by_sha.push(&g.sha);
        if let Err(stop) = git.run(&by_sha, log, stopper).await? {
            return Ok(Checkout::Stopped(stop));
        }
    }

    let short = &g.sha[..8.min(g.sha.len())];
    log.line(&format!("Checking out {short} as detached HEAD (ref is {})...", g.ref_name));
    for args in [&["checkout", "-f", "-q", "--detach", g.sha.as_str()][..], &["clean", "-ffdx", "-q"][..]] {
        if let Err(stop) = git.run(args, log, stopper).await? {
            return Ok(Checkout::Stopped(stop));
        }
    }
    Ok(Checkout::Done)
}

/// The `.git` config the runner writes over a reused checkout's: the remote is set again
/// right after.
const CLEAN_CONFIG: &str = "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n";

/// Can the checkout in `dir` be reused? Jobs ran in it since it was made (a docker job as
/// root, artifacts extracted there), so its `.git` is not trusted: a `.git` that is not a
/// plain directory is removed (a fresh one is made), and a plain one loses its hooks and
/// gets a config of ours, as a config can name programs git runs (`core.fsmonitor`,
/// `core.sshCommand`, filters, `include.path`).
fn reusable(dir: &Path) -> Result<bool> {
    let git_dir = dir.join(".git");
    match std::fs::symlink_metadata(&git_dir) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => {
            std::fs::remove_file(&git_dir)?;
            return Ok(false);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    }
    for name in ["hooks", "config", "commondir"] {
        let p = git_dir.join(name);
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(&p)?,
            Ok(_) => std::fs::remove_file(&p)?,
            Err(_) => {}
        }
    }
    crate::job::write_file(&git_dir.join("config"), CLEAN_CONFIG.as_bytes(), 0o644)?;
    Ok(true)
}

fn is_hex_sha(s: &str) -> bool {
    (7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a job (or before this check, an archive) can leave in `.git` does not run at
    /// the next checkout.
    #[test]
    fn reused_checkouts_lose_hooks_and_config() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("project");
        assert!(!reusable(&dir).unwrap(), "nothing to reuse");
        std::fs::create_dir_all(dir.join(".git/hooks")).unwrap();
        std::fs::write(dir.join(".git/hooks/post-checkout"), "#!/bin/sh\ntouch /tmp/pwned\n").unwrap();
        std::fs::write(dir.join(".git/config"), "[core]\n\tfsmonitor = /tmp/evil\n[include]\n\tpath = /x\n").unwrap();
        std::fs::write(dir.join(".git/commondir"), "/elsewhere").unwrap();
        assert!(reusable(&dir).unwrap());
        assert!(!dir.join(".git/hooks").exists());
        assert!(!dir.join(".git/commondir").exists());
        assert_eq!(std::fs::read_to_string(dir.join(".git/config")).unwrap(), CLEAN_CONFIG);
        // A config that is a link is replaced, not written through.
        let outside = tmp.path().join("outside");
        std::fs::write(&outside, "keep").unwrap();
        std::fs::remove_file(dir.join(".git/config")).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join(".git/config")).unwrap();
        assert!(reusable(&dir).unwrap());
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");
        // A `.git` that is a link (or a `gitdir:` file) is dropped.
        std::fs::remove_dir_all(dir.join(".git")).unwrap();
        std::os::unix::fs::symlink(tmp.path(), dir.join(".git")).unwrap();
        assert!(!reusable(&dir).unwrap());
        assert!(std::fs::symlink_metadata(dir.join(".git")).is_err());
        assert!(tmp.path().join("outside").exists());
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
}
