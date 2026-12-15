//! Conformance: real `git` clones, shallow-clones and fetches from this crate,
//! in protocol v2 and in protocol v0.
//!
//! v2 transport: a custom remote helper speaking `stateless-connect`, the same
//! mode `git-remote-https` uses for v2, so git's side of the exchange is the
//! one it has over HTTP: each request ends with a flush, each response with a
//! `0002` response-end the helper adds. The helper is this very binary
//! (`harness = false`), re-run through a `git-remote-bhtest` shim when the
//! `BH_GIT_SERVE_HELPER` variable is set.
//!
//! v0 transport: smart HTTP, from a minimal server on 127.0.0.1 in this
//! process. A helper cannot stand in here: git speaks v0 to a helper over
//! `connect`, which is stateful, while the server under test is stateless —
//! each round is its own `POST`, as `git-remote-http` sends it.
//!
//! Objects come from the packs of a bare repository the test builds with git,
//! read through `gix_pack::Bundle`. `git` is required: without it the run
//! fails, it does not skip.
//!
//! Two more repositories: a copy of the upstream with a tag of a tree and a
//! tag of a blob (linux's `v2.6.11-tree`), which a clone wants by name; and an
//! empty one whose `HEAD` names a branch that does not exist, which a v2
//! clone learns through `ls-refs unborn`.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use batlehub_git_serve::{
    advertise_v0, advertise_v2, fetch_v2, ls_refs, parse_request, upload_pack_v0, Command as Req,
    Ref,
};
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
        Ok(()) => println!("test clone_shallow_clone_and_incremental_fetch_v2_and_v0 ... ok"),
        Err(e) => {
            println!("test clone_shallow_clone_and_incremental_fetch_v2_and_v0 ... FAILED: {e}");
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
    // More than 16 commits: git sends its first v0 round of haves at 16.
    commit_series(&work, 0..24)?;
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
    expect(
        clone_trace.contains("> unborn"),
        "the v2 clone did not ask for unborn: ls-refs=unborn is not advertised",
    )?;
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

    // Shallow, v2: a depth-1 clone, then deepened to 5.
    let shallow = root.join("shallow");
    let trace = root.join("shallow.trace");
    run_git(
        &path,
        &trace,
        &["clone", "-q", "--depth", "1", &url, s(&shallow)?],
        None,
    )?;
    let t = std::fs::read_to_string(&trace)?;
    expect(
        t.contains("> deepen 1"),
        "the shallow clone sent no deepen 1",
    )?;
    expect(t.contains("< shallow-info"), "no shallow-info section")?;
    expect(
        shallow_lines(&shallow)? == 1,
        ".git/shallow does not hold one line",
    )?;
    expect(
        commits(&shallow)? == 1,
        "a depth-1 clone holds more than one commit",
    )?;
    same_ref(&bare, &shallow, "refs/heads/main", "HEAD")?;
    verify(&shallow)?;
    let trace = root.join("deepen.trace");
    run_git(
        &path,
        &trace,
        &["fetch", "-q", "--depth", "5", "origin"],
        Some(&shallow),
    )?;
    let t = std::fs::read_to_string(&trace)?;
    expect(
        t.contains("> deepen 5") && t.contains("< unshallow "),
        "the deepening fetch did not unshallow",
    )?;
    expect(
        commits(&shallow)? == 5,
        "the deepened clone does not hold five commits",
    )?;
    verify(&shallow)?;

    // v0 over smart HTTP: a clone and a shallow clone.
    let http = serve_http(bare.clone())?;
    let http_url = format!("http://{http}/upstream.git");
    let clone0 = root.join("clone0");
    let trace = root.join("clone0.trace");
    run_git_v0(&trace, &["clone", "-q", &http_url, s(&clone0)?], None)?;
    let t = std::fs::read_to_string(&trace)?;
    expect(!t.contains("version 2"), "the v0 clone spoke v2")?;
    expect(
        t.lines()
            .any(|l| l.contains("> want ") && l.contains("multi_ack_detailed")),
        "the v0 clone did not negotiate multi_ack_detailed",
    )?;
    same_ref(
        &bare,
        &clone0,
        "refs/heads/main",
        "refs/remotes/origin/main",
    )?;
    same_ref(&bare, &clone0, "refs/tags/v1", "refs/tags/v1")?;
    verify(&clone0)?;
    let shallow0 = root.join("shallow0");
    let trace = root.join("shallow0.trace");
    run_git_v0(
        &trace,
        &["clone", "-q", "--depth", "1", &http_url, s(&shallow0)?],
        None,
    )?;
    let t = std::fs::read_to_string(&trace)?;
    expect(
        t.contains("> deepen 1") && t.contains("< shallow "),
        "the v0 shallow clone was not cut",
    )?;
    expect(
        shallow_lines(&shallow0)? == 1 && commits(&shallow0)? == 1,
        "the v0 shallow clone holds more than its tip",
    )?;
    verify(&shallow0)?;
    let trace = root.join("deepen0.trace");
    run_git_v0(
        &trace,
        &["fetch", "-q", "--depth", "4", "origin"],
        Some(&shallow0),
    )?;
    let t = std::fs::read_to_string(&trace)?;
    expect(
        t.contains("< unshallow "),
        "the v0 deepening fetch did not unshallow",
    )?;
    expect(
        commits(&shallow0)? == 4,
        "the deepened v0 clone does not hold four commits",
    )?;
    verify(&shallow0)?;

    // Upstream moves on: new commits in a second pack, a new tag.
    commit_series(&work, 24..27)?;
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

    // Incremental fetch from the shallow v2 clone: the new commits only.
    let trace = root.join("shallow-fetch.trace");
    run_git(&path, &trace, &["fetch", "-q", "origin"], Some(&shallow))?;
    same_ref(
        &bare,
        &shallow,
        "refs/heads/main",
        "refs/remotes/origin/main",
    )?;
    expect(
        commits_of(&shallow, "origin/main")? == 8,
        "the shallow clone's fetch crossed its boundary",
    )?;
    verify(&shallow)?;

    // Incremental fetch in v0, from a clone holding 20 local commits the
    // server lacks: git sends haves in rounds of 16, so the first round is all
    // unknown (`NAK`), and each later POST restates the wants and the haves
    // acknowledged common — the stateless rounds.
    git(Some(&clone0), &["checkout", "-q", "-b", "local"])?;
    commit_series(&clone0, 100..120)?;
    let trace = root.join("fetch0.trace");
    let before = POSTS.load(Ordering::SeqCst);
    run_git_v0(&trace, &["fetch", "-q", "origin"], Some(&clone0))?;
    let t = std::fs::read_to_string(&trace)?;
    let posts = POSTS.load(Ordering::SeqCst) - before;
    expect(
        posts >= 2,
        &format!("the v0 fetch made {posts} POST(s): no stateless round\n{t}"),
    )?;
    expect(
        t.contains("fetch-pack< NAK"),
        "the v0 fetch's first round was not NAKed",
    )?;
    expect(
        t.contains(" common"),
        &format!("the v0 fetch saw no ACK common:\n{t}"),
    )?;
    expect(t.contains("fetch-pack> done"), "the v0 fetch sent no done")?;
    same_ref(
        &bare,
        &clone0,
        "refs/heads/main",
        "refs/remotes/origin/main",
    )?;
    same_ref(&bare, &clone0, "refs/tags/v2", "refs/tags/v2")?;
    verify(&clone0)?;

    // And from the v0 shallow clone.
    let trace = root.join("shallow-fetch0.trace");
    run_git_v0(&trace, &["fetch", "-q", "origin"], Some(&shallow0))?;
    same_ref(
        &bare,
        &shallow0,
        "refs/heads/main",
        "refs/remotes/origin/main",
    )?;
    expect(
        commits_of(&shallow0, "origin/main")? == 7,
        "the v0 shallow clone's fetch crossed its boundary",
    )?;
    verify(&shallow0)?;

    // Tags of a tree and of a blob, cloned in v2 and in v0: each tag, and the
    // tree's contents or the blob, are in the pack.
    let tagged = root.join("tagged.git");
    git(
        None,
        &[
            "clone",
            "-q",
            "--bare",
            "--no-local",
            s(&bare)?,
            s(&tagged)?,
        ],
    )?;
    git(
        Some(&tagged),
        &["tag", "-a", "-m", "a tree", "vtree", "main~3^{tree}"],
    )?;
    git(
        Some(&tagged),
        &["tag", "-a", "-m", "a blob", "vblob", "main~5:f0.txt"],
    )?;
    git(Some(&tagged), &["repack", "-adf", "-q"])?;
    let tagged_http = serve_http(tagged.clone())?;
    for (name, url, v0) in [
        ("tagged", format!("bhtest::{}", tagged.display()), false),
        ("tagged0", format!("http://{tagged_http}/tagged.git"), true),
    ] {
        let dir = root.join(name);
        let trace = root.join(format!("{name}.trace"));
        let args = ["clone", "-q", &url, s(&dir)?];
        if v0 {
            run_git_v0(&trace, &args, None)?;
        } else {
            run_git(&path, &trace, &args, None)?;
        }
        for tag in ["refs/tags/vtree", "refs/tags/vblob"] {
            same_ref(&tagged, &dir, tag, tag)?;
        }
        same_ref(&tagged, &dir, "vtree^{tree}", "vtree^{tree}")?;
        verify(&dir)?;
    }

    // An empty repository whose HEAD names `trunk`: the v2 clone is told the
    // branch through `unborn HEAD symref-target:`, not the local default.
    let empty = root.join("empty.git");
    git(None, &["init", "-q", "--bare", s(&empty)?])?;
    git(Some(&empty), &["symbolic-ref", "HEAD", "refs/heads/trunk"])?;
    let clone_empty = root.join("clone-empty");
    let trace = root.join("unborn.trace");
    let empty_url = format!("bhtest::{}", empty.display());
    run_git(
        &path,
        &trace,
        &["clone", "-q", &empty_url, s(&clone_empty)?],
        None,
    )?;
    let t = std::fs::read_to_string(&trace)?;
    expect(
        t.contains("< unborn HEAD symref-target:refs/heads/trunk"),
        &format!("no unborn HEAD in the ls-refs answer:\n{t}"),
    )?;
    expect(
        git(Some(&clone_empty), &["symbolic-ref", "HEAD"])?.trim() == "refs/heads/trunk",
        "the clone of an empty repository is not on the remote's unborn trunk",
    )?;
    Ok(())
}

