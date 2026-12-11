//! Conformance: real `git` clones and fetches from this crate in protocol v2.
//!
//! Transport: a custom remote helper speaking `stateless-connect`, the same
//! mode `git-remote-https` uses for v2, so git's side of the exchange is the
//! one it has over HTTP: each request ends with a flush, each response with a
//! `0002` response-end the helper adds. The helper is this very binary
//! (`harness = false`), re-run through a `git-remote-bhtest` shim when the
//! `BH_GIT_SERVE_HELPER` variable is set. Objects come from the packs of a bare
//! repository the test builds with git, read through `gix_pack::Bundle`.
//!
//! `git` is required: without it the run fails, it does not skip.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use batlehub_git_serve::{advertise_v2, fetch_v2, ls_refs, parse_request, Command as Req, Ref};
use gix_hash::ObjectId;
use gix_pack::data::entry::Location;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn main() {
    if std::env::var_os("BH_GIT_SERVE_HELPER").is_some() {
        if let Err(e) = helper() {
            eprintln!("bhtest helper: {e}");
            std::process::exit(1);
        }
        return;
    }
    match clone_then_fetch() {
        Ok(()) => println!("test clone_then_incremental_fetch ... ok"),
        Err(e) => {
            println!("test clone_then_incremental_fetch ... FAILED: {e}");
            std::process::exit(1);
        }
    }
}

// ── the test ────────────────────────────────────────────────────────────────

fn clone_then_fetch() -> TestResult {
    let version = git(None, &["--version"])?;
    println!("using {}", version.trim());

    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let shim_dir = root.join("bin");
    std::fs::create_dir(&shim_dir)?;
    let shim = shim_dir.join("git-remote-bhtest");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\nBH_GIT_SERVE_HELPER=1 exec '{}' \"$@\"\n",
            std::env::current_exe()?.display()
        ),
    )?;
    let mut perms = std::fs::metadata(&shim)?.permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&shim, perms)?;
    let path = format!(
        "{}:{}",
        shim_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // Upstream: a work tree with a file rewritten a little per commit, so the
    // repack stores deltas, and an annotated tag.
    let work = root.join("work");
    let bare = root.join("upstream.git");
    git(None, &["init", "-q", "-b", "main", s(&work)?])?;
    commit_series(&work, 0..12)?;
    git(Some(&work), &["tag", "-a", "-m", "v1", "v1"])?;
    git(
        None,
        &["clone", "-q", "--bare", "--no-local", s(&work)?, s(&bare)?],
    )?;
    git(Some(&bare), &["repack", "-adf", "-q"])?;

    // Clone.
    let clone = root.join("clone");
    let url = format!("bhtest::{}", bare.display());
    let trace = root.join("clone.trace");
    run_git(&path, &trace, &["clone", "-q", &url, s(&clone)?], None)?;
    let clone_trace = std::fs::read_to_string(&trace)?;
    expect(
        clone_trace.contains("< version 2") && clone_trace.contains("> command=ls-refs"),
        "clone did not negotiate protocol v2",
    )?;
    expect(
        clone_trace.contains("> command=fetch"),
        "clone sent no fetch",
    )?;
    same_ref(&bare, &clone, "refs/heads/main", "refs/remotes/origin/main")?;
    same_ref(&bare, &clone, "refs/tags/v1", "refs/tags/v1")?;
    verify(&clone)?;
    let clone_packs = packs(&clone)?;
    expect(clone_packs.len() == 1, "clone kept no pack")?;
    let verbose = git(
        Some(&clone),
        &["verify-pack", "-v", s(&idx_of(&clone_packs[0]))?],
    )?;
    expect(
        verbose.contains("chain length = "),
        "the clone pack holds no delta: the mirror's deltas were not copied",
    )?;

    // Upstream moves on: new commits in a second pack, a new tag.
    commit_series(&work, 12..15)?;
    git(Some(&work), &["tag", "-a", "-m", "v2", "v2"])?;
    git(Some(&work), &["push", "-q", s(&bare)?, "main", "v2"])?;
    git(Some(&bare), &["repack", "-d", "-q"])?;
    expect(packs(&bare)?.len() == 2, "upstream should hold two packs")?;

    // Incremental fetch.
    let trace = root.join("fetch.trace");
    run_git(&path, &trace, &["fetch", "-q", "origin"], Some(&clone))?;
    let fetch_trace = std::fs::read_to_string(&trace)?;
    expect(fetch_trace.contains("> have "), "the fetch sent no have")?;
    expect(
        fetch_trace.contains("< ACK ") && fetch_trace.contains("< ready"),
        "the fetch was not acknowledged",
    )?;
    same_ref(&bare, &clone, "refs/heads/main", "refs/remotes/origin/main")?;
    same_ref(&bare, &clone, "refs/tags/v2", "refs/tags/v2")?;
    verify(&clone)?;
    let new_pack = packs(&clone)?
        .into_iter()
        .find(|p| !clone_packs.contains(p))
        .ok_or("the fetch kept no pack")?;
    let fetched = object_count(&clone, &new_pack)?;
    let total = git(Some(&bare), &["count-objects", "-v"])?;
    let total: usize = total
        .lines()
        .find_map(|l| l.strip_prefix("in-pack: "))
        .ok_or("no in-pack count")?
        .trim()
        .parse()?;
    expect(
        fetched > 0 && fetched * 2 < total,
        &format!("the incremental pack holds {fetched} of {total} objects: the haves were not subtracted"),
    )?;
    Ok(())
}

