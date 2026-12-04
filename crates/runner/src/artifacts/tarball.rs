//! The tar format, just as much as artifacts need: regular files, directories and
//! symbolic links, with GNU long names (`L`, `K`) and pax `path` / `linkpath` records.
//!
//! Written by hand rather than with a crate so that reading has hard limits everywhere:
//! a long name or pax header is read only up to a few KiB, every other entry type
//! (hard links, devices, FIFOs, sparse files) is refused, and nothing in an archive
//! makes the reader allocate more than [`MAX_META`] bytes.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

const BLOCK: usize = 512;
/// Largest GNU long name or link target.
const MAX_NAME: u64 = 4096;
/// Largest pax header (or pax global header, skipped).
const MAX_META: u64 = 64 * 1024;
/// All long names and pax headers of one archive together, their header blocks included.
const MAX_META_TOTAL: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// `mode`: the permission bits (`0o777` at most).
    File {
        size: u64,
        mode: u32,
    },
    Dir,
    Symlink(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub path: PathBuf,
    pub kind: Kind,
}

// ---------------------------------------------------------------------------
// writing

pub struct Writer<W: Write> {
    out: W,
}

impl<W: Write> Writer<W> {
    pub fn new(out: W) -> Self {
        Self { out }
    }

    pub fn dir(&mut self, path: &Path, mtime: u64) -> io::Result<()> {
        let mut name = path.as_os_str().as_bytes().to_vec();
        name.push(b'/');
        self.header(&name, b'5', 0o755, 0, mtime, b"")
    }

    pub fn file(&mut self, path: &Path, mode: u32, size: u64, mtime: u64, data: &mut impl Read) -> io::Result<()> {
        self.header(path.as_os_str().as_bytes(), b'0', mode & 0o777, size, mtime, b"")?;
        let copied = io::copy(&mut data.take(size), &mut self.out)?;
        if copied != size {
            return Err(io::Error::other(format!("{} changed while it was archived", path.display())));
        }
        self.pad(size)
    }

    pub fn symlink(&mut self, path: &Path, target: &Path, mtime: u64) -> io::Result<()> {
        self.header(path.as_os_str().as_bytes(), b'2', 0o777, 0, mtime, target.as_os_str().as_bytes())
    }

    /// The two zero blocks that end an archive; returns the writer.
    pub fn finish(mut self) -> io::Result<W> {
        self.out.write_all(&[0u8; BLOCK * 2])?;
        Ok(self.out)
    }

