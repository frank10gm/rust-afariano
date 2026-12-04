use std::os::unix::fs::{PermissionsExt, symlink};

use super::*;

fn vars() -> Vec<(String, String)> {
    vec![
        ("CI_PROJECT_DIR".into(), "/builds/team/app".into()),
        ("OUT".into(), "dist".into()),
        ("UP".into(), "../secrets".into()),
    ]
}

#[test]
fn paths_are_normalized_and_kept_inside() {
    let n = |p: &str| normalize(p, &vars(), "/builds/team/app");
    assert_eq!(n("plan.tfplan").unwrap(), "plan.tfplan");
    assert_eq!(n("./out//a/").unwrap(), "out/a");
    assert_eq!(n("$OUT/*.js").unwrap(), "dist/*.js");
    assert_eq!(n("${OUT}/x").unwrap(), "dist/x");
    assert_eq!(n("$CI_PROJECT_DIR/dist").unwrap(), "dist");
    assert_eq!(n("${CI_PROJECT_DIR}").unwrap(), "");
    assert_eq!(n(".").unwrap(), "");
    assert_eq!(n("$$HOME").unwrap(), "$HOME");
    assert_eq!(n("x$UNKNOWN").unwrap(), "x");
    for bad in ["../x", "a/../../x", "/etc/passwd", "~/x", "$UP", "$UNKNOWN/x", "/builds/team/application/x"] {
        assert!(n(bad).is_err(), "{bad} was accepted");
    }
}

#[test]
fn upload_follows_when() {
    use ArtifactsWhen::*;
    use JobOutcome::*;
    assert!(wanted(OnSuccess, Success) && !wanted(OnSuccess, Failed));
    assert!(wanted(OnFailure, Failed) && !wanted(OnFailure, Success));
    assert!(wanted(Always, Success) && wanted(Always, Failed));
    assert!(!wanted(Always, Canceled) && !wanted(OnFailure, Canceled));
}

/// A project directory with a few files, and a directory outside it.
struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    outside: PathBuf,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    let outside = tmp.path().join("outside");
    for d in ["dist/js", "dist/css", "logs", "node_modules/x", "empty"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret"), "s3cret").unwrap();
    for (f, data) in [
        ("plan.tfplan", "plan"),
        ("dist/index.html", "<html>"),
        ("dist/js/app.js", "js"),
        ("dist/js/app.js.map", "map"),
        ("dist/css/app.css", "css"),
        ("logs/a.log", "a"),
        ("node_modules/x/y.json", "{}"),
    ] {
        std::fs::write(root.join(f), data).unwrap();
    }
    Fixture { _tmp: tmp, root, outside }
}

fn selected(root: &Path, include: &[&str], exclude: &[&str]) -> (Vec<String>, Vec<String>) {
    let inc: Vec<(String, String)> = include.iter().map(|s| (s.to_string(), s.to_string())).collect();
    let exc: Vec<String> = exclude.iter().map(|s| s.to_string()).collect();
    let sel = select(root, &inc, &exc).unwrap();
    let mut names: Vec<String> = sel
        .entries
        .iter()
        .map(|e| match &e.kind {
            EntryKind::Dir => format!("{}/", e.rel.display()),
            EntryKind::File => e.rel.display().to_string(),
            EntryKind::Symlink(t) => format!("{} -> {}", e.rel.display(), t.display()),
        })
        .collect();
    names.sort();
    (names, sel.warnings)
}

#[test]
fn collection_globs_and_excludes() {
    let f = fixture();
    let (names, warnings) = selected(&f.root, &["plan.tfplan"], &[]);
    assert_eq!(names, ["plan.tfplan"]);
    assert!(warnings.is_empty());

    // A directory brings everything below it.
    let (names, _) = selected(&f.root, &["dist"], &[]);
    assert_eq!(
        names,
        [
            "dist/",
            "dist/css/",
            "dist/css/app.css",
            "dist/index.html",
            "dist/js/",
            "dist/js/app.js",
            "dist/js/app.js.map"
        ]
    );
    // Excludes match each path on its own.
    let (names, _) = selected(&f.root, &["dist"], &["**/*.map", "dist/css"]);
    assert_eq!(names, ["dist/", "dist/css/app.css", "dist/index.html", "dist/js/", "dist/js/app.js"]);
    let (names, _) = selected(&f.root, &["dist/**/*.js", "*.tfplan"], &[]);
    assert_eq!(names, ["dist/js/app.js", "plan.tfplan"]);
    let (names, _) = selected(&f.root, &["{logs,empty}"], &[]);
    assert_eq!(names, ["empty/", "logs/", "logs/a.log"]);
    // The whole project directory.
    let (names, _) = selected(&f.root, &[""], &["node_modules/**", "node_modules"]);
    assert!(names.contains(&"plan.tfplan".to_string()) && names.contains(&"dist/js/app.js".to_string()));
    assert!(!names.iter().any(|n| n.starts_with("node_modules")), "{names:?}");
}

