//! Repository checkout on the runner host.
//!
//! A slot keeps one checkout per project (`<builds>/<slot>/<project>`) for the next job of
//! that project, as GitLab's `GIT_STRATEGY: fetch` does. Jobs write to it (a docker job as
//! root), so the runner trusts nothing in it, only what it wrote down itself before the job's
//! code ran, outside every checkout and container (`<builds>/checkouts/<slot>/…`, a
//! [`Record`]):
//!
//! - whose it was ([`Owner`]): the project (the server's id for it, so a repository deleted
//!   and made again under the same path is another one), and whether its ref is protected
//!   as the server says (`GitSpec::ref_protected`, which no job variable can change). A job
//!   of another project or protection gets an empty directory: what an unprotected branch's
//!   job left never reaches a protected one, nor the other way round, `GIT_STRATEGY: none`
//!   included.
//! - what its own git left in `.git` ([`Kept`]): the pack files its fetch wrote (length and
//!   SHA-256), the refs and the shallow list. A reused checkout keeps only those packs, if
//!   unchanged, and git writes everything else again, files included: no index
//!   (`skip-worktree` and `assume-unchanged` flags), config, hooks, `info/`, loose objects,
//!   alternates, replace refs or commit-graph a job left decides what the next one checks
//!   out, nor do files it left where `git clean` does not look (inside a submodule's
//!   directory). Fetches store every object in a pack (`fetch.unpackLimit=1`), so the packs
//!   hold all the runner fetched.
//!
//! The record is removed when a checkout starts and written again once it is done, so a
//! directory a crash left behind is never reused.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use rust_afariano_proto::{CI_GIT_USER, JobSpec};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;

use crate::joblog::JobLog;
use crate::proc::{self, Kill, Stop, Stopper};

/// Answers git's username/password prompts from env vars that only the git
/// process sees, so the token is never on disk or in argv.
const ASKPASS: &str = "#!/bin/sh\ncase \"$1\" in\n  Username*) printf '%s\\n' \"$RUST_AFARIANO_GIT_USERNAME\" ;;\n  *) printf '%s\\n' \"$RUST_AFARIANO_GIT_PASSWORD\" ;;\nesac\n";

/// The job variables the runner's git commands see.
const GIT_ENV: [&str; 1] = ["GIT_LFS_SKIP_SMUDGE"];

pub enum Checkout {
    Done,
    Stopped(Stop),
}

/// Whose a checkout is: a job of another project, or on a ref of another protection, never
/// reuses it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Owner {
    url: String,
    project: String,
    /// The server's id of the repository (`GitSpec::project_id`).
    project_id: i64,
    protected: bool,
}

/// A pack file as the runner's fetch wrote it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Pack {
    len: u64,
    sha256: String,
}

/// What the runner's own git commands left in `.git`, written down before the job's code ran.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Kept {
    /// `objects/pack` file name → length and SHA-256.
    packs: BTreeMap<String, Pack>,
    /// Ref (`refs/remotes/origin/…`, `refs/tags/…`) → object id.
    refs: BTreeMap<String, String>,
    /// `.git/shallow`.
    shallow: String,
}