    fn pad(&mut self, size: u64) -> io::Result<()> {
        let rest = (BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64;
        self.out.write_all(&vec![0u8; rest as usize])
    }

    /// One entry's header, preceded by GNU `L` / `K` entries when the name or the link
    /// target does not fit (as GNU tar writes them).
    fn header(&mut self, name: &[u8], kind: u8, mode: u32, size: u64, mtime: u64, link: &[u8]) -> io::Result<()> {
        if link.len() > 100 {
            self.long(b'K', link)?;
        }
        if name.len() > 100 {
            self.long(b'L', name)?;
        }
        let block = raw_header(&name[..name.len().min(100)], kind, mode, size, mtime, &link[..link.len().min(100)]);
        self.out.write_all(&block)
    }

    fn long(&mut self, kind: u8, value: &[u8]) -> io::Result<()> {
        let mut data = value.to_vec();
        data.push(0);
        self.out.write_all(&raw_header(b"././@LongLink", kind, 0o644, data.len() as u64, 0, b""))?;
        self.out.write_all(&data)?;
        self.pad(data.len() as u64)
    }
}

/// A GNU tar header block (also used by tests to build hostile archives).
pub fn raw_header(name: &[u8], kind: u8, mode: u32, size: u64, mtime: u64, link: &[u8]) -> [u8; BLOCK] {
    let mut h = [0u8; BLOCK];
    h[..name.len().min(100)].copy_from_slice(&name[..name.len().min(100)]);
    octal(&mut h[100..108], u64::from(mode));
    octal(&mut h[108..116], 0); // uid
    octal(&mut h[116..124], 0); // gid
    octal(&mut h[124..136], size);
    octal(&mut h[136..148], mtime);
    h[156] = kind;
    h[157..157 + link.len().min(100)].copy_from_slice(&link[..link.len().min(100)]);
    h[257..265].copy_from_slice(b"ustar  \0"); // GNU
    set_checksum(&mut h);
    h
}

pub fn set_checksum(h: &mut [u8; BLOCK]) {
    h[148..156].fill(b' ');
    let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
    let text = format!("{sum:06o}\0 ");
    h[148..156].copy_from_slice(text.as_bytes());
}

/// `value` as zero-padded octal digits filling `field` but its last byte (NUL). Sizes
/// beyond the 11 digits of a size field (8 GiB) use GNU's base-256.
fn octal(field: &mut [u8], value: u64) {
    let digits = field.len() - 1;
    let text = format!("{value:0digits$o}");
    if text.len() <= digits {
        field[..digits].copy_from_slice(text.as_bytes());
        field[digits] = 0;
    } else {
        field.fill(0);
        let bytes = value.to_be_bytes();
        let n = field.len();
        field[n - 8..].copy_from_slice(&bytes);
        field[0] |= 0x80;
    }
}

// ---------------------------------------------------------------------------
// reading

pub struct Reader<R: Read> {
    inner: R,
    /// Bytes of the current entry (data and padding) not read yet.
    pending: u64,
    meta: u64,
}

impl<R: Read> Reader<R> {
    pub fn new(inner: R) -> Self {
        Self { inner, pending: 0, meta: 0 }
    }

    /// The next entry, or `None` at the end. A file's data must be read with
    /// [`Self::read_data`] (or is skipped by the next call).
    pub fn next_item(&mut self) -> Result<Option<Item>> {
        let mut long_name: Option<Vec<u8>> = None;
        let mut long_link: Option<Vec<u8>> = None;
        let mut pax_path: Option<Vec<u8>> = None;
        let mut pax_link: Option<Vec<u8>> = None;
        loop {
            self.skip_pending()?;
            let mut h = [0u8; BLOCK];
            if !read_block(&mut self.inner, &mut h)? {
                if long_name.is_some() || long_link.is_some() || pax_path.is_some() || pax_link.is_some() {
                    bail!("the archive ends after a header that describes a missing entry");
                }
                return Ok(None);
            }
            if h.iter().all(|b| *b == 0) {
                return Ok(None);
            }
            check_checksum(&h)?;
            let size = number(&h[124..136]).ok_or_else(|| anyhow::anyhow!("an entry has an invalid size"))?;
            let padded = size
                .div_ceil(BLOCK as u64)
                .checked_mul(BLOCK as u64)
                .ok_or_else(|| anyhow::anyhow!("an entry is too large"))?;
            let kind = h[156];
            match kind {
                b'L' | b'K' => {
                    if size > MAX_NAME {
                        bail!("a long name in the archive is longer than {MAX_NAME} bytes");
                    }
                    let mut value = self.read_meta(size, padded)?;
                    while value.last() == Some(&0) {
                        value.pop();
                    }
                    if kind == b'L' {
                        long_name = Some(value)
                    } else {
                        long_link = Some(value)
                    }
                    continue;
                }
                b'x' => {
                    let data = self.read_meta(size, padded)?;
                    for (key, value) in pax_records(&data)? {
                        match key.as_slice() {
                            b"path" => pax_path = Some(value),
                            b"linkpath" => pax_link = Some(value),
                            // They would change where the data of the entry ends.
                            b"size" => bail!("pax `size` records are not supported"),
                            k if k.starts_with(b"GNU.sparse") => bail!("sparse files are refused"),
                            _ => {}
                        }
                    }
                    continue;
                }
                b'g' => {
                    self.read_meta(size, padded)?;
                    continue;
                }
                _ => {}
            }
            let path = match long_name.or(pax_path) {
                Some(p) => p,
                None => header_path(&h),
            };
            if path.is_empty() || path.contains(&0) {
                bail!("an entry has no name");
            }
            let path = PathBuf::from(OsString::from_vec(path));
            let shown = path.display().to_string();
            self.pending = padded;
            let kind = match kind {
                b'0' | 0 | b'7' => Kind::File { size, mode: number(&h[100..108]).unwrap_or(0o644) as u32 & 0o777 },
                b'5' => Kind::Dir,
                b'2' => {
                    let target = match long_link.or(pax_link) {
                        Some(t) => t,
                        None => cstr(&h[157..257]).to_vec(),
                    };
                    if target.is_empty() || target.contains(&0) {
                        bail!("{shown}: a symbolic link without a target");
                    }
                    Kind::Symlink(PathBuf::from(OsString::from_vec(target)))
                }
                b'1' => bail!("{shown}: hard links are refused"),
                b'3' | b'4' => bail!("{shown}: device files are refused"),
                b'6' => bail!("{shown}: FIFOs are refused"),
                b'S' => bail!("{shown}: sparse files are refused"),
                other => bail!("{shown}: entries of type {:?} are refused", other as char),
            };
            if !matches!(kind, Kind::File { .. }) && size != 0 {
                bail!("{shown}: a directory or link with data");
            }
            return Ok(Some(Item { path, kind }));
        }
    }