#[test]
fn missing_paths_warn_and_the_rest_is_collected() {
    let f = fixture();
    let (names, warnings) = selected(&f.root, &["plan.tfplan", "missing.txt", "out/*.json"], &[]);
    assert_eq!(names, ["plan.tfplan"]);
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[0].starts_with("missing.txt: no matching files"), "{warnings:?}");
    assert!(warnings[1].starts_with("out/*.json: no matching files"), "{warnings:?}");
    let (names, warnings) = selected(&f.root, &["nothing"], &[]);
    assert!(names.is_empty() && warnings.len() == 1);
}

#[test]
fn collection_never_follows_links() {
    let f = fixture();
    // A link to a directory outside, one to a file outside, one inside.
    symlink(&f.outside, f.root.join("dist/escape")).unwrap();
    symlink("../../outside/secret", f.root.join("dist/secret")).unwrap();
    symlink("index.html", f.root.join("dist/home.html")).unwrap();
    let (names, warnings) = selected(&f.root, &["dist"], &[]);
    assert!(names.contains(&"dist/home.html -> index.html".to_string()), "{names:?}");
    assert!(!names.iter().any(|n| n.contains("escape") || n.contains("secret")), "{names:?}");
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings.iter().all(|w| w.contains("leads out of the project directory")));
    // A glob does not look through a link to a directory either.
    let (names, _) = selected(&f.root, &["dist/escape/*"], &[]);
    assert!(names.is_empty(), "{names:?}");
}

#[test]
fn files_are_opened_without_following_links() {
    let f = fixture();
    symlink(&f.outside, f.root.join("via")).unwrap();
    symlink(f.outside.join("secret"), f.root.join("secret")).unwrap();
    assert!(open_inside(&f.root, Path::new("plan.tfplan")).is_ok());
    assert!(open_inside(&f.root, Path::new("dist/js/app.js")).is_ok());
    // A link as the file, or as a directory on the way (as if swapped in after the walk).
    assert!(open_inside(&f.root, Path::new("secret")).is_err());
    assert!(open_inside(&f.root, Path::new("via/secret")).is_err());
}