fn shallow_lines(repo: &Path) -> Result<usize, Box<dyn std::error::Error>> {
    let file = git(Some(repo), &["rev-parse", "--git-path", "shallow"])?;
    Ok(std::fs::read_to_string(repo.join(file.trim()))?
        .lines()
        .count())
}

fn commits(repo: &Path) -> Result<usize, Box<dyn std::error::Error>> {
    commits_of(repo, "HEAD")
}

fn commits_of(repo: &Path, rev: &str) -> Result<usize, Box<dyn std::error::Error>> {
    Ok(git(Some(repo), &["rev-list", "--count", rev])?
        .trim()
        .parse()?)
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

/// git against the v0 smart-HTTP server, as `run_git` otherwise.
fn run_git_v0(trace: &Path, args: &[&str], dir: Option<&Path>) -> TestResult {
    let mut cmd = base_git(dir);
    cmd.env("GIT_TRACE_PACKET", trace)
        .args([
            "-c",
            "protocol.version=0",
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
        // Detached maintenance repacks a clone while the test reads its packs.
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "maintenance.auto")
        .env("GIT_CONFIG_VALUE_0", "false")
        // The assertions read git's English output.
        .env("LC_ALL", "C")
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
            Ok(Req::Fetch(args)) => fetch_v2(&args, &refs, &[], objects.clone())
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
    // An unborn HEAD is a null target.
    let head = git(Some(bare), &["rev-parse", "--verify", "-q", "HEAD"])
        .unwrap_or_else(|_| ObjectId::null(gix_hash::Kind::Sha1).to_string());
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

// ── the v0 smart-HTTP server ────────────────────────────────────────────────

/// `POST git-upload-pack` requests answered, one per stateless round.
static POSTS: AtomicUsize = AtomicUsize::new(0);

/// Serve `bare` over smart HTTP on 127.0.0.1, one request per connection,
/// re-reading its refs and packs on every request; returns `host:port`.
fn serve_http(bare: PathBuf) -> Result<String, Box<dyn std::error::Error>> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?.to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            if let Err(e) = http_answer(&bare, stream) {
                eprintln!("v0 server: {e}");
            }
        }
    });
    Ok(addr)
}