fn commit_series(work: &Path, range: std::ops::Range<u32>) -> TestResult {
    for i in range {
        let mut body = String::new();
        for line in 0..200 {
            body.push_str(&format!("line {line} of a file long enough to deltify\n"));
        }
        body.push_str(&format!("revision {i}\n"));
        std::fs::write(work.join("file.txt"), body)?;
        std::fs::write(work.join(format!("f{i}.txt")), format!("{i}\n"))?;
        git(Some(work), &["add", "-A"])?;
        git(Some(work), &["commit", "-q", "-m", &format!("c{i}")])?;
    }
    Ok(())
}

/// Every pack must pass `index-pack --strict`, and the repository `fsck --strict`.
fn verify(repo: &Path) -> TestResult {
    for pack in packs(repo)? {
        let out = repo.join("check.idx");
        git(
            Some(repo),
            &["index-pack", "--strict", "-o", s(&out)?, s(&pack)?],
        )?;
        std::fs::remove_file(out)?;
    }
    git(Some(repo), &["fsck", "--strict", "--no-dangling"])?;
    Ok(())
}

fn same_ref(bare: &Path, clone: &Path, upstream: &str, local: &str) -> TestResult {
    let a = git(Some(bare), &["rev-parse", upstream])?;
    let b = git(Some(clone), &["rev-parse", local])?;
    expect(
        a == b,
        &format!("{local} is {b}, upstream {upstream} is {a}"),
    )
}

fn packs(repo: &Path) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    let dir = git(Some(repo), &["rev-parse", "--git-path", "objects/pack"])?;
    let dir = repo.join(dir.trim());
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let p = entry?.path();
        if p.extension().is_some_and(|e| e == "pack") {
            out.push(p);
        }
    }
    out.sort();
    Ok(out)
}

fn idx_of(pack: &Path) -> PathBuf {
    pack.with_extension("idx")
}

fn object_count(repo: &Path, pack: &Path) -> Result<usize, Box<dyn std::error::Error>> {
    let out = git(Some(repo), &["verify-pack", "-v", s(&idx_of(pack))?])?;
    Ok(out
        .lines()
        .filter(|l| l.split(' ').next().is_some_and(|w| w.len() == 40))
        .count())
}

fn expect(cond: bool, what: &str) -> TestResult {
    if cond {
        Ok(())
    } else {
        Err(what.into())
    }
}

fn s(p: &Path) -> Result<&str, Box<dyn std::error::Error>> {
    p.to_str().ok_or_else(|| "non-UTF-8 path".into())
}

