//! Job artifacts on the runner. Before the script, the artifacts of the jobs this one
//! depends on are downloaded and extracted into the project directory; after it, the
//! files of `artifacts:paths` are archived (a gzip-compressed tar) and uploaded.
//!
//! Both directions treat what they read as hostile:
//! - extracting never writes outside the project directory: no absolute paths or `..`,
//!   never through a symbolic link (each directory on the way must be a real one), no
//!   hard links, devices or FIFOs, symbolic links only when they lead inside, and caps
//!   on bytes and entries ([`MAX_EXTRACTED_BYTES`], [`MAX_ENTRIES`]);
//! - collecting never follows a symbolic link: links are archived as links (those that
//!   lead out of the project directory are left out), and files are opened one path
//!   component at a time with `O_NOFOLLOW`, so a link swapped in cannot make the runner
//!   read a file elsewhere. In the docker executor the project directory is a bind
//!   mount the job's containers wrote to, as root: all of them are removed first.
//!
//! The job log gets counts and sizes, never contents.

mod glob;
mod tarball;

use std::collections::VecDeque;
use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use rust_afariano_proto::{ArtifactDownload, ArtifactsUpload, ArtifactsWhen, JobOutcome, JobSpec};
use tokio_util::sync::CancellationToken;

use crate::client::{Client, Fetch, Upload};
use crate::joblog::JobLog;
use crate::proc::{Stop, Stopper};

use glob::Pattern;
use tarball::Kind;

/// Uncompressed bytes that the archives a job downloads may hold, together.
pub const MAX_EXTRACTED_BYTES: u64 = 4 << 30;
/// Files, directories and links: in the archives a job downloads (together), and in
/// the archive it uploads.
pub const MAX_ENTRIES: u64 = 500_000;
/// How long uploading may take.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(1800);
/// Links followed at most to see where a link leads (Linux's own limit).
const MAX_HOPS: u32 = 40;
const ATTEMPTS: u32 = 3;

/// Why artifacts stopped the job.
#[derive(Debug)]
pub enum Failure {
    /// The job's own doing (its files, an archive): `script_failure`.
    Job(String),
    /// The runner or the server: `runner_system_failure`.
    System(String),
    /// A dependency's artifacts are gone: `missing_dependency_failure`.
    Missing(String),
    Stopped(Stop),
}

/// Does `artifacts:when` ask for an upload after this outcome? Never for a canceled job.
pub fn wanted(when: ArtifactsWhen, outcome: JobOutcome) -> bool {
    match outcome {
        JobOutcome::Canceled => false,
        JobOutcome::Success => matches!(when, ArtifactsWhen::OnSuccess | ArtifactsWhen::Always),
        JobOutcome::Failed => matches!(when, ArtifactsWhen::OnFailure | ArtifactsWhen::Always),
    }
}

// ---------------------------------------------------------------------------
// downloading

/// Limits shared by all the archives a job extracts.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    pub bytes: u64,
    pub entries: u64,
}

impl Default for Budget {
    fn default() -> Self {
        Self { bytes: MAX_EXTRACTED_BYTES, entries: MAX_ENTRIES }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub files: u64,
    pub dirs: u64,
    pub links: u64,
    pub bytes: u64,
}

impl std::fmt::Display for Counts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}, {}, {} ({})",
            plural(self.files, "file"),
            plural(self.dirs, "directory"),
            plural(self.links, "symbolic link"),
            human(self.bytes)
        )
    }
}