/// Archives `include` from `root` (as an upload would), returning the archive bytes.
fn build_from(root: &Path, include: &[&str], max_size: u64) -> Result<(Counts, Vec<u8>), Failure> {
    let inc: Vec<(String, String)> = include.iter().map(|s| (s.to_string(), s.to_string())).collect();
    let sel = select(root, &inc, &[]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("a.tar.gz");
    let (counts, size) = build(root, &sel.entries, &out, max_size)?;
    let data = std::fs::read(&out).unwrap();
    assert_eq!(data.len() as u64, size);
    Ok((counts, data))
}

#[test]
fn round_trip() {
    let f = fixture();
    std::fs::set_permissions(f.root.join("dist/js/app.js"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(f.root.join("plan.tfplan"), std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::set_permissions(f.root.join("dist/index.html"), std::fs::Permissions::from_mode(0o644)).unwrap();
    symlink("js/app.js", f.root.join("dist/main.js")).unwrap();
    let (counts, data) = build_from(&f.root, &["dist", "plan.tfplan", "empty"], 1 << 20).unwrap();
    assert_eq!(counts, Counts { files: 5, dirs: 4, links: 1, bytes: 4 + 6 + 2 + 3 + 3 });

    // The system's tar reads it.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.tar.gz"), &data).unwrap();
    let out = std::process::Command::new("tar").arg("-tzf").arg(dir.path().join("a.tar.gz")).output().unwrap();
    assert!(out.status.success());
    let list = String::from_utf8_lossy(&out.stdout);
    assert!(list.contains("dist/js/app.js") && list.contains("plan.tfplan") && list.contains("empty/"), "{list}");

    // Extracted into another project directory.
    let target = dir.path().join("next");
    std::fs::create_dir(&target).unwrap();
    let mut budget = Budget::default();
    let got = extract(GzDecoder::new(&data[..]), &target, &mut budget, &mut Vec::new()).unwrap();
    assert_eq!(got, counts);
    assert_eq!(std::fs::read_to_string(target.join("plan.tfplan")).unwrap(), "plan");
    assert_eq!(std::fs::read_to_string(target.join("dist/main.js")).unwrap(), "js");
    assert!(std::fs::symlink_metadata(target.join("dist/main.js")).unwrap().file_type().is_symlink());
    let mode = |p: &str| std::fs::metadata(target.join(p)).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode("dist/js/app.js"), 0o755);
    assert_eq!(mode("plan.tfplan"), 0o600, "a private file stays private");
    assert_eq!(mode("dist/index.html"), 0o644);
    assert!(target.join("empty").is_dir());
    assert_eq!(budget.entries, MAX_ENTRIES - 10);
    assert_eq!(budget.bytes, MAX_EXTRACTED_BYTES - counts.bytes);

    // Extracting again replaces the files.
    std::fs::write(target.join("plan.tfplan"), "changed").unwrap();
    extract(GzDecoder::new(&data[..]), &target, &mut Budget::default(), &mut Vec::new()).unwrap();
    assert_eq!(std::fs::read_to_string(target.join("plan.tfplan")).unwrap(), "plan");
}

#[test]
fn archives_over_the_limit_fail_the_job() {
    let f = fixture();
    // Pseudo-random data does not compress.
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let noise: Vec<u8> = (0..200_000)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect();
    std::fs::write(f.root.join("big.bin"), noise).unwrap();
    match build_from(&f.root, &["big.bin"], 64 * 1024) {
        Err(Failure::Job(m)) => assert!(m.contains("larger than the limit of 64.0 KiB"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert!(build_from(&f.root, &["big.bin"], 1 << 20).is_ok());
}

/// A gzip-compressed archive written by `build`.
fn tar_gz(build: impl FnOnce(&mut tarball::Writer<&mut Vec<u8>>)) -> Vec<u8> {
    let mut raw = Vec::new();
    let mut w = tarball::Writer::new(&mut raw);
    build(&mut w);
    w.finish().unwrap();
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&raw).unwrap();
    gz.finish().unwrap()
}

fn extract_err(data: &[u8], root: &Path) -> String {
    format!("{:#}", extract(GzDecoder::new(data), root, &mut Budget::default(), &mut Vec::new()).unwrap_err())
}

#[test]
fn extraction_stays_inside() {
    let f = fixture();
    let p = Path::new;
    let file = |path: &'static str| {
        tar_gz(move |w| {
            w.file(p(path), 0o644, 3, 0, &mut &b"bad"[..]).unwrap();
        })
    };
    for path in ["../outside/pwned", "dist/../../outside/pwned", "/tmp/pwned-by-artifacts"] {
        let err = extract_err(&file(path), &f.root);
        assert!(err.contains("leads out of the project directory"), "{path}: {err}");
    }
    assert!(!f.outside.join("pwned").exists());
    assert!(!Path::new("/tmp/pwned-by-artifacts").exists());

    // Links: absolute, or leading out (directly, or through another link in any order).
    let link = |entries: &'static [(&'static str, &'static str)]| {
        tar_gz(move |w| {
            for (path, target) in entries {
                w.symlink(p(path), p(target), 0).unwrap();
            }
        })
    };
    for entries in [
        &[("abs", "/etc/passwd")][..],
        &[("up", "../outside")][..],
        &[("dist/up", "../../outside/secret")][..],
        &[("here", "."), ("out", "here/..")][..],
        &[("out", "here/.."), ("here", ".")][..],
        &[("a", "b"), ("b", "a")][..],
    ] {
        let err = extract_err(&link(entries), &f.root);
        assert!(err.contains("symbolic link"), "{entries:?}: {err}");
        for (path, _) in entries {
            assert!(std::fs::symlink_metadata(f.root.join(path)).is_err(), "{path} was left behind");
        }
    }
    // Links inside are fine, also dangling ones.
    let inside = link(&[("dist/up", "../plan.tfplan"), ("later", "not/yet")]);
    extract(GzDecoder::new(&inside[..]), &f.root, &mut Budget::default(), &mut Vec::new()).unwrap();
    assert_eq!(std::fs::read_to_string(f.root.join("dist/up")).unwrap(), "plan");
}

#[test]
fn extraction_never_writes_through_links() {
    let f = fixture();
    let p = Path::new;
    // A link already in the project directory (from git, or an earlier archive).
    symlink(&f.outside, f.root.join("out")).unwrap();
    let data = tar_gz(|w| w.file(p("out/pwned"), 0o644, 3, 0, &mut &b"bad"[..]).unwrap());
    assert!(extract_err(&data, &f.root).contains("out: a symbolic link is in the way"));
    let data = tar_gz(|w| w.dir(p("out"), 0).unwrap());
    assert!(extract_err(&data, &f.root).contains("a symbolic link is in the way"));
    // A link to a file outside is replaced, not written through.
    symlink(f.outside.join("secret"), f.root.join("secret")).unwrap();
    let data = tar_gz(|w| w.file(p("secret"), 0o644, 3, 0, &mut &b"new"[..]).unwrap());
    extract(GzDecoder::new(&data[..]), &f.root, &mut Budget::default(), &mut Vec::new()).unwrap();
    assert_eq!(std::fs::read_to_string(f.outside.join("secret")).unwrap(), "s3cret");
    assert_eq!(std::fs::read_to_string(f.root.join("secret")).unwrap(), "new");
    // A link of the archive, then a file below it: the file goes first, into a real
    // directory, and the link cannot take that directory's place.
    let data = tar_gz(|w| {
        w.symlink(p("d"), &f.outside, 0).unwrap();
        w.file(p("d/pwned"), 0o644, 3, 0, &mut &b"bad"[..]).unwrap();
    });
    assert!(extract_err(&data, &f.root).contains("symbolic link"));
    assert!(!f.outside.join("pwned").exists());
    let _ = std::fs::remove_dir_all(f.root.join("d"));
    let data = tar_gz(|w| {
        w.symlink(p("d"), p("dist"), 0).unwrap();
        w.file(p("d/pwned"), 0o644, 3, 0, &mut &b"bad"[..]).unwrap();
    });
    assert!(extract_err(&data, &f.root).contains("d: a directory is in the way"));
    assert!(!f.root.join("dist/pwned").exists());
}

#[test]
fn extraction_refuses_special_files() {
    let f = fixture();
    for (kind, needle) in [(b'1', "hard links"), (b'3', "device"), (b'4', "device"), (b'6', "FIFO")] {
        let mut raw = tarball::raw_header(b"x", kind, 0o644, 0, 0, b"plan.tfplan").to_vec();
        raw.extend([0u8; 1024]);
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&raw).unwrap();
        let err = extract_err(&gz.finish().unwrap(), &f.root);
        assert!(err.contains(needle), "{}: {err}", kind as char);
        assert!(!f.root.join("x").exists());
    }
}

#[test]
fn extraction_limits() {
    let f = fixture();
    let p = Path::new;
    // A gzip bomb: 64 MiB of zeros, a few KiB compressed.
    let big = 64u64 << 20;
    let data = tar_gz(|w| w.file(p("zeros"), 0o644, big, 0, &mut io::repeat(0).take(big)).unwrap());
    assert!(data.len() < 1 << 20);
    let mut budget = Budget { bytes: 1 << 20, entries: 100 };
    let err = format!("{:#}", extract(GzDecoder::new(&data[..]), &f.root, &mut budget, &mut Vec::new()).unwrap_err());
    assert!(err.contains("once extracted"), "{err}");
    assert!(!f.root.join("zeros").exists(), "nothing is written past the limit");
    // The limit holds across archives.
    let size = 600u64 << 10;
    let small = tar_gz(|w| w.file(p("a"), 0o644, size, 0, &mut io::repeat(1).take(size)).unwrap());
    let mut budget = Budget { bytes: 1 << 20, entries: 100 };
    extract(GzDecoder::new(&small[..]), &f.root, &mut budget, &mut Vec::new()).unwrap();
    assert!(extract(GzDecoder::new(&small[..]), &f.root, &mut budget, &mut Vec::new()).is_err());
    // Entries.
    let many = tar_gz(|w| {
        for i in 0..20 {
            w.file(Path::new(&format!("many/{i}")), 0o644, 0, 0, &mut io::empty()).unwrap();
        }
    });
    let mut budget = Budget { bytes: 1 << 20, entries: 10 };
    let err = format!("{:#}", extract(GzDecoder::new(&many[..]), &f.root, &mut budget, &mut Vec::new()).unwrap_err());
    assert!(err.contains("more than"), "{err}");
    // Not gzip, not tar.
    assert!(extract(GzDecoder::new(&b"plain text"[..]), &f.root, &mut Budget::default(), &mut Vec::new()).is_err());
}

/// Hooks or a config in `.git` would run on the runner host at the next checkout.
#[test]
fn git_directories_are_off_limits() {
    let f = fixture();
    std::fs::create_dir_all(f.root.join(".git/hooks")).unwrap();
    std::fs::write(f.root.join(".git/config"), "[core]").unwrap();
    for path in [".git/hooks/post-checkout", ".GIT/config", "./.git/config", "sub/.git/hooks/pre-commit"] {
        let data = tar_gz(|w| w.file(Path::new(path), 0o755, 3, 0, &mut &b"bad"[..]).unwrap());
        let err = extract_err(&data, &f.root);
        assert!(err.contains("inside `.git`"), "{path}: {err}");
    }
    assert!(!f.root.join(".git/hooks/post-checkout").exists());
    assert_eq!(std::fs::read_to_string(f.root.join(".git/config")).unwrap(), "[core]");
    let data = tar_gz(|w| w.dir(Path::new(".git/hooks"), 0).unwrap());
    assert!(extract_err(&data, &f.root).contains("inside `.git`"));
    // Nor is it ever collected.
    let (names, _) = selected(&f.root, &[""], &[]);
    assert!(!names.iter().any(|n| n.starts_with(".git")), "{names:?}");
    let (names, _) = selected(&f.root, &[".git/config", "**/config"], &[]);
    assert!(names.is_empty(), "{names:?}");
}

#[test]
fn entries_without_a_name_count_and_are_refused() {
    let f = fixture();
    let data = tar_gz(|w| w.file(Path::new("./"), 0o644, 3, 0, &mut &b"bad"[..]).unwrap());
    assert!(extract_err(&data, &f.root).contains("without a name"));
    let data = tar_gz(|w| {
        for _ in 0..5 {
            w.dir(Path::new("./"), 0).unwrap();
        }
    });
    let mut budget = Budget { bytes: 1 << 20, entries: 3 };
    assert!(extract(GzDecoder::new(&data[..]), &f.root, &mut budget, &mut Vec::new()).is_err());
}

/// A link that was fine when its archive was extracted can lead out through a link of a
/// later one: all are checked again at the end.
#[test]
fn links_are_checked_again_across_archives() {
    let f = fixture();
    let p = Path::new;
    let mut created = Vec::new();
    let first = tar_gz(|w| w.symlink(p("x"), p("y/.."), 0).unwrap());
    let second = tar_gz(|w| w.symlink(p("y"), p("."), 0).unwrap());
    extract(GzDecoder::new(&first[..]), &f.root, &mut Budget::default(), &mut created).unwrap();
    assert_eq!(links_leading_out(&f.root, &created), None);
    extract(GzDecoder::new(&second[..]), &f.root, &mut Budget::default(), &mut created).unwrap();
    assert_eq!(created, [PathBuf::from("x"), PathBuf::from("y")]);
    assert_eq!(links_leading_out(&f.root, &created), Some(PathBuf::from("x")));
}

#[test]
fn leftovers_are_removed_without_following_links() {
    let f = fixture();
    let p = Path::new;
    let mut created = Vec::new();
    let data = tar_gz(|w| {
        w.file(p("out/plan.tfplan"), 0o600, 4, 0, &mut &b"plan"[..]).unwrap();
        w.symlink(p("out/current"), p("plan.tfplan"), 0).unwrap();
    });
    extract(GzDecoder::new(&data[..]), &f.root, &mut Budget::default(), &mut created).unwrap();
    // A job replaced a directory on the way with a link to elsewhere.
    std::fs::create_dir_all(f.outside.join("sub")).unwrap();
    std::fs::write(f.outside.join("sub/keep"), "keep").unwrap();
    symlink(f.outside.join("sub"), f.root.join("dist/sub")).unwrap();
    created.push(PathBuf::from("dist/sub/keep"));
    remove_leftovers(&f.root, &created);
    assert!(!f.root.join("out/plan.tfplan").exists());
    assert!(std::fs::symlink_metadata(f.root.join("out/current")).is_err());
    assert!(f.root.join("out").is_dir(), "directories stay");
    assert!(f.outside.join("sub/keep").exists());
}

#[test]
fn collection_limits() {
    let f = fixture();
    // A sparse file larger than a runner would extract is refused before it is read.
    let big = std::fs::File::create(f.root.join("sparse.img")).unwrap();
    big.set_len(MAX_EXTRACTED_BYTES + 1).unwrap();
    match build_from(&f.root, &["sparse.img"], 100 << 20) {
        Err(Failure::Job(m)) => assert!(m.contains("larger than 4.0 GiB uncompressed"), "{m}"),
        other => panic!("{other:?}"),
    }
    // Brace bombs are an error, not silently cut.
    let bomb = "{a,b}".repeat(10);
    assert!(select(&f.root, &[], std::slice::from_ref(&bomb)).unwrap_err().contains("more than 64"));
    // Warnings show the path as written, not what variables made of it.
    let sel = select(&f.root, &[("secret-value/x".into(), "$TOKEN_DIR/x".into())], &[]).unwrap();
    assert!(sel.warnings[0].starts_with("$TOKEN_DIR/x: no matching files"), "{:?}", sel.warnings);
}