/// Run git under a fixed identity and config, failing on a non-zero exit.
fn git(dir: Option<&Path>, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let mut cmd = base_git(dir);
    let out = cmd
        .args(args)
        .output()
        .map_err(|e| format!("cannot run git ({e}): the conformance suite needs git on PATH"))?;
    if !out.status.success() {
        return Err(format!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(out.stdout)?)
}

/// git against the helper: v2 forced, the received pack kept as a pack
/// (`unpackLimit=1`) and checked on receipt (`fsckObjects`), packets traced.
fn run_git(path: &str, trace: &Path, args: &[&str], dir: Option<&Path>) -> TestResult {
    let mut cmd = base_git(dir);
    cmd.env("PATH", path)
        .env("GIT_TRACE_PACKET", trace)
        .args([
            "-c",
            "protocol.version=2",
            "-c",
            "transfer.unpackLimit=1",
            "-c",
            "fetch.unpackLimit=1",
            "-c",
            "transfer.fsckObjects=true",
        ])
        .args(args);
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(format!(
            "git {args:?} failed: {}\n--- trace ---\n{}",
            String::from_utf8_lossy(&out.stderr),
            std::fs::read_to_string(trace).unwrap_or_default()
        )
        .into());
    }
    Ok(())
}

fn base_git(dir: Option<&Path>) -> Command {
    let mut cmd = Command::new("git");
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    cmd.env_remove("GIT_DIR")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .env("GIT_TERMINAL_PROMPT", "0");
    cmd
}

// ── the remote helper ───────────────────────────────────────────────────────

/// `git-remote-bhtest <remote> <bare-repo-path>`, spoken on stdin/stdout.
fn helper() -> TestResult {
    let bare = PathBuf::from(std::env::args().nth(2).ok_or("no repository path")?);
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut out = std::io::stdout().lock();
    loop {
        let line = read_line(&mut input)?;
        match line.as_str() {
            "capabilities" => out.write_all(b"stateless-connect\n\n")?,
            "stateless-connect git-upload-pack" => {
                out.write_all(b"\n")?;
                out.write_all(&advertise_v2())?;
                out.flush()?;
                return serve(&bare, &mut input, &mut out);
            }
            "" => return Ok(()),
            other => return Err(format!("unexpected helper command {other:?}").into()),
        }
        out.flush()?;
    }
}

fn read_line(input: &mut impl Read) -> Result<String, Box<dyn std::error::Error>> {
    let mut line = Vec::new();
    let mut byte = [0u8];
    while input.read(&mut byte)? == 1 && byte[0] != b'\n' {
        line.push(byte[0]);
    }
    Ok(String::from_utf8(line)?)
}

/// One request per flush-terminated body, until git closes stdin.
fn serve(bare: &Path, input: &mut impl Read, out: &mut impl Write) -> TestResult {
    let refs = read_refs(bare)?;
    let objects = Packs::open(bare)?;
    while let Some(body) = read_request(input)? {
        let answer: Result<Vec<u8>, batlehub_git_serve::Error> = match parse_request(&body) {
            Ok(Req::LsRefs(args)) => ls_refs(&args, &refs),
            Ok(Req::Fetch(args)) => fetch_v2(&args, &refs, objects.clone())
                .and_then(|chunks| chunks.collect::<Result<Vec<_>, _>>())
                .map(|c| c.concat()),
            Err(e) => Err(e),
        };
        match answer {
            Ok(bytes) => out.write_all(&bytes)?,
            Err(e) => out.write_all(&e.to_pkt())?,
        }
        out.write_all(b"0002")?;
        out.flush()?;
    }
    Ok(())
}