/// Downloads the artifacts of each job of `spec.dependencies` and extracts them into
/// `project`, in order (a later one replaces the files of an earlier one). Every file and
/// link it creates goes into `created` (relative paths), for removal after the job: what
/// other jobs kept must not stay on the runner.
pub async fn download_all(
    client: Option<&Client>,
    spec: &JobSpec,
    project: &Path,
    private: &Path,
    log: &JobLog,
    stopper: &Stopper,
    created: &mut Vec<PathBuf>,
) -> Result<(), Failure> {
    let Some(client) = client else {
        log.warn("No server: the artifacts of earlier jobs are not downloaded");
        return Ok(());
    };
    let mut budget = Budget::default();
    for dep in &spec.dependencies {
        log.line(&format!("Downloading artifacts of {} (job #{}, {})...", dep.job_name, dep.job_id, human(dep.size)));
        let file = private.join(format!("dep-{}.tar.gz", dep.job_id));
        let fetched = tokio::select! {
            r = fetch(client, &spec.token, dep, &file) => r,
            stop = stopper.wait() => Err(Failure::Stopped(stop)),
        };
        if let Err(f) = fetched {
            let _ = std::fs::remove_file(&file);
            return Err(f);
        }
        let (root, path) = (project.to_path_buf(), file.clone());
        let mut b = budget;
        let done = tokio::task::spawn_blocking(move || {
            let mut made = Vec::new();
            let res = File::open(&path)
                .context("opening the downloaded archive")
                .and_then(|f| extract(GzDecoder::new(BufReader::new(f)), &root, &mut b, &mut made));
            (res, made, b)
        })
        .await;
        let _ = std::fs::remove_file(&file);
        let what = format!("the artifacts of {} (job #{})", dep.job_name, dep.job_id);
        let (res, made, left) = done.map_err(|e| Failure::System(format!("Extracting {what}: {e}")))?;
        created.extend(made);
        match res {
            Ok(counts) => {
                budget = left;
                log.line(&format!("Extracted {counts} from {}", dep.job_name));
            }
            Err(e) => return Err(Failure::Job(format!("Extracting {what}: {e:#}"))),
        }
    }
    // Each archive's links were checked against what was on disk then; a later archive
    // may have added a link they lead through.
    let (root, all) = (project.to_path_buf(), created.clone());
    let escaping = tokio::task::spawn_blocking(move || links_leading_out(&root, &all))
        .await
        .map_err(|e| Failure::System(format!("checking the extracted links: {e}")))?;
    if let Some(rel) = escaping {
        return Err(Failure::Job(format!(
            "{}: a symbolic link that leads out of the project directory, through the artifacts of another job",
            rel.display()
        )));
    }
    Ok(())
}

/// The first link among `rels` (under `root`) that leads outside it, if any.
fn links_leading_out(root: &Path, rels: &[PathBuf]) -> Option<PathBuf> {
    rels.iter()
        .find(|rel| {
            let path = root.join(rel);
            std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink())
                && !std::fs::read_link(&path).is_ok_and(|t| leads_inside(root, rel, &t))
        })
        .cloned()
}

async fn fetch(client: &Client, token: &str, dep: &ArtifactDownload, file: &Path) -> Result<(), Failure> {
    let what = format!("the artifacts of {} (job #{})", dep.job_name, dep.job_id);
    let mut last = String::new();
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(2 << attempt)).await;
        }
        match client.download_artifacts(dep.job_id, token, dep.size, file).await {
            Ok(Fetch::Done { sha256 }) if sha256 == dep.sha256 => return Ok(()),
            Ok(Fetch::Done { .. }) => last = "the archive does not match its checksum".into(),
            Ok(Fetch::Gone(message)) => {
                return Err(Failure::Missing(format!("Cannot run without {what}: {message}")));
            }
            Ok(Fetch::Refused(status, message)) => {
                return Err(Failure::System(format!(
                    "Downloading {what}: the server refused (HTTP {status}): {message}"
                )));
            }
            Err(e) => last = format!("{e:#}"),
        }
    }
    Err(Failure::System(format!("Downloading {what}: {last}")))
}