impl Kept {
    /// Plain names only: the record is the runner's, but a shell job could write it.
    fn is_sane(&self) -> bool {
        let ref_ok = |r: &str| {
            (r.starts_with("refs/remotes/origin/") || r.starts_with("refs/tags/"))
                && !r.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        };
        !self.packs.is_empty()
            && self.packs.keys().all(|n| pack_file(n))
            && self.refs.iter().all(|(r, oid)| ref_ok(r) && is_oid(oid))
            && self.shallow.lines().all(is_oid)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    owner: Owner,
    /// `None`: nothing of `.git` to keep (`GIT_STRATEGY: none` in an empty directory).
    kept: Option<Kept>,
}

/// Where the record of `project_path`'s checkout in `slot` lives: outside every checkout,
/// and mounted in no container.
pub fn record_path(builds: &Path, slot: usize, project_path: &str) -> PathBuf {
    let digest = Sha256::digest(project_path.as_bytes());
    let name = crate::client::hex(&digest[..16]);
    builds.join("checkouts").join(slot.to_string()).join(format!("{name}.json"))
}

/// The record at `path`, removed: until the checkout is done there is none.
fn take_record(path: &Path) -> Option<Record> {
    let text = std::fs::read(path).ok();
    let _ = std::fs::remove_file(path);
    serde_json::from_slice(&text?).ok()
}

fn write_record(path: &Path, record: &Record) -> Result<()> {
    let parent = path.parent().context("record path")?;
    crate::job::create_dir(parent, 0o700)?;
    let tmp = path.with_extension("json.part");
    crate::job::write_private(&tmp, &serde_json::to_vec(record)?)?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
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
            // Every fetched object in a pack (what a reused checkout keeps), and housekeeping
            // done before the job starts rather than next to it.
            .args(["-c", "fetch.unpackLimit=1", "-c", "transfer.unpackLimit=1"])
            .args(["-c", "gc.autoDetach=false", "-c", "maintenance.autoDetach=false"])
            .arg("-c")
            .arg(format!("safe.directory={}", self.dir.display()))
            .args(args);
        // Only these job variables: git (and what it starts) runs on this host, where one
        // like `GIT_CONFIG_COUNT`, `GIT_EXEC_PATH` or `LD_PRELOAD` would run anything.
        for (k, v) in self.env.iter().filter(|(k, _)| GIT_ENV.contains(&k.as_str())) {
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

    /// `git <args>` with `input` on its standard input; its output is not logged.
    async fn feed(&self, args: &[&str], input: &str) -> Result<()> {
        let mut c = self.cmd(args);
        c.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = c.spawn().context("starting git")?;
        let mut stdin = child.stdin.take().context("git stdin")?;
        stdin.write_all(input.as_bytes()).await?;
        drop(stdin);
        let out = child.wait_with_output().await?;
        if !out.status.success() {
            bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }
}

/// Fetch and check out `spec.git.sha` into `dir`. `env` are the job's plain variables, of
/// which git sees only [`GIT_ENV`]. `record` is where the runner notes whose the checkout is
/// ([`record_path`]); `None` (`exec-local --dir`): a directory of someone's, which only
/// `GIT_STRATEGY: none` uses (a checkout would replace its `.git`).
pub async fn checkout(
    spec: &JobSpec,
    dir: &Path,
    tmp: &Path,
    env: &[(String, String)],
    log: &JobLog,
    stopper: &Stopper,
    record: Option<&Path>,
) -> Result<Checkout> {
    let g = &spec.git;
    let strategy = g.strategy.as_str();
    if record.is_none() && strategy != "none" {
        bail!(
            "--dir runs a job in a directory of yours only with GIT_STRATEGY none (the job has {strategy:?}): a \
             checkout would replace its .git"
        );
    }
    let owner = match (g.ref_protected, g.project_id) {
        (Some(protected), Some(project_id)) => {
            Some(Owner { url: g.url.clone(), project: spec.project_path.clone(), project_id, protected })
        }
        _ => None,
    };
    let mut kept = None;
    if let Some(path) = record {
        match take_record(path) {
            Some(r) if owner.as_ref() == Some(&r.owner) => kept = r.kept,
            previous => {
                if has_entries(dir)? {
                    log.line(&format!(
                        "Starting from an empty project directory: {}",
                        why_not_reused(previous.as_ref(), owner.as_ref(), &g.ref_name)
                    ));
                    remove_path(dir)?;
                }
            }
        }
    }
    if strategy == "none" {
        log.line("Skipping Git repository setup (GIT_STRATEGY=none)");
        std::fs::create_dir_all(dir)?;
        if let (Some(path), Some(owner)) = (record, owner) {
            write_record(path, &Record { owner, kept })?;
        }
        return Ok(Checkout::Done);
    }
    if !is_hex_sha(&g.sha) {
        bail!("invalid commit sha {:?}", g.sha);
    }
    if strategy == "clone" {
        if has_entries(dir)? {
            log.line("Starting from an empty project directory (GIT_STRATEGY=clone)");
        }
        remove_path(dir)?;
        kept = None;
    }
    std::fs::create_dir_all(dir)?;

    let askpass = tmp.join("askpass.sh");
    crate::job::write_file(&askpass, ASKPASS.as_bytes(), 0o700)?;
    let git = Git { dir, askpass: &askpass, token: &spec.token, env };

    let mut attempt = 0;
    loop {
        let reusing = kept.is_some();
        match sync(&git, spec, kept.take(), log, stopper).await {
            Ok(Checkout::Done) => break,
            Ok(stopped) => return Ok(stopped),
            Err(e) if reusing && attempt == 0 => {
                // Whatever was kept does not fit (a ref the server rewrote, say): no reuse.
                log.warn(&format!("{e:#}: fetching everything again"));
                remove_path(&dir.join(".git"))?;
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
    // Written down before any code of the job runs.
    if let (Some(path), Some(owner)) = (record, owner) {
        let kept = inventory(&git).await?;
        write_record(path, &Record { owner, kept: Some(kept) })?;
    }
    Ok(Checkout::Done)
}

/// Why the directory of a job is not reused.
fn why_not_reused(previous: Option<&Record>, owner: Option<&Owner>, ref_name: &str) -> String {
    match (previous, owner) {
        (_, None) => format!(
            "the server does not say which repository this is and whether `{ref_name}` is protected (it is older \
             than this runner)"
        ),
        (None, _) => "the runner has no record of the job that used it last".into(),
        (Some(r), Some(o))
            if r.owner.project_id != o.project_id || r.owner.project != o.project || r.owner.url != o.url =>
        {
            "another project used it last".into()
        }
        (Some(_), Some(o)) if o.protected => "the job that used it last ran on an unprotected branch or tag".into(),
        (Some(_), Some(_)) => "the job that used it last ran on a protected branch or tag".into(),
    }
}

/// `.git` made of what can be kept, then fetch and check out.
async fn sync(git: &Git<'_>, spec: &JobSpec, kept: Option<Kept>, log: &JobLog, stopper: &Stopper) -> Result<Checkout> {
    let g = &spec.git;
    let dir = git.dir.to_path_buf();
    let had_kept = kept.is_some();
    let kept = tokio::task::spawn_blocking(move || keep_only(&dir, kept)).await??;
    if had_kept && kept.is_none() {
        log.warn("A job changed the Git data the runner fetched for this checkout: fetching everything again");
    }
    // The project path, not the host directory: logs are shared with everyone
    // who can see the repository and should not reveal the runner's file system.
    match &kept {
        Some(_) => log.line(&format!("Reusing the Git checkout of {}", spec.project_path)),
        None => log.line(&format!("Initialized an empty Git checkout for {}", spec.project_path)),
    }
    // Over kept packs, `init` makes HEAD, config, refs and info/ again.
    if let Err(stop) = git.run(&["init", "-q"], log, stopper).await? {
        return Ok(Checkout::Stopped(stop));
    }
    if let Some(k) = &kept {
        if !k.shallow.is_empty() {
            crate::job::write_file(&git.dir.join(".git/shallow"), k.shallow.as_bytes(), 0o644)?;
        }
        let updates: String = k.refs.iter().map(|(r, oid)| format!("update {r} {oid}\n")).collect();
        git.feed(&["update-ref", "--stdin"], &updates).await.context("restoring the refs of the last checkout")?;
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
    } else if git.dir.join(".git").join("shallow").exists() {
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

/// Leaves in `dir` only the pack files of `kept` in `.git`, if each is still the file the
/// runner's fetch wrote (a regular file, same length and SHA-256); else nothing. What was
/// kept, if anything.
fn keep_only(dir: &Path, kept: Option<Kept>) -> Result<Option<Kept>> {
    // Checkout writes every file again (there is no index): what a job left where `git
    // clean` does not look, inside a submodule's directory say, goes too.
    remove_except(dir, &[".git"])?;
    let git_dir = dir.join(".git");
    match std::fs::symlink_metadata(&git_dir) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => {
            // A link, or a `gitdir:` file pointing elsewhere.
            std::fs::remove_file(&git_dir)?;
            return Ok(None);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let Some(kept) = kept.filter(|k| k.is_sane() && packs_unchanged(&git_dir, k)) else {
        std::fs::remove_dir_all(&git_dir)?;
        return Ok(None);
    };
    remove_except(&git_dir, &["objects"])?;
    remove_except(&git_dir.join("objects"), &["pack"])?;
    let packs: Vec<&str> = kept.packs.keys().map(String::as_str).collect();
    remove_except(&git_dir.join("objects").join("pack"), &packs)?;
    Ok(Some(kept))
}

fn packs_unchanged(git_dir: &Path, kept: &Kept) -> bool {
    let pack_dir = git_dir.join("objects").join("pack");
    let real_dir = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    real_dir(&git_dir.join("objects"))
        && real_dir(&pack_dir)
        && kept
            .packs
            .iter()
            .all(|(name, pack)| sha256_file(&pack_dir.join(name), Some(pack.len)).is_ok_and(|p| p == *pack))
}

/// Removes every entry of `dir` but those named `keep` (links are removed, not followed).
fn remove_except(dir: &Path, keep: &[&str]) -> Result<()> {
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        if keep.iter().any(|k| e.file_name() == *k) {
            continue;
        }
        if e.file_type()?.is_dir() { std::fs::remove_dir_all(e.path())? } else { std::fs::remove_file(e.path())? }
    }
    Ok(())
}

/// Length and SHA-256 of the regular file at `path` (never through a link). With `len`, a
/// file of another length is not read: a job could leave a huge sparse one.
fn sha256_file(path: &Path, len: Option<u64>) -> Result<Pack> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let not_a_file = || anyhow::anyhow!("{} is not a file", path.display());
    let before = std::fs::symlink_metadata(path)?;
    if !before.is_file() {
        return Err(not_a_file());
    }
    // Non-blocking: a FIFO put there since would otherwise wait for a writer forever.
    let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    let meta = f.metadata()?;
    if !meta.is_file() || (meta.dev(), meta.ino()) != (before.dev(), before.ino()) {
        return Err(not_a_file());
    }
    if len.is_some_and(|len| len != meta.len()) {
        bail!("{} changed", path.display());
    }
    let mut hasher = Sha256::new();
    let mut f = f.take(meta.len());
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(Pack { len: meta.len(), sha256: crate::client::hex(&hasher.finalize()) })
}

/// What the runner's git left: pack files, refs and the shallow list.
async fn inventory(git: &Git<'_>) -> Result<Kept> {
    let refs = proc::capture(git.cmd(&[
        "for-each-ref",
        "--format=%(objectname) %(refname)",
        "refs/remotes/origin",
        "refs/tags",
    ]))
    .await
    .context("listing refs")?;
    let refs =
        refs.lines().filter_map(|l| l.split_once(' ')).map(|(oid, name)| (name.to_string(), oid.to_string())).collect();
    let git_dir = git.dir.join(".git");
    let (packs, shallow) = tokio::task::spawn_blocking(move || -> Result<_> {
        let mut packs = BTreeMap::new();
        for e in std::fs::read_dir(git_dir.join("objects").join("pack"))? {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            if pack_file(&name) && e.file_type()?.is_file() {
                packs.insert(name, sha256_file(&e.path(), None)?);
            }
        }
        let shallow = match std::fs::read_to_string(git_dir.join("shallow")) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e.into()),
        };
        Ok((packs, shallow))
    })
    .await??;
    Ok(Kept { packs, refs, shallow })
}

/// `pack-<id>.pack`, `.idx` or `.rev`: what a fetch writes in `objects/pack`.
fn pack_file(name: &str) -> bool {
    name.strip_prefix("pack-")
        .and_then(|n| n.rsplit_once('.'))
        .is_some_and(|(id, ext)| is_oid(id) && matches!(ext, "pack" | "idx" | "rev"))
}

fn is_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn has_entries(dir: &Path) -> Result<bool> {
    match std::fs::read_dir(dir) {
        Ok(mut entries) => Ok(entries.next().is_some()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("reading {}", dir.display())),
    }
}

/// Removes `path`, a directory with everything in it, a file or a link (not followed).
fn remove_path(path: &Path) -> Result<()> {
    let removed = match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    };
    removed.with_context(|| format!("removing {}", path.display()))
}

fn is_hex_sha(s: &str) -> bool {
    (7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests;