/// Read pkt-lines up to and including a flush; `None` at end of input.
fn read_request(input: &mut impl Read) -> Result<Option<Vec<u8>>, Box<dyn std::error::Error>> {
    let mut body = Vec::new();
    loop {
        let mut len = [0u8; 4];
        match input.read_exact(&mut len) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && body.is_empty() => {
                return Ok(None)
            }
            Err(e) => return Err(e.into()),
        }
        body.extend_from_slice(&len);
        let n = usize::from_str_radix(std::str::from_utf8(&len)?, 16)?;
        if n == 0 {
            return Ok(Some(body));
        }
        if n > 4 {
            let start = body.len();
            body.resize(start + n - 4, 0);
            input.read_exact(&mut body[start..])?;
        }
    }
}

/// The ref view: every ref of the bare repository, peeled, and HEAD as a symref.
fn read_refs(bare: &Path) -> Result<Vec<Ref>, Box<dyn std::error::Error>> {
    let oid = |hex: &str| ObjectId::from_hex(hex.as_bytes());
    let mut refs = Vec::new();
    let head = git(Some(bare), &["rev-parse", "HEAD"])?;
    let head_target = git(Some(bare), &["symbolic-ref", "HEAD"])?;
    refs.push(Ref {
        name: "HEAD".into(),
        target: oid(head.trim())?,
        peeled: None,
        symref_target: Some(head_target.trim().to_owned()),
    });
    let list = git(
        Some(bare),
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname) %(*objectname)",
        ],
    )?;
    for line in list.lines() {
        let mut parts = line.split(' ');
        let (Some(target), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        let peeled = parts
            .next()
            .filter(|p| !p.is_empty())
            .map(oid)
            .transpose()?;
        refs.push(Ref {
            name: name.to_owned(),
            target: oid(target)?,
            peeled,
            symref_target: None,
        });
    }
    Ok(refs)
}

/// An object source over a repository's packs, the shape phase 2's adapter
/// takes over in-memory index and data files.
#[derive(Clone)]
struct Packs(Arc<HashMap<u32, gix_pack::Bundle>>);

impl Packs {
    fn open(bare: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let mut map = HashMap::new();
        for pack in packs(bare)? {
            let bundle = gix_pack::Bundle::at(idx_of(&pack), gix_hash::Kind::Sha1)?;
            map.insert(bundle.pack.id, bundle);
        }
        Ok(Self(Arc::new(map)))
    }

    fn locate(&self, id: &gix_hash::oid) -> Option<(&gix_pack::Bundle, u32)> {
        self.0
            .values()
            .find_map(|b| b.index.lookup(id).map(|i| (b, i)))
    }
}

impl gix_pack::Find for Packs {
    fn contains(&self, id: &gix_hash::oid) -> bool {
        self.locate(id).is_some()
    }

    fn try_find_cached<'a>(
        &self,
        id: &gix_hash::oid,
        buffer: &'a mut Vec<u8>,
        cache: &mut dyn gix_pack::cache::DecodeEntry,
    ) -> gix_error::Result<Option<(gix_object::Data<'a>, Option<Location>)>> {
        let Some((bundle, idx)) = self.locate(id) else {
            return Ok(None);
        };
        let (data, location) =
            bundle.get_object_by_index(idx, buffer, &mut gix_zlib::Inflate::default(), cache)?;
        Ok(Some((data, Some(location))))
    }

    fn location_by_oid(
        &self,
        id: &gix_hash::oid,
        buf: &mut Vec<u8>,
    ) -> gix_error::Result<Option<Location>> {
        Ok(self.try_find(id, buf)?.and_then(|(_, l)| l))
    }

    fn pack_offsets_and_oid(
        &self,
        pack_id: u32,
    ) -> gix_error::Result<Option<Vec<(gix_pack::data::Offset, ObjectId)>>> {
        Ok(self
            .0
            .get(&pack_id)
            .map(|b| b.index.iter().map(|e| (e.pack_offset, e.oid)).collect()))
    }

    fn entry_by_location(&self, location: &Location) -> Option<gix_pack::find::Entry> {
        let bundle = self.0.get(&location.pack_id)?;
        let data = bundle
            .pack
            .entry_slice(location.entry_range(location.pack_offset))?;
        Some(gix_pack::find::Entry {
            data: data.to_vec(),
            version: bundle.pack.version(),
        })
    }
}