/// Extracts a tar archive into `root`, within `budget`; the files and links it creates
/// go into `created`. See the module comment for what is refused.
pub fn extract(archive: impl Read, root: &Path, budget: &mut Budget, created: &mut Vec<PathBuf>) -> Result<Counts> {
    let mut reader = tarball::Reader::new(archive);
    let mut counts = Counts::default();
    let mut links: Vec<(PathBuf, PathBuf)> = Vec::new();
    while let Some(item) = reader.next_item()? {
        if budget.entries == 0 {
            bail!("more than {MAX_ENTRIES} files, directories and links");
        }
        budget.entries -= 1;
        let Some(rel) = clean(&item.path)? else {
            if matches!(item.kind, Kind::Dir) {
                continue;
            }
            bail!("an entry without a name");
        };
        let shown = rel.display().to_string();
        match item.kind {
            Kind::Dir => {
                make_dirs(root, &rel)?;
                counts.dirs += 1;
            }
            Kind::File { size, mode } => {
                if size > budget.bytes {
                    bail!("more than {} once extracted", human(MAX_EXTRACTED_BYTES));
                }
                budget.bytes -= size;
                if let Some(parent) = rel.parent() {
                    make_dirs(root, parent)?;
                }
                let path = root.join(&rel);
                clear(&path, &shown)?;
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(mode)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&path)
                    .with_context(|| format!("creating {shown}"))?;
                created.push(rel.clone());
                reader.read_data(size, &mut f).with_context(|| format!("extracting {shown}"))?;
                // The umask may have narrowed the mode.
                f.set_permissions(std::fs::Permissions::from_mode(mode))?;
                counts.files += 1;
                counts.bytes += size;
            }
            Kind::Symlink(target) => {
                if target.is_absolute() {
                    bail!("{shown}: a symbolic link to an absolute path");
                }
                links.push((rel, target));
            }
        }
    }
    // Links last, so that no file above went through one of them; and checked once all
    // exist, since one may lead through another.
    for (rel, target) in &links {
        if let Some(parent) = rel.parent() {
            make_dirs(root, parent)?;
        }
        let path = root.join(rel);
        clear(&path, &rel.display().to_string())?;
        std::os::unix::fs::symlink(target, &path).with_context(|| format!("creating {}", rel.display()))?;
        created.push(rel.clone());
    }
    if let Some((rel, _)) = links.iter().find(|(rel, target)| !leads_inside(root, rel, target)) {
        for (r, _) in &links {
            let _ = std::fs::remove_file(root.join(r));
        }
        bail!("{}: a symbolic link that leads out of the project directory", rel.display());
    }
    counts.links = links.len() as u64;
    Ok(counts)
}

/// `p` with plain components only; `None` for the archive's root (`./`). Nothing may go
/// into a `.git` directory: hooks or a config there would run on the runner host at the
/// next checkout.
fn clean(p: &Path) -> Result<Option<PathBuf>> {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Normal(n) if is_git_dir(n) => {
                bail!("{}: inside `.git`, which artifacts may not change", p.display())
            }
            Component::Normal(n) => out.push(n),
            Component::CurDir => {}
            _ => bail!("{}: leads out of the project directory", p.display()),
        }
    }
    Ok(if out.as_os_str().is_empty() { None } else { Some(out) })
}

/// `.git`, in any case (macOS and Windows file systems ignore it).
fn is_git_dir(name: &OsStr) -> bool {
    name.as_bytes().eq_ignore_ascii_case(b".git")
}