    /// Copies the data of the file [`Self::next`] just returned into `out`.
    pub fn read_data(&mut self, size: u64, out: &mut impl Write) -> Result<()> {
        if size > self.pending {
            bail!("reading past the entry");
        }
        let copied = io::copy(&mut (&mut self.inner).take(size), out)?;
        if copied != size {
            bail!("the archive ends inside a file");
        }
        self.pending -= size;
        Ok(())
    }

    fn skip_pending(&mut self) -> Result<()> {
        let n = std::mem::take(&mut self.pending);
        if io::copy(&mut (&mut self.inner).take(n), &mut io::sink())? != n {
            bail!("the archive ends inside an entry");
        }
        Ok(())
    }

    fn read_meta(&mut self, size: u64, padded: u64) -> Result<Vec<u8>> {
        if size > MAX_META {
            bail!("a pax header in the archive is larger than {MAX_META} bytes");
        }
        // The header block counts too, so that endless empty long names stop.
        self.meta += size + BLOCK as u64;
        if self.meta > MAX_META_TOTAL {
            bail!("the archive has more than {MAX_META_TOTAL} bytes of long names and pax headers");
        }
        let mut data = Vec::with_capacity(size as usize);
        (&mut self.inner).take(size).read_to_end(&mut data)?;
        if data.len() as u64 != size {
            bail!("the archive ends inside a header");
        }
        self.pending = padded - size;
        Ok(data)
    }
}

/// `false` at a clean end of input.
fn read_block(r: &mut impl Read, block: &mut [u8; BLOCK]) -> Result<bool> {
    let mut got = 0;
    while got < BLOCK {
        match r.read(&mut block[got..]) {
            Ok(0) if got == 0 => return Ok(false),
            Ok(0) => bail!("the archive ends inside a header"),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(true)
}

fn check_checksum(h: &[u8; BLOCK]) -> Result<()> {
    let stored = number(&h[148..156]).ok_or_else(|| anyhow::anyhow!("not a tar archive"))?;
    let unsigned: u64 =
        h.iter().enumerate().map(|(i, b)| if (148..156).contains(&i) { 32 } else { u64::from(*b) }).sum();
    let signed: i64 =
        h.iter().enumerate().map(|(i, b)| if (148..156).contains(&i) { 32 } else { i64::from(*b as i8) }).sum();
    if stored != unsigned && stored as i64 != signed {
        bail!("not a tar archive (bad header checksum)");
    }
    Ok(())
}

/// An octal field, or GNU base-256 when its first byte has the high bit set.
fn number(field: &[u8]) -> Option<u64> {
    if field.first().is_some_and(|b| b & 0x80 != 0) {
        if field[0] == 0xff {
            return None; // negative
        }
        let mut v: u64 = u64::from(field[0] & 0x7f);
        for b in &field[1..] {
            v = v.checked_mul(256)?.checked_add(u64::from(*b))?;
        }
        return Some(v);
    }
    let text = std::str::from_utf8(field).ok()?;
    let text = text.trim_matches(|c: char| c == ' ' || c == '\0');
    if text.is_empty() {
        return Some(0);
    }
    u64::from_str_radix(text, 8).ok()
}

fn cstr(field: &[u8]) -> &[u8] {
    match field.iter().position(|b| *b == 0) {
        Some(n) => &field[..n],
        None => field,
    }
}

/// `name`, with the POSIX ustar `prefix` in front when there is one.
fn header_path(h: &[u8; BLOCK]) -> Vec<u8> {
    let name = cstr(&h[0..100]);
    if &h[257..263] == b"ustar\0" {
        let prefix = cstr(&h[345..500]);
        if !prefix.is_empty() {
            let mut p = prefix.to_vec();
            p.push(b'/');
            p.extend_from_slice(name);
            return p;
        }
    }
    name.to_vec()
}

/// `"<len> <key>=<value>\n"` records.
fn pax_records(data: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut out = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        let space = rest.iter().position(|b| *b == b' ').ok_or_else(|| anyhow::anyhow!("a malformed pax header"))?;
        let len: usize = std::str::from_utf8(&rest[..space])
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|l| *l > space + 1 && *l <= rest.len())
            .ok_or_else(|| anyhow::anyhow!("a malformed pax header"))?;
        let record = &rest[space + 1..len];
        let record = record.strip_suffix(b"\n").ok_or_else(|| anyhow::anyhow!("a malformed pax header"))?;
        let eq = record.iter().position(|b| *b == b'=').ok_or_else(|| anyhow::anyhow!("a malformed pax header"))?;
        out.push((record[..eq].to_vec(), record[eq + 1..].to_vec()));
        rest = &rest[len..];
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive(build: impl FnOnce(&mut Writer<&mut Vec<u8>>)) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut w = Writer::new(&mut buf);
        build(&mut w);
        w.finish().unwrap();
        buf
    }

    fn read_all(data: &[u8]) -> Result<Vec<(Item, Vec<u8>)>> {
        let mut r = Reader::new(data);
        let mut out = Vec::new();
        while let Some(item) = r.next_item()? {
            let mut content = Vec::new();
            if let Kind::File { size, .. } = item.kind {
                r.read_data(size, &mut content)?;
            }
            out.push((item, content));
        }
        Ok(out)
    }

    #[test]
    fn round_trip_with_long_names() {
        let long = format!("{}/file.txt", "d".repeat(150));
        let target = format!("../{}", "t".repeat(150));
        let data = archive(|w| {
            w.dir(Path::new("out"), 0).unwrap();
            w.file(Path::new("out/a.txt"), 0o644, 5, 0, &mut &b"hello"[..]).unwrap();
            w.file(Path::new("run.sh"), 0o755, 0, 0, &mut &b""[..]).unwrap();
            w.file(Path::new(&long), 0o644, 600, 0, &mut &vec![7u8; 600][..]).unwrap();
            w.symlink(Path::new("link"), Path::new(&target), 0).unwrap();
        });
        let items = read_all(&data).unwrap();
        assert_eq!(items.len(), 5);
        assert_eq!(items[0].0, Item { path: "out/".into(), kind: Kind::Dir });
        assert_eq!(items[1].0.kind, Kind::File { size: 5, mode: 0o644 });
        assert_eq!(items[1].1, b"hello");
        assert_eq!(items[2].0.kind, Kind::File { size: 0, mode: 0o755 });
        assert_eq!(items[3].0.path, PathBuf::from(&long));
        assert_eq!(items[3].1, vec![7u8; 600]);
        assert_eq!(items[4].0.kind, Kind::Symlink(PathBuf::from(&target)));
    }

    /// What we write, the system's tar reads (GNU tar on Linux, bsdtar on macOS).
    #[test]
    fn system_tar_reads_our_archives() {
        let dir = tempfile::tempdir().unwrap();
        let long = format!("{}/f", "d".repeat(120));
        let data = archive(|w| {
            w.dir(Path::new("out"), 1_700_000_000).unwrap();
            w.file(Path::new("out/a.txt"), 0o755, 5, 1_700_000_000, &mut &b"hello"[..]).unwrap();
            w.file(Path::new(&long), 0o644, 1, 0, &mut &b"x"[..]).unwrap();
            w.symlink(Path::new("link"), Path::new("out/a.txt"), 0).unwrap();
        });
        let file = dir.path().join("a.tar");
        std::fs::write(&file, data).unwrap();
        let out = std::process::Command::new("tar").arg("-tvf").arg(&file).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let list = String::from_utf8_lossy(&out.stdout);
        assert!(list.contains("out/a.txt") && list.contains(&long) && list.contains("link -> out/a.txt"), "{list}");
        assert!(list.contains("-rwxr-xr-x"), "{list}");
    }

    #[test]
    fn hostile_headers_are_refused() {
        let entry = |kind: u8, size: u64| {
            let mut v = raw_header(b"x", kind, 0o644, size, 0, b"/dev/sda").to_vec();
            v.extend(vec![0u8; size.div_ceil(512) as usize * 512]);
            v.extend([0u8; 1024]);
            v
        };
        for (kind, needle) in
            [(b'1', "hard links"), (b'3', "device"), (b'4', "device"), (b'6', "FIFO"), (b'S', "sparse"), (b'V', "type")]
        {
            let err = read_all(&entry(kind, 0)).unwrap_err().to_string();
            assert!(err.contains(needle), "{}: {err}", kind as char);
        }
        // A long name that would take gigabytes of memory is refused from its size alone.
        let mut huge = raw_header(b"././@LongLink", b'L', 0, 4 << 30, 0, b"").to_vec();
        huge.extend([b'a'; 512]);
        assert!(read_all(&huge).unwrap_err().to_string().contains("long name"));
        let mut pax = raw_header(b"pax", b'x', 0, 1 << 20, 0, b"").to_vec();
        pax.extend([b'a'; 512]);
        assert!(read_all(&pax).unwrap_err().to_string().contains("pax header"));
        // pax `size` would desynchronise the reader.
        let rec = b"12 size=999\n";
        let mut pax = raw_header(b"pax", b'x', 0, rec.len() as u64, 0, b"").to_vec();
        let mut body = rec.to_vec();
        body.resize(512, 0);
        pax.extend(body);
        pax.extend(entry(b'0', 0));
        assert!(read_all(&pax).unwrap_err().to_string().contains("size"));
        // Garbage, a bad checksum, a truncated file.
        assert!(read_all(&[1u8; 512]).is_err());
        let mut bad = raw_header(b"x", b'0', 0o644, 0, 0, b"");
        bad[0] = b'y';
        assert!(read_all(&bad).unwrap_err().to_string().contains("checksum"));
        let mut cut = raw_header(b"x", b'0', 0o644, 1000, 0, b"").to_vec();
        cut.extend([0u8; 100]);
        assert!(read_all(&cut).is_err());
    }

    #[test]
    fn pax_paths_and_base256_sizes() {
        let rec = b"21 path=pax/name.txt\n";
        let mut data = raw_header(b"PaxHeader", b'x', 0, rec.len() as u64, 0, b"").to_vec();
        let mut body = rec.to_vec();
        body.resize(512, 0);
        data.extend(body);
        let mut h = raw_header(b"short", b'0', 0o644, 0, 0, b"");
        // 3 in base-256.
        h[124..136].fill(0);
        h[124] = 0x80;
        h[135] = 3;
        set_checksum(&mut h);
        data.extend(h);
        data.extend(b"abc".iter().copied().chain(std::iter::repeat_n(0, 509)));
        data.extend([0u8; 1024]);
        let items = read_all(&data).unwrap();
        assert_eq!(items[0].0.path, PathBuf::from("pax/name.txt"));
        assert_eq!(items[0].1, b"abc");
    }
}