fn http_answer(bare: &Path, mut stream: std::net::TcpStream) -> TestResult {
    let mut reader = std::io::BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    std::io::BufRead::read_line(&mut reader, &mut line)?;
    let target = line
        .split(' ')
        .nth(1)
        .ok_or("no request target")?
        .to_owned();
    let mut headers = HashMap::new();
    loop {
        let mut h = String::new();
        std::io::BufRead::read_line(&mut reader, &mut h)?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    if headers
        .get("expect")
        .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
    {
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
    }
    let mut body = Vec::new();
    if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.contains("chunked"))
    {
        loop {
            let mut size = String::new();
            std::io::BufRead::read_line(&mut reader, &mut size)?;
            let n = usize::from_str_radix(size.trim(), 16)?;
            let mut chunk = vec![0u8; n + 2];
            reader.read_exact(&mut chunk)?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
    } else if let Some(n) = headers.get("content-length") {
        body.resize(n.parse()?, 0);
        reader.read_exact(&mut body)?;
    }
    if headers.get("content-encoding").is_some_and(|v| v == "gzip") {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(&body[..]).read_to_end(&mut out)?;
        body = out;
    }
    let v2 = headers
        .get("git-protocol")
        .is_some_and(|v| v.contains("version=2"));
    let refs = read_refs(bare)?;
    let (kind, answer) = if target.contains("/info/refs?service=git-upload-pack") {
        let answer = if v2 {
            advertise_v2()
        } else {
            let mut out = b"001e# service=git-upload-pack\n0000".to_vec();
            for chunk in advertise_v0(&refs[..]) {
                out.extend_from_slice(&chunk?);
            }
            out
        };
        ("advertisement", answer)
    } else if target.ends_with("/git-upload-pack") && !v2 {
        POSTS.fetch_add(1, Ordering::SeqCst);
        let answer = upload_pack_v0(&body, &refs, &[], Packs::open(bare)?)
            .and_then(|chunks| chunks.collect::<Result<Vec<_>, _>>())
            .map(|c| c.concat());
        ("result", answer.unwrap_or_else(|e| e.to_pkt()))
    } else {
        stream.write_all(
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )?;
        return Ok(());
    };
    stream.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-{kind}\r\n\
             Cache-Control: no-cache\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            answer.len()
        )
        .as_bytes(),
    )?;
    stream.write_all(&answer)?;
    stream.flush()?;
    Ok(())
}
