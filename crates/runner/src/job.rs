//! Runs one job: prepare → git → (services) → script → after_script → cleanup.

use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use rust_afariano_proto::{FailureReason, JobOutcome, JobResult, JobSpec, ServiceSpec};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::artifacts;
use crate::client::Client;
use crate::config::{Config, Executor, PullPolicy};
use crate::docker::{self, Docker};
use crate::git::{self, Checkout};
use crate::joblog::{JobLog, MIN_MASK_LEN, Masker};
use crate::proc::{self, Exit, Kill, Stop, Stopper};
use crate::script;

const AFTER_SCRIPT_TIMEOUT: Duration = Duration::from_secs(300);
const SERVICE_WAIT_SECS: u32 = 30;

/// Where `docker.extra_ca_file` is mounted in job and service containers: the
/// directory `update-ca-certificates` reads on Debian, Ubuntu and Alpine.
const EXTRA_CA_DIR: &str = "/usr/local/share/ca-certificates";
const EXTRA_CA_PATH: &str = "/usr/local/share/ca-certificates/rust-afariano-extra-ca.crt";

/// First line of every docker job script when `docker.extra_ca_file` is set: adds
/// the CA to the system store (curl, git, apk, apt, OpenSSL), quietly doing nothing
/// where the image cannot (no store, not root).
const EXTRA_CA_PRELUDE: &str = "update-ca-certificates >/dev/null 2>&1 || \
cat /usr/local/share/ca-certificates/rust-afariano-extra-ca.crt >> /etc/ssl/certs/ca-certificates.crt 2>/dev/null || true
";

/// First line of a docker job's main script: reads every directory of the project once.
/// Docker Desktop's file sharing (macOS, virtiofs; seen with 4.100 and 4.102) can go on
/// serving a directory entry from before the runner checked out again: after a job that
/// ran `pnpm install`, the next job's container found `scripts/` and `.gitlab/`, which the
/// checkout had deleted and written again, missing (`No such file or directory`) for as
/// long as one waited, while `apps/` was fine. Listing a directory makes the VM look again.
/// Quiet, and never fails the job (an image without `find`).
fn refresh_prelude(project_dir: &str) -> String {
    format!("find {} -xdev >/dev/null 2>&1 || true\n", script::shell_quote(project_dir))
}

/// Job script for `commands`, with the extra-CA prelude when the job needs it and, with
/// `refresh`, [`refresh_prelude`].
fn job_script(commands: &[String], project_dir: &str, extra_ca: bool, refresh: bool) -> String {
    let mut s = String::new();
    if refresh {
        s.push_str(&refresh_prelude(project_dir));
    }
    if extra_ca {
        s.push_str(EXTRA_CA_PRELUDE);
    }
    s.push_str(&script::generate(commands, project_dir));
    s
}

/// What the runner knows about itself.
#[derive(Debug, Clone)]
pub struct RunnerMeta {
    pub name: String,
    pub tags: Vec<String>,
}

/// Masker for the job's masked variables.
pub fn masker_for(spec: &JobSpec) -> Masker {
    Masker::new(spec.variables.iter().filter(|v| v.masked).map(|v| v.value.as_str()))
}