/// Creates the directories of `rel` under `root` as needed; each one on the way must be
/// a real directory, never a link.
fn make_dirs(root: &Path, rel: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut at = root.to_path_buf();
    let mut shown = PathBuf::new();
    for c in rel.components() {
        at.push(c);
        shown.push(c);
        match std::fs::symlink_metadata(&at) {
            Ok(md) if md.is_dir() => {}
            Ok(md) if md.file_type().is_symlink() => bail!("{}: a symbolic link is in the way", shown.display()),
            Ok(_) => bail!("{}: a file is in the way of a directory", shown.display()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => std::fs::DirBuilder::new()
                .mode(0o755)
                .create(&at)
                .with_context(|| format!("creating {}", shown.display()))?,
            Err(e) => return Err(e).with_context(|| format!("checking {}", shown.display())),
        }
    }
    Ok(())
}

/// Removes the files and links `rels` from `root` after a job (those it downloaded or
/// uploaded), going through real directories only: artifacts that a job read or kept
/// must not stay on the runner for whatever runs there next (a job with
/// `GIT_STRATEGY: none`, say). Directories are left.
pub fn remove_leftovers(root: &Path, rels: &[PathBuf]) {
    for rel in rels {
        let mut at = root.to_path_buf();
        let mut through_dirs = true;
        if let Some(parent) = rel.parent() {
            for c in parent.components() {
                at.push(c);
                if !std::fs::symlink_metadata(&at).is_ok_and(|m| m.is_dir()) {
                    through_dirs = false;
                    break;
                }
            }
        }
        let path = root.join(rel);
        if through_dirs && std::fs::symlink_metadata(&path).is_ok_and(|m| !m.is_dir()) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Makes room for a file or link: removes what is at `path`, unless it is a directory.
fn clear(path: &Path, shown: &str) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(md) if md.is_dir() => bail!("{shown}: a directory is in the way"),
        Ok(_) => std::fs::remove_file(path).with_context(|| format!("replacing {shown}")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("checking {shown}")),
    }
}

enum Step {
    Up,
    Name(OsString),
}

/// `target`'s components; `None` when it is absolute.
fn steps(target: &Path) -> Option<Vec<Step>> {
    let mut out = Vec::new();
    for c in target.components() {
        match c {
            Component::Normal(n) => out.push(Step::Name(n.to_os_string())),
            Component::ParentDir => out.push(Step::Up),
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

/// Does the link at `link` (relative to `root`) to `target` lead to a place inside
/// `root`, following the links already on disk on the way? Missing components count
/// as plain directories.
fn leads_inside(root: &Path, link: &Path, target: &Path) -> bool {
    let mut at: Vec<OsString> = link
        .parent()
        .map(|p| {
            p.components()
                .filter_map(|c| match c {
                    Component::Normal(n) => Some(n.to_os_string()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let Some(first) = steps(target) else { return false };
    let mut todo: VecDeque<Step> = first.into();
    let mut hops = 0;
    while let Some(step) = todo.pop_front() {
        match step {
            Step::Up => {
                if at.pop().is_none() {
                    return false;
                }
            }
            Step::Name(name) => {
                at.push(name);
                let here = root.join(at.iter().collect::<PathBuf>());
                if std::fs::symlink_metadata(&here).is_ok_and(|m| m.file_type().is_symlink()) {
                    hops += 1;
                    if hops > MAX_HOPS {
                        return false;
                    }
                    let Some(more) = std::fs::read_link(&here).ok().and_then(|t| steps(&t)) else {
                        return false;
                    };
                    at.pop();
                    for s in more.into_iter().rev() {
                        todo.push_front(s);
                    }
                }
            }
        }
    }
    true
}

// ---------------------------------------------------------------------------
// uploading

/// Where the job's files are, for [`upload`].
pub struct Project<'a> {
    /// The project directory on this machine.
    pub host: &'a Path,
    /// The same directory as the job saw it (`$CI_PROJECT_DIR`).
    pub in_job: &'a str,
    /// The job's variables, for `$VAR`s in paths.
    pub vars: &'a [(String, String)],
    /// A directory of the runner only, for the archive.
    pub private: &'a Path,
}

/// Collects `artifacts:paths` minus `artifacts:exclude`, archives them and uploads the
/// archive (with no `client`, only archives, to show what would be uploaded). The files
/// and links collected go into `collected`, for removal after the job.
pub async fn upload(
    client: Option<&Client>,
    spec: &JobSpec,
    art: &ArtifactsUpload,
    project: &Project<'_>,
    log: &JobLog,
    cancel: CancellationToken,
    collected: &mut Vec<PathBuf>,
) -> Result<(), Failure> {
    // (normalised, as written): warnings show what the YAML says, not variable values.
    let normalized = |list: &[String]| -> Vec<(String, String)> {
        list.iter()
            .filter_map(|p| match normalize(p, project.vars, project.in_job) {
                Ok(n) => Some((n, p.clone())),
                Err(e) => {
                    log.warn(&format!("{e}: ignored"));
                    None
                }
            })
            .collect()
    };
    let include = normalized(&art.paths);
    // An exclude that leads outside cannot match anything inside: ignoring it is safe.
    let exclude: Vec<String> = normalized(&art.exclude).into_iter().map(|(n, _)| n).collect();
    let root = project.host.to_path_buf();
    let selection = tokio::task::spawn_blocking(move || select(&root, &include, &exclude))
        .await
        .map_err(|e| Failure::System(format!("collecting the artifacts: {e}")))?
        .map_err(|e| Failure::Job(format!("Collecting the artifacts: {e}")))?;
    for w in &selection.warnings {
        log.warn(w);
    }
    if selection.entries.is_empty() {
        log.warn("No files to upload");
        return Ok(());
    }
    collected.extend(selection.entries.iter().filter(|e| e.kind != EntryKind::Dir).map(|e| e.rel.clone()));

    let out = project.private.join("artifacts.tar.gz");
    let (root, path, max) = (project.host.to_path_buf(), out.clone(), art.max_size);
    let built = tokio::task::spawn_blocking(move || build(&root, &selection.entries, &path, max))
        .await
        .map_err(|e| Failure::System(format!("archiving the artifacts: {e}")))?;
    let (counts, size) = match built {
        Ok(b) => b,
        Err(f) => {
            let _ = std::fs::remove_file(&out);
            return Err(f);
        }
    };
    log.line(&format!("Archived {counts}: {} compressed", human(size)));
    let Some(client) = client else {
        let _ = std::fs::remove_file(&out);
        log.warn("No server: the artifacts are not uploaded");
        return Ok(());
    };

    let stopper = Stopper::new(cancel, UPLOAD_TIMEOUT);
    let result = send(client, spec, &out, size, &stopper).await;
    let _ = std::fs::remove_file(&out);
    let done = result?;
    let until = match &done.expire_at {
        Some(t) => format!("expire at {t}"),
        None => "kept until deleted".to_string(),
    };
    log.line(&format!("Uploaded the artifacts ({}); they {until}", human(done.size)));
    Ok(())
}

async fn send(
    client: &Client,
    spec: &JobSpec,
    file: &Path,
    size: u64,
    stopper: &Stopper,
) -> Result<rust_afariano_proto::ArtifactsUploaded, Failure> {
    let mut last = String::new();
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(2 << attempt)).await;
        }
        let f = tokio::fs::File::open(file).await.map_err(|e| Failure::System(format!("opening the archive: {e}")))?;
        let sent = tokio::select! {
            r = client.upload_artifacts(spec.id, &spec.token, f, size) => r,
            stop = stopper.wait() => return Err(match stop {
                Stop::Cancel => Failure::Stopped(Stop::Cancel),
                Stop::Timeout => Failure::System(format!(
                    "Uploading the artifacts took longer than {}", crate::job::human_duration(UPLOAD_TIMEOUT.as_secs())
                )),
            }),
        };
        match sent {
            Ok(Upload::Done(u)) => return Ok(u),
            Ok(Upload::TooLarge(message)) => return Err(Failure::Job(format!("Uploading the artifacts: {message}"))),
            Ok(Upload::Refused(status, message)) => {
                return Err(Failure::System(format!(
                    "Uploading the artifacts: the server refused (HTTP {status}): {message}"
                )));
            }
            Err(e) => last = format!("{e:#}"),
        }
    }
    Err(Failure::System(format!("Uploading the artifacts: {last}")))
}

/// `raw` (an `artifacts:paths` or `exclude` entry) with `$VAR`s expanded and the project
/// directory in front removed, checked to stay inside it: `a/b`, or `""` for the
/// project directory itself.
pub fn normalize(raw: &str, vars: &[(String, String)], project_dir: &str) -> Result<String, String> {
    let expanded = expand(raw, vars);
    let project = project_dir.trim_end_matches('/');
    let rest = match expanded.strip_prefix(project) {
        Some(r) if !project.is_empty() && (r.is_empty() || r.starts_with('/')) => r,
        _ if expanded.starts_with('/') || expanded.starts_with('~') => {
            return Err(format!("`{raw}` is outside the project directory"));
        }
        _ => expanded.as_str(),
    };
    let mut segs = Vec::new();
    for s in rest.split('/') {
        match s {
            "" | "." => {}
            ".." => return Err(format!("`{raw}` leads out of the project directory")),
            s => segs.push(s),
        }
    }
    Ok(segs.join("/"))
}

/// `$VAR` and `${VAR}` with the job's variables (unknown ones are empty), `$$` for `$`.
fn expand(s: &str, vars: &[(String, String)]) -> String {
    let lookup = |k: &str| vars.iter().rev().find(|(key, _)| key == k).map(|(_, v)| v.as_str()).unwrap_or("");
    let b = s.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < s.len() {
        if b[i] == b'$' {
            if b.get(i + 1) == Some(&b'$') {
                out.push('$');
                i += 2;
                continue;
            }
            if b.get(i + 1) == Some(&b'{')
                && let Some(end) = s[i + 2..].find('}')
            {
                out.push_str(lookup(&s[i + 2..i + 2 + end]));
                i += 3 + end;
                continue;
            }
            let n = s[i + 1..].bytes().take_while(|c| c.is_ascii_alphanumeric() || *c == b'_').count();
            if n > 0 {
                out.push_str(lookup(&s[i + 1..i + 1 + n]));
                i += 1 + n;
                continue;
            }
        }
        let c = s[i..].chars().next().expect("i < len");
        out.push(c);
        i += c.len_utf8();
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EntryKind {
    Dir,
    File,
    Symlink(PathBuf),
}

#[derive(Debug, Clone)]
struct Entry {
    rel: PathBuf,
    kind: EntryKind,
}

#[derive(Debug, Default)]
struct Selection {
    entries: Vec<Entry>,
    warnings: Vec<String>,
}

/// What `include` (normalised patterns, each with its text as written) minus `exclude`
/// selects under `root`. A directory selected brings everything below it; excludes apply
/// to each path on its own. Links are never followed, and `.git` is never collected.
fn select(root: &Path, include: &[(String, String)], exclude: &[String]) -> Result<Selection, String> {
    let whole = include.iter().any(|(p, _)| p.is_empty());
    let inc: Vec<(Pattern, &str)> = include
        .iter()
        .filter(|(p, _)| !p.is_empty())
        .map(|(p, shown)| Pattern::new(p).map(|pat| (pat, shown.as_str())))
        .collect::<Result<_, _>>()?;
    let exc: Vec<Pattern> = exclude.iter().map(|p| Pattern::new(p)).collect::<Result<_, _>>()?;
    let mut hits = vec![0u64; inc.len()];
    let mut sel = Selection::default();
    // Directories to read: path, its components as text, selected as a whole.
    let mut stack: Vec<(PathBuf, Vec<String>, bool)> = vec![(PathBuf::new(), Vec::new(), whole)];
    while let Some((rel, segs, inherited)) = stack.pop() {
        let shown = if rel.as_os_str().is_empty() { ".".to_string() } else { rel.display().to_string() };
        let mut names: Vec<OsString> = std::fs::read_dir(root.join(&rel))
            .and_then(|it| it.map(|e| e.map(|e| e.file_name())).collect())
            .map_err(|e| format!("reading {shown}: {e}"))?;
        names.sort();
        let mut below = Vec::new();
        for name in names {
            if is_git_dir(&name) {
                continue;
            }
            let child = rel.join(&name);
            let mut child_segs = segs.clone();
            child_segs.push(name.to_string_lossy().into_owned());
            let refs: Vec<&str> = child_segs.iter().map(String::as_str).collect();
            let md = match std::fs::symlink_metadata(root.join(&child)) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("reading {}: {e}", child.display())),
            };
            let mut selected = inherited;
            for (i, (p, _)) in inc.iter().enumerate() {
                if p.matches(&refs) {
                    hits[i] += 1;
                    selected = true;
                }
            }
            let ft = md.file_type();
            if selected && !exc.iter().any(|p| p.matches(&refs)) {
                let kind = if ft.is_dir() {
                    Some(EntryKind::Dir)
                } else if ft.is_file() {
                    Some(EntryKind::File)
                } else if ft.is_symlink() {
                    let target = std::fs::read_link(root.join(&child))
                        .map_err(|e| format!("reading the link {}: {e}", child.display()))?;
                    if leads_inside(root, &child, &target) {
                        Some(EntryKind::Symlink(target))
                    } else {
                        sel.warnings.push(format!(
                            "{}: not archived, a symbolic link that leads out of the project directory",
                            child.display()
                        ));
                        None
                    }
                } else {
                    sel.warnings.push(format!("{}: not archived, not a file, directory or link", child.display()));
                    None
                };
                if let Some(kind) = kind {
                    sel.entries.push(Entry { rel: child.clone(), kind });
                    if sel.entries.len() as u64 > MAX_ENTRIES {
                        return Err(format!("more than {MAX_ENTRIES} files, directories and links"));
                    }
                }
            }
            if ft.is_dir() && (selected || inc.iter().any(|(p, _)| p.may_match_below(&refs))) {
                below.push((child, child_segs, selected));
            }
        }
        // Depth first, in name order.
        stack.extend(below.into_iter().rev());
    }
    for ((_, shown), n) in inc.iter().zip(&hits) {
        if *n == 0 {
            sel.warnings.push(format!(
                "{shown}: no matching files. Ensure that the artifact path is relative to the working directory"
            ));
        }
    }
    Ok(sel)
}

/// Marks the error of a write past the size limit.
#[derive(Debug)]
struct TooLarge;

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("too large")
    }
}

impl std::error::Error for TooLarge {}

/// A writer that refuses to go past `left` bytes.
struct Capped<W> {
    inner: W,
    left: u64,
}

impl<W: Write> Write for Capped<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() as u64 > self.left {
            return Err(io::Error::other(TooLarge));
        }
        let n = self.inner.write(buf)?;
        self.left -= n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Writes the archive of `entries` to `out` (a new file): the counts and its size.
fn build(root: &Path, entries: &[Entry], out: &Path, max_size: u64) -> Result<(Counts, u64), Failure> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(out)
        .map_err(|e| Failure::System(format!("creating the archive: {e}")))?;
    let capped = Capped { inner: BufWriter::new(file), left: max_size };
    let mut tar = tarball::Writer::new(GzEncoder::new(capped, Compression::default()));
    let mut counts = Counts::default();
    let too_large = |e: &io::Error| e.get_ref().is_some_and(|inner| inner.is::<TooLarge>());
    let fail = |e: io::Error, what: &Path| {
        if too_large(&e) {
            Failure::Job(format!("The artifacts are larger than the limit of {} (compressed)", human(max_size)))
        } else {
            Failure::Job(format!("Archiving {}: {e}", what.display()))
        }
    };
    for entry in entries {
        let rel = &entry.rel;
        match &entry.kind {
            EntryKind::Dir => {
                let mtime = std::fs::symlink_metadata(root.join(rel)).map(|m| m.mtime().max(0) as u64).unwrap_or(0);
                tar.dir(rel, mtime).map_err(|e| fail(e, rel))?;
                counts.dirs += 1;
            }
            EntryKind::File => {
                let mut f = open_inside(root, rel).map_err(|e| fail(e, rel))?;
                let md = f.metadata().map_err(|e| fail(e, rel))?;
                if !md.is_file() {
                    return Err(Failure::Job(format!("Archiving {}: no longer a regular file", rel.display())));
                }
                // What a runner extracts at most: more could never be used (and a sparse
                // file could keep this busy for hours).
                if counts.bytes + md.len() > MAX_EXTRACTED_BYTES {
                    return Err(Failure::Job(format!(
                        "The artifacts are larger than {} uncompressed",
                        human(MAX_EXTRACTED_BYTES)
                    )));
                }
                // Permission bits as they are (a 0600 plan stays 0600), never setuid & co.
                tar.file(rel, md.mode() & 0o777, md.len(), md.mtime().max(0) as u64, &mut f)
                    .map_err(|e| fail(e, rel))?;
                counts.files += 1;
                counts.bytes += md.len();
            }
            EntryKind::Symlink(target) => {
                tar.symlink(rel, target, 0).map_err(|e| fail(e, rel))?;
                counts.links += 1;
            }
        }
    }
    let finish = || -> io::Result<File> {
        let capped = tar.finish()?.finish()?;
        let file = capped.inner.into_inner().map_err(|e| e.into_error())?;
        file.sync_all()?;
        Ok(file)
    };
    let file = finish().map_err(|e| fail(e, Path::new("the archive")))?;
    let size = file.metadata().map_err(|e| Failure::System(format!("reading the archive: {e}")))?.len();
    Ok((counts, size))
}

/// Opens `rel` under `root` for reading, one component at a time, none of them a link.
fn open_inside(root: &Path, rel: &Path) -> io::Result<File> {
    let mut dir: OwnedFd = File::open(root)?.into();
    let names: Vec<&OsStr> = rel
        .components()
        .map(|c| match c {
            Component::Normal(n) => Ok(n),
            _ => Err(io::Error::other("not a plain relative path")),
        })
        .collect::<io::Result<_>>()?;
    let (last, parents) = names.split_last().ok_or_else(|| io::Error::other("an empty path"))?;
    for name in parents {
        dir = openat(&dir, name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)?;
    }
    // O_NONBLOCK: a FIFO swapped in must not hang the open; the type is checked after.
    let fd = openat(&dir, last, libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)?;
    Ok(File::from(fd))
}

fn openat(dir: &OwnedFd, name: &OsStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    let c = CString::new(name.as_bytes()).map_err(|_| io::Error::other("a NUL in a file name"))?;
    // SAFETY: a valid directory descriptor and a NUL-terminated name.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), c.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just opened and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn plural(n: u64, one: &str) -> String {
    match (n, one) {
        (1, _) => format!("1 {one}"),
        (_, "directory") => format!("{n} directories"),
        _ => format!("{n} {one}s"),
    }
}

pub fn human(n: u64) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    format!("{v:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests;