pub fn write_file(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let _ = std::fs::remove_file(path);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    f.write_all(data)?;
    // The umask may have narrowed the mode.
    f.set_permissions(std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    write_file(path, data, 0o600)
}

pub(crate) fn create_dir(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(mode)
        .create(path)
        .with_context(|| format!("creating {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// `namespace/name` with plain components only.
fn check_project_path(p: &str) -> Result<()> {
    let path = Path::new(p);
    if p.is_empty() || path.is_absolute() || !path.components().all(|c| matches!(c, Component::Normal(_))) {
        bail!("invalid project path {p:?}");
    }
    Ok(())
}

fn valid_var_name(k: &str) -> bool {
    !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') && !k.as_bytes()[0].is_ascii_digit()
}

fn set_var(vars: &mut Vec<(String, String)>, k: &str, v: impl Into<String>) {
    vars.retain(|(key, _)| key != k);
    vars.push((k.to_string(), v.into()));
}

/// Where things live, as seen by the job (container or host paths).
struct Paths {
    project_host: PathBuf,
    tmp_host: PathBuf,
    project: String,
    builds: String,
    files: String,
}

pub struct Ctx<'a> {
    pub cfg: &'a Config,
    pub meta: &'a RunnerMeta,
    pub docker: &'a Docker,
    pub slot: usize,
    /// The server, for artifacts (`None` in `exec-local`).
    pub client: Option<&'a Client>,
}

/// Run the job; never panics on job errors, everything ends up in the result
/// and the log.
pub async fn execute(
    ctx: &Ctx<'_>,
    spec: &JobSpec,
    log: &JobLog,
    cancel: CancellationToken,
    local_dir: Option<PathBuf>,
) -> JobResult {
    let stopper = Stopper::new(cancel, Duration::from_secs(spec.timeout_secs.max(1)));
    let exec = ctx.cfg.executor;
    log.line(&format!("\x1b[1mRunning with rust-afariano-runner {}\x1b[0;m", env!("CARGO_PKG_VERSION")));
    log.line(&format!("  on {} ({})", ctx.meta.name, crate::platform()));
    log.step(&format!("Preparing the \"{}\" executor", exec.as_str()));

    let (tmp, private) = match tmp_dir(ctx, spec) {
        Ok(t) => t,
        Err(e) => return system_failure(log, &e),
    };
    let mut cleanup = Cleanup::new(ctx.docker, spec.id, &tmp, &private);
    let result = run_steps(ctx, spec, log, &stopper, local_dir, (&tmp, &private), &mut cleanup).await;
    log.step("Cleaning up project directory and file based variables");
    cleanup.run(exec).await;

    let result = match result {
        Ok(r) => r,
        Err(e) => system_failure(log, &e),
    };
    match (result.outcome, result.failure_reason) {
        (JobOutcome::Success, _) => log.success("Job succeeded"),
        (JobOutcome::Canceled, _) => log.error("Job canceled"),
        (JobOutcome::Failed, Some(FailureReason::JobTimeout)) => {
            log.error(&format!("Job failed: execution took longer than {}", human_duration(spec.timeout_secs)))
        }
        (JobOutcome::Failed, _) => match result.exit_code {
            Some(c) => log.error(&format!("Job failed: exit code {c}")),
            None => log.error("Job failed"),
        },
    }
    result
}

/// Removes what jobs interrupted by a crash or a kill left in `<builds>/tmp` (file
/// variables, downloaded artifact archives). At startup, before any job runs.
pub fn clean_tmp(cfg: &Config) {
    let root = cfg.builds_dir().join("tmp");
    let Ok(entries) = std::fs::read_dir(&root) else { return };
    for e in entries.flatten() {
        if e.file_name().to_string_lossy().contains("-job-") {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// The job's temporary directory (mounted in its containers) and one for the runner
/// only (artifact archives), next to it.
fn tmp_dir(ctx: &Ctx<'_>, spec: &JobSpec) -> Result<(PathBuf, PathBuf)> {
    let root = ctx.cfg.builds_dir().join("tmp");
    // Other host users must not reach file variables.
    create_dir(&root, 0o700)?;
    let tmp = root.join(format!("{}-job-{}", ctx.slot, spec.id));
    let private = root.join(format!("{}-job-{}-private", ctx.slot, spec.id));
    for dir in [&tmp, &private] {
        if dir.exists() {
            std::fs::remove_dir_all(dir)?;
        }
    }
    // Readable inside containers that run as another user.
    create_dir(&tmp, 0o755)?;
    create_dir(&tmp.join("files"), 0o755)?;
    create_dir(&private, 0o700)?;
    Ok((tmp, private))
}

/// The result of a job stopped by its artifacts (and the reason in the log).
fn artifacts_failure(log: &JobLog, failure: artifacts::Failure) -> JobResult {
    let (reason, message) = match failure {
        artifacts::Failure::Stopped(stop) => return stopped(stop),
        artifacts::Failure::Job(m) => (FailureReason::ScriptFailure, m),
        artifacts::Failure::System(m) => (FailureReason::RunnerSystemFailure, m),
        artifacts::Failure::Missing(m) => (FailureReason::MissingDependencyFailure, m),
    };
    log.error(&message);
    JobResult { outcome: JobOutcome::Failed, exit_code: None, failure_reason: Some(reason) }
}

fn system_failure(log: &JobLog, e: &anyhow::Error) -> JobResult {
    log.error(&format!("{e:#}"));
    JobResult { outcome: JobOutcome::Failed, exit_code: None, failure_reason: Some(FailureReason::RunnerSystemFailure) }
}

fn stopped(stop: Stop) -> JobResult {
    match stop {
        Stop::Cancel => JobResult { outcome: JobOutcome::Canceled, exit_code: None, failure_reason: None },
        Stop::Timeout => {
            JobResult { outcome: JobOutcome::Failed, exit_code: None, failure_reason: Some(FailureReason::JobTimeout) }
        }
    }
}

fn from_exit(exit: Exit) -> JobResult {
    if let Some(stop) = exit.stopped {
        return stopped(stop);
    }
    match exit.code {
        Some(0) => JobResult { outcome: JobOutcome::Success, exit_code: Some(0), failure_reason: None },
        code => JobResult {
            outcome: JobOutcome::Failed,
            exit_code: code,
            failure_reason: Some(FailureReason::ScriptFailure),
        },
    }
}

async fn run_steps(
    ctx: &Ctx<'_>,
    spec: &JobSpec,
    log: &JobLog,
    stopper: &Stopper,
    local_dir: Option<PathBuf>,
    (tmp, private): (&Path, &Path),
    cleanup: &mut Cleanup<'_>,
) -> Result<JobResult> {
    check_project_path(&spec.project_path)?;
    let exec = ctx.cfg.executor;
    let builds_root = ctx.cfg.builds_dir();
    let slot_dir = builds_root.join(ctx.slot.to_string());
    let local = local_dir.is_some();
    let project_host = match local_dir {
        Some(d) => std::fs::canonicalize(&d).with_context(|| format!("--dir {}", d.display()))?,
        None => slot_dir.join(&spec.project_path),
    };
    let paths = match exec {
        Executor::Docker => Paths {
            project: format!("/builds/{}", spec.project_path),
            builds: "/builds".into(),
            files: "/rust-afariano/files".into(),
            project_host,
            tmp_host: tmp.to_path_buf(),
        },
        Executor::Shell => Paths {
            project: project_host.display().to_string(),
            builds: slot_dir.display().to_string(),
            files: tmp.join("files").display().to_string(),
            project_host,
            tmp_host: tmp.to_path_buf(),
        },
    };

    // Variables: file variables become files; runner variables last.
    let mut vars: Vec<(String, String)> = Vec::new();
    let mut plain: Vec<(String, String)> = Vec::new();
    for v in &spec.variables {
        if !valid_var_name(&v.key) {
            log.warn(&format!("skipping variable with invalid name {:?}", v.key));
            continue;
        }
        if v.masked && v.value.len() < MIN_MASK_LEN && !v.value.is_empty() {
            log.warn(&format!("variable {} is too short to be masked", v.key));
        }
        if v.file {
            write_file(&tmp.join("files").join(&v.key), v.value.as_bytes(), 0o644)?;
            set_var(&mut vars, &v.key, format!("{}/{}", paths.files, v.key));
        } else {
            set_var(&mut vars, &v.key, v.value.clone());
            set_var(&mut plain, &v.key, v.value.clone());
        }
    }
    set_var(&mut vars, "CI_PROJECT_DIR", paths.project.clone());
    set_var(&mut vars, "CI_BUILDS_DIR", paths.builds.clone());
    set_var(&mut vars, "CI_SERVER", "yes");
    set_var(&mut vars, "CI_RUNNER_DESCRIPTION", ctx.meta.name.clone());
    set_var(&mut vars, "CI_RUNNER_TAGS", serde_json::to_string(&ctx.meta.tags).unwrap_or_default());
    set_var(&mut vars, "CI_RUNNER_VERSION", env!("CARGO_PKG_VERSION"));
    set_var(&mut vars, "CI_RUNNER_EXECUTABLE_ARCH", crate::platform());
    match exec {
        Executor::Docker => set_var(&mut vars, "CI_DISPOSABLE_ENVIRONMENT", "true"),
        Executor::Shell => set_var(&mut vars, "CI_SHARED_ENVIRONMENT", "true"),
    }
    let extra_ca = exec == Executor::Docker && ctx.cfg.docker.extra_ca_file.is_some();
    if extra_ca {
        // Node reads only its bundled roots plus this file; Go programs (dockerd in
        // docker:dind) add SSL_CERT_DIR to the system roots. A job's own value wins.
        for (k, v) in [("NODE_EXTRA_CA_CERTS", EXTRA_CA_PATH), ("SSL_CERT_DIR", EXTRA_CA_DIR)] {
            if !vars.iter().any(|(key, _)| key == k) {
                set_var(&mut vars, k, v);
            }
        }
    }

    let main: Vec<String> = spec.before_script.iter().chain(spec.script.iter()).cloned().collect();
    // The host's checkout (and artifacts) changed the project directory since a container
    // last looked: refresh before the job's commands. after_script follows with nothing
    // changed by the host in between.
    let refresh = exec == Executor::Docker;
    write_file(&tmp.join("script.sh"), job_script(&main, &paths.project, extra_ca, refresh).as_bytes(), 0o644)?;
    if !spec.after_script.is_empty() {
        let after = job_script(&spec.after_script, &paths.project, extra_ca, false);
        write_file(&tmp.join("after.sh"), after.as_bytes(), 0o644)?;
    }

    // Docker: start pulling and services before the checkout? GitLab pulls
    // first; so do we, so a bad image fails before any git work.
    let mut docker_job = None;
    if exec == Executor::Docker {
        let image = spec.image.as_ref().map(|i| i.name.clone()).unwrap_or_else(|| ctx.cfg.docker.default_image.clone());
        log.line(&format!("Using docker image {image}"));
        ctx.docker.ensure_image(&image, ctx.cfg.docker.pull_policy, log).await?;
        docker_job = Some(DockerJob::new(ctx, spec, &paths, image));
    }

    log.step("Getting source from Git repository");
    // Whose the slot's checkout of this project is, noted outside it (not for `--dir`).
    let record = (!local).then(|| git::record_path(&builds_root, ctx.slot, &spec.project_path));
    match git::checkout(spec, &paths.project_host, tmp, &plain, log, stopper, record.as_deref()).await? {
        Checkout::Done => {}
        Checkout::Stopped(stop) => return Ok(stopped(stop)),
    }
    if let Some(stop) = stopper.check() {
        return Ok(stopped(stop));
    }

    // Before services start: nothing else writes to the project directory meanwhile.
    cleanup.project = Some(paths.project_host.clone());
    if !spec.dependencies.is_empty() {
        log.step("Downloading artifacts");
        let downloaded = artifacts::download_all(
            ctx.client,
            spec,
            &paths.project_host,
            private,
            log,
            stopper,
            &mut cleanup.leftovers,
        )
        .await;
        if let Err(f) = downloaded {
            return Ok(artifacts_failure(log, f));
        }
    }

    let result = match &docker_job {
        Some(dj) => {
            if let Err(stop) = dj.start_services(log, &vars, stopper, cleanup).await? {
                return Ok(stopped(stop));
            }
            log.step("Executing \"step_script\" stage of the job script");
            from_exit(dj.run_script("script.sh", "", &vars, log, stopper, cleanup).await?)
        }
        None => {
            log.step("Executing \"step_script\" stage of the job script");
            from_exit(run_shell(ctx.cfg, &paths, "script.sh", &vars, log, stopper).await?)
        }
    };

    if !spec.after_script.is_empty() {
        log.step("Running after_script");
        let status = match result.outcome {
            JobOutcome::Success => "success",
            JobOutcome::Failed => "failed",
            JobOutcome::Canceled => "canceled",
        };
        let mut after_vars = vars.clone();
        set_var(&mut after_vars, "CI_JOB_STATUS", status);
        let after_stop = Stopper::new(CancellationToken::new(), AFTER_SCRIPT_TIMEOUT);
        let exit = match &docker_job {
            Some(dj) => dj.run_script("after.sh", "-after", &after_vars, log, &after_stop, cleanup).await,
            None => run_shell(ctx.cfg, &paths, "after.sh", &after_vars, log, &after_stop).await,
        };
        match exit {
            Ok(e) if e.stopped == Some(Stop::Timeout) => log.warn("after_script timed out"),
            Ok(e) if e.code != Some(0) => log.warn(&format!("after_script failed (exit {:?}); ignored", e.code)),
            Ok(_) => {}
            Err(e) => log.warn(&format!("after_script could not run: {e:#}")),
        }
    }

    if let Some(art) = &spec.artifacts
        && artifacts::wanted(art.when, result.outcome)
    {
        log.step(match result.outcome {
            JobOutcome::Success => "Uploading artifacts for successful job",
            _ => "Uploading artifacts for failed job",
        });
        if docker_job.is_some() {
            // Services still run with the project directory mounted: nothing may change
            // it while it is read.
            ctx.docker.remove_job_containers(&cleanup.label).await;
        }
        let project = artifacts::Project { host: &paths.project_host, in_job: &paths.project, vars: &vars, private };
        let uploaded =
            artifacts::upload(ctx.client, spec, art, &project, log, stopper.cancel.clone(), &mut cleanup.leftovers)
                .await;
        if let Err(f) = uploaded {
            // An earlier failure stays the job's result.
            if result.outcome == JobOutcome::Success {
                return Ok(artifacts_failure(log, f));
            }
            match f {
                artifacts::Failure::Job(m) | artifacts::Failure::System(m) | artifacts::Failure::Missing(m) => {
                    log.error(&m)
                }
                artifacts::Failure::Stopped(_) => log.error("Uploading the artifacts was canceled"),
            }
        }
    }
    Ok(result)
}

async fn run_shell(
    cfg: &Config,
    paths: &Paths,
    script_name: &str,
    vars: &[(String, String)],
    log: &JobLog,
    stopper: &Stopper,
) -> Result<Exit> {
    let shell =
        cfg.shell.shell.clone().unwrap_or_else(|| if which("bash").is_some() { "bash".into() } else { "sh".into() });
    let mut cmd = Command::new(&shell);
    cmd.arg(paths.tmp_host.join(script_name)).current_dir(&paths.project_host).envs(vars.iter().map(|(k, v)| (k, v)));
    proc::run_logged(cmd, log, stopper, Kill::ProcessGroup).await
}

pub fn which(bin: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(bin))
        .find(|p| std::fs::metadata(p).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false))
}

/// `--entrypoint` flags and the command prefix for an entrypoint override.
fn entrypoint_args(ep: &Option<Vec<String>>) -> (Vec<String>, Vec<String>) {
    match ep {
        None => (vec![], vec![]),
        Some(v) if v.iter().all(|s| s.is_empty()) => (vec!["--entrypoint".into(), String::new()], vec![]),
        Some(v) => (vec!["--entrypoint".into(), v[0].clone()], v[1..].to_vec()),
    }
}

/// Container name, spec and variables of a started service.
type StartedService<'s> = (String, &'s ServiceSpec, Vec<(String, String)>);

struct DockerJob<'a> {
    ctx: &'a Ctx<'a>,
    spec: &'a JobSpec,
    image: String,
    base: String,
    label: String,
    network: String,
    /// `-v` arguments shared by the job and its services.
    mounts: Vec<String>,
    volumes: Vec<String>,
    tmp_host: PathBuf,
    workdir: String,
}

impl<'a> DockerJob<'a> {
    fn new(ctx: &'a Ctx<'a>, spec: &'a JobSpec, paths: &Paths, image: String) -> Self {
        let base = format!("rust-afariano-job-{}", spec.id);
        let mut mounts = Vec::new();
        let mut volumes = Vec::new();
        for (n, v) in ctx.cfg.docker.volumes.iter().enumerate() {
            if v.starts_with('/') && v.contains(':') {
                // host:container[:mode] bind mount
                mounts.push(v.clone());
            } else {
                let name = format!("{base}-v{n}");
                mounts.push(format!("{name}:{v}"));
                volumes.push(name);
            }
        }
        if let Some(ca) = &ctx.cfg.docker.extra_ca_file {
            mounts.push(format!("{}:{EXTRA_CA_PATH}:ro", ca.display()));
        }
        mounts.push(format!("{}:{}", paths.project_host.display(), paths.project));
        Self {
            ctx,
            spec,
            image,
            label: format!("rust-afariano.job={}", spec.id),
            network: base.clone(),
            base,
            mounts,
            volumes,
            tmp_host: paths.tmp_host.clone(),
            workdir: paths.project.clone(),
        }
    }

    fn common_args(&self) -> Vec<String> {
        let mut a = vec!["--network".to_string(), self.network.clone(), "--label".to_string(), self.label.clone()];
        if self.ctx.cfg.docker.privileged {
            a.push("--privileged".into());
        }
        for m in &self.mounts {
            a.push("-v".into());
            a.push(m.clone());
        }
        a
    }

    async fn start_services(
        &self,
        log: &JobLog,
        vars: &[(String, String)],
        stopper: &Stopper,
        cleanup: &mut Cleanup<'_>,
    ) -> Result<Result<(), Stop>> {
        let docker = self.ctx.docker;
        docker.create_network(&self.network, &self.label).await?;
        cleanup.network = Some(self.network.clone());
        cleanup.volumes = self.volumes.clone();

        let mut started: Vec<StartedService<'_>> = Vec::new();
        for (i, svc) in self.spec.services.iter().enumerate() {
            log.line(&format!("Starting service {} ...", svc.name));
            docker.ensure_image(&svc.name, self.ctx.cfg.docker.pull_policy, log).await?;
            let mut aliases = docker::derive_aliases(&svc.name);
            for a in svc.aliases.iter().flat_map(|a| docker::split_aliases(a)) {
                if !aliases.contains(&a) {
                    aliases.push(a);
                }
            }
            let mut svc_vars = vars.to_vec();
            for v in &svc.variables {
                set_var(&mut svc_vars, &v.key, v.value.clone());
            }
            let name = format!("{}-svc-{i}", self.base);
            let env = docker::env_args(&svc_vars, &self.tmp_host.join(format!("env-svc-{i}")))?;
            let (ep_flags, cmd_prefix) = entrypoint_args(&svc.entrypoint);
            let mut cmd = docker.cmd();
            cmd.args(["run", "-d", "--name", &name]).args(self.common_args());
            for a in &aliases {
                cmd.args(["--network-alias", a]);
            }
            cmd.args(&env.args).args(&ep_flags).arg(&svc.name).args(&cmd_prefix);
            if let Some(c) = &svc.command {
                cmd.args(c);
            }
            cmd.envs(env.cli_env.iter().map(|(k, v)| (k, v)));
            proc::capture(cmd).await.with_context(|| format!("starting service {}", svc.name))?;
            started.push((name, svc, svc_vars));
        }

        if started.is_empty() {
            return Ok(Ok(()));
        }
        log.line(&format!("Waiting for services to be up and running (timeout {SERVICE_WAIT_SECS} seconds)..."));
        let helper = &self.ctx.cfg.docker.helper_image;
        let helper_ok = match self.ctx.cfg.docker.pull_policy {
            PullPolicy::Never => docker.image_exists(helper).await,
            _ => {
                if docker.image_exists(helper).await {
                    true
                } else {
                    let mut c = docker.cmd();
                    c.args(["pull", "--quiet", helper]);
                    proc::capture(c).await.is_ok()
                }
            }
        };
        if !helper_ok {
            log.warn(&format!("helper image {helper} unavailable; not waiting for services"));
            return Ok(Ok(()));
        }
        for (name, svc, svc_vars) in &started {
            let ports: Vec<u16> =
                match svc_vars.iter().find(|(k, _)| k == "HEALTHCHECK_TCP_PORT").and_then(|(_, v)| v.parse().ok()) {
                    Some(p) => vec![p],
                    None => docker.exposed_ports(&svc.name).await,
                };
            if ports.is_empty() {
                continue;
            }
            let list = ports.iter().map(u16::to_string).collect::<Vec<_>>().join(" ");
            let probe = format!(
                "for i in $(seq 1 {SERVICE_WAIT_SECS}); do for p in {list}; do nc -z -w 1 {name} $p && exit 0; done; sleep 1; done; exit 1"
            );
            let mut c = docker.cmd();
            c.args(["run", "--rm", "--network", &self.network, "--label", &self.label])
                .arg(helper)
                .args(["sh", "-c", &probe]);
            let ok = tokio::select! {
                r = proc::capture(c) => r.is_ok(),
                stop = stopper.wait() => return Ok(Err(stop)),
            };
            if !ok {
                log.warn(&format!(
                    "Service {} probably didn't start properly: no TCP port of {list} answered within {SERVICE_WAIT_SECS}s",
                    svc.name
                ));
                if !docker.is_running(name).await {
                    log.warn(&format!("Service {} is not running. Its last log lines:", svc.name));
                }
                log.write(docker.logs_tail(name, 30).await.as_bytes());
            }
        }
        Ok(Ok(()))
    }

    async fn run_script(
        &self,
        script_name: &str,
        suffix: &str,
        vars: &[(String, String)],
        log: &JobLog,
        stopper: &Stopper,
        cleanup: &mut Cleanup<'_>,
    ) -> Result<Exit> {
        let docker = self.ctx.docker;
        let name = format!("{}{suffix}", self.base);
        let env = docker::env_args(vars, &self.tmp_host.join(format!("env-job{suffix}")))?;
        let image_ep = self.spec.image.as_ref().and_then(|i| i.entrypoint.clone());
        let (ep_flags, cmd_prefix) = entrypoint_args(&image_ep);
        let mut cmd = docker.cmd();
        cmd.args(["run", "--name", &name])
            .args(self.common_args())
            .arg("-v")
            .arg(format!("{}:/rust-afariano", self.tmp_host.display()))
            .args(["-w", &self.workdir])
            .args(&env.args)
            .args(&ep_flags)
            .arg(&self.image)
            .args(&cmd_prefix)
            .args(["sh", "-c", script::DETECT_SHELL])
            .arg(format!("/rust-afariano/{script_name}"))
            .envs(env.cli_env.iter().map(|(k, v)| (k, v)));
        // A network must exist even without services.
        if cleanup.network.is_none() {
            docker.create_network(&self.network, &self.label).await?;
            cleanup.network = Some(self.network.clone());
            cleanup.volumes = self.volumes.clone();
        }
        let exit =
            proc::run_logged(cmd, log, stopper, Kill::Container { docker: docker.clone(), name: name.clone() }).await?;
        docker.remove_container(&name).await;
        Ok(exit)
    }
}

/// Everything a job leaves behind, removed whatever happened.
struct Cleanup<'a> {
    docker: &'a Docker,
    label: String,
    network: Option<String>,
    volumes: Vec<String>,
    tmp: PathBuf,
    private: PathBuf,
    /// The project directory, once known, and the artifact files to remove from it.
    project: Option<PathBuf>,
    leftovers: Vec<PathBuf>,
}

impl<'a> Cleanup<'a> {
    fn new(docker: &'a Docker, job_id: i64, tmp: &Path, private: &Path) -> Self {
        Self {
            docker,
            label: format!("rust-afariano.job={job_id}"),
            network: None,
            volumes: Vec::new(),
            tmp: tmp.to_path_buf(),
            private: private.to_path_buf(),
            project: None,
            leftovers: Vec::new(),
        }
    }

    async fn run(&mut self, exec: Executor) {
        if exec == Executor::Docker {
            self.docker.remove_job_containers(&self.label).await;
            if let Some(n) = self.network.take() {
                self.docker.remove_network(&n).await;
            }
            for v in self.volumes.drain(..) {
                self.docker.remove_volume(&v).await;
            }
        }
        // After the containers are gone: nothing changes the directory meanwhile.
        if let Some(project) = &self.project {
            artifacts::remove_leftovers(project, &std::mem::take(&mut self.leftovers));
        }
        let _ = std::fs::remove_dir_all(&self.tmp);
        let _ = std::fs::remove_dir_all(&self.private);
    }
}

pub fn human_duration(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs % 3600 / 60, secs % 60);
    let mut parts = Vec::new();
    if h > 0 {
        parts.push(format!("{h}h"));
    }
    if m > 0 {
        parts.push(format!("{m}m"));
    }
    if s > 0 || parts.is_empty() {
        parts.push(format!("{s}s"));
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_path_validation() {
        assert!(check_project_path("team/website").is_ok());
        assert!(check_project_path("../etc").is_err());
        assert!(check_project_path("/abs").is_err());
        assert!(check_project_path("a/../b").is_err());
        assert!(check_project_path("").is_err());
    }

    #[test]
    fn var_names() {
        assert!(valid_var_name("CI_JOB_ID"));
        assert!(valid_var_name("_x1"));
        assert!(!valid_var_name("1abc"));
        assert!(!valid_var_name("A-B"));
        assert!(!valid_var_name(""));
    }

    #[test]
    fn entrypoints() {
        assert_eq!(entrypoint_args(&None), (vec![], vec![]));
        assert_eq!(entrypoint_args(&Some(vec![])), (vec!["--entrypoint".to_string(), String::new()], vec![]));
        assert_eq!(
            entrypoint_args(&Some(vec![String::new()])),
            (vec!["--entrypoint".to_string(), String::new()], vec![])
        );
        assert_eq!(
            entrypoint_args(&Some(vec!["/bin/sh".into(), "-c".into()])),
            (vec!["--entrypoint".to_string(), "/bin/sh".to_string()], vec!["-c".to_string()])
        );
    }

    #[test]
    fn durations() {
        assert_eq!(human_duration(1800), "30m");
        assert_eq!(human_duration(5400), "1h 30m");
        assert_eq!(human_duration(0), "0s");
    }

    #[test]
    fn extra_ca_prelude_never_fails_the_job() {
        let cmds = vec!["echo ran".to_string()];
        let plain = job_script(&cmds, "/", false, false);
        assert!(!plain.contains("update-ca-certificates"));
        let with_ca = job_script(&cmds, "/", true, false);
        assert!(with_ca.starts_with("update-ca-certificates"));
        assert!(with_ca.contains(EXTRA_CA_PATH));
        // Here neither update-ca-certificates nor a writable system bundle exist
        // (macOS, or Linux without root): the job still runs.
        let out = std::process::Command::new("sh").arg("-c").arg(&with_ca).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(String::from_utf8_lossy(&out.stdout).contains("ran"));
    }

    #[test]
    fn refresh_prelude_lists_the_project_quietly_first() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("it's here/scripts")).unwrap();
        let project = dir.path().join("it's here").display().to_string();
        let cmds = vec!["echo ran".to_string()];
        assert!(!job_script(&cmds, &project, true, false).contains("find "));
        let script = job_script(&cmds, &project, true, true);
        assert!(script.starts_with(&format!("find {} -xdev", script::shell_quote(&project))), "{script}");
        assert!(script.find("find ").unwrap() < script.find("update-ca-certificates").unwrap());
        let out = std::process::Command::new("sh").arg("-c").arg(&script).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout).lines().last(), Some("ran"), "find printed nothing");
        // A missing directory (or no `find`) does not stop the job before `cd` reports it.
        let gone = job_script(&cmds, "/nonexistent/project", false, true);
        let out = std::process::Command::new("sh").arg("-c").arg(&gone).output().unwrap();
        assert!(!out.status.success());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("find"), "{}", String::from_utf8_lossy(&out.stderr));
    }
}
