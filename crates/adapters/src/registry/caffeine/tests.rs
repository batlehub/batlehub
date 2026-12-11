//! RFC 0055 §14 first unit row: every §4.4 row, the entry rules, the import
//! repack (top folder, pax global header, subdir, determinism) and the caps.

use std::io::{self, Read, Write};

use batlehub_core::ports::{PackArchiver, PackCaps, PackError, PackRequire, PUBLISH_CAPS};
use tar::{EntryType, Header};

use super::archive::walk;
use super::CaffeinePackArchiver;

const PACK_YAML: &str = "name: notify\nversion: 2.1.0\ndescription: Sends a note\nkeywords: [chat]\nrequires:\n  base: { hub: base, version: 1.0.0 }\n";

enum E<'a> {
    File(&'a str, &'a [u8]),
    Exec(&'a str, &'a [u8]),
    Dir(&'a str),
    /// A header written byte for byte, so the path is not sanitised.
    Raw(&'a str, EntryType),
    PaxLong(&'a str, &'a [u8]),
    PaxGlobal,
}

fn tar(entries: &[E]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for e in entries {
        let mut h = Header::new_gnu();
        h.set_mode(0o644);
        match e {
            E::File(p, d) | E::Exec(p, d) => {
                if matches!(e, E::Exec(..)) {
                    h.set_mode(0o755);
                }
                h.set_size(d.len() as u64);
                b.append_data(&mut h, p, *d).expect("file");
            }
            E::Dir(p) => {
                h.set_entry_type(EntryType::Directory);
                h.set_size(0);
                b.append_data(&mut h, p, io::empty()).expect("dir");
            }
            E::Raw(p, kind) => {
                h.set_entry_type(*kind);
                h.set_size(0);
                h.as_old_mut().name[..p.len()].copy_from_slice(p.as_bytes());
                if kind.is_symlink() || kind.is_hard_link() {
                    h.set_link_name("target").expect("link");
                }
                h.set_cksum();
                b.append(&h, io::empty()).expect("raw");
            }
            E::PaxLong(p, d) => {
                b.append_pax_extensions([("path", p.as_bytes())])
                    .expect("pax");
                let mut h = Header::new_ustar();
                h.set_mode(0o644);
                h.set_size(d.len() as u64);
                h.set_path("placeholder").expect("short");
                h.set_cksum();
                b.append(&h, *d).expect("pax entry");
            }
            E::PaxGlobal => {
                let rec = b"52 comment=0123456789abcdef0123456789abcdef01234567\n";
                let mut h = Header::new_ustar();
                h.set_entry_type(EntryType::XGlobalHeader);
                h.set_path("pax_global_header").expect("g");
                h.set_size(rec.len() as u64);
                h.set_cksum();
                b.append(&h, &rec[..]).expect("global");
            }
        }
    }
    b.into_inner().expect("tar")
}

fn zst(bytes: &[u8]) -> Vec<u8> {
    zstd::stream::encode_all(bytes, 1).expect("zstd")
}

fn gz(bytes: &[u8]) -> Vec<u8> {
    let mut w = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    w.write_all(bytes).expect("gz");
    w.finish().expect("gz")
}

fn valid<'a>() -> Vec<E<'a>> {
    vec![
        E::File("pack.yaml", PACK_YAML.as_bytes()),
        E::Dir("pipelines/"),
        E::File("pipelines/announce.yaml", b"steps: []\n"),
        E::File("README.md", b"# notify\n"),
    ]
}

fn validate(entries: &[E]) -> Result<batlehub_core::ports::PackMeta, PackError> {
    CaffeinePackArchiver.validate(&zst(&tar(entries)), "notify", "2.1.0")
}

fn bad_pack(entries: &[E], needle: &str) {
    match validate(entries) {
        Err(PackError::BadPack(m)) => assert!(m.contains(needle), "{m} lacks {needle}"),
        other => panic!("expected BadPack({needle}), got {other:?}"),
    }
}

#[test]
fn a_valid_pack_yields_its_metadata() {
    let meta = validate(&valid()).expect("valid");
    assert_eq!(meta.name, "notify");
    assert_eq!(meta.version, "2.1.0");
    assert_eq!(meta.description.as_deref(), Some("Sends a note"));
    assert_eq!(meta.keywords, ["chat"]);
    assert_eq!(meta.readme.as_deref(), Some("# notify\n"));
    assert!(matches!(meta.requires["base"], PackRequire::Hub { .. }));
}

#[test]
fn not_a_zstd_tar_is_a_bad_archive() {
    for bytes in [
        b"plain text".to_vec(),
        gz(&tar(&valid())),
        zst(b"not a tar at all, just bytes"),
    ] {
        match CaffeinePackArchiver.validate(&bytes, "notify", "2.1.0") {
            Err(PackError::BadArchive(m)) => assert!(m.starts_with("not a zstd-compressed tar")),
            Err(PackError::BadPack(m)) => assert!(m.contains("no pack.yaml"), "{m}"),
            other => panic!("{other:?}"),
        }
    }
    assert!(matches!(
        CaffeinePackArchiver.validate(b"plain text", "notify", "2.1.0"),
        Err(PackError::BadArchive(_))
    ));
}

#[test]
fn links_devices_and_fifos_are_refused() {
    for kind in [
        EntryType::Symlink,
        EntryType::Link,
        EntryType::Char,
        EntryType::Block,
        EntryType::Fifo,
    ] {
        let mut e = valid();
        e.push(E::Raw("pipelines/x.yaml.lnk", kind));
        bad_pack(&e, "only regular files and directories");
    }
}

#[test]
fn absolute_traversal_and_backslash_paths_are_refused() {
    for (path, needle) in [
        ("/etc/passwd", "absolute"),
        ("pipelines/../../x", "'..'"),
        ("..", "'..'"),
        ("a\\..\\b", "backslash"),
    ] {
        let mut e = valid();
        e.push(E::Raw(path, EntryType::Regular));
        bad_pack(&e, needle);
    }
}

#[test]
fn duplicates_after_normalisation_and_case_collisions_are_refused() {
    let mut e = valid();
    e.push(E::File("./pipelines//announce.yaml", b"again"));
    bad_pack(&e, "duplicate path");

    let mut e = valid();
    e.push(E::File("readme.md", b"lower"));
    bad_pack(&e, "differ only by case");

    let mut e = valid();
    e.push(E::File("pipelines/announce.yaml/x", b"under a file"));
    bad_pack(&e, "under the file");

    let mut e = valid();
    e.insert(0, E::File("docs/a", b"x"));
    e.push(E::File("docs", b"file after dir"));
    bad_pack(&e, "a file and a directory");
}

#[test]
fn pax_and_gnu_long_names_are_honoured() {
    let long = format!("pipelines/{}.yaml", "a".repeat(150));
    let mut e = vec![
        E::File("pack.yaml", PACK_YAML.as_bytes()),
        E::File(&long, b"steps: []\n"),
    ];
    assert!(validate(&e).is_ok(), "GNU long name is the pipeline");
    e.pop();
    e.push(E::PaxLong(&long, b"steps: []\n"));
    assert!(validate(&e).is_ok(), "pax path is the pipeline");
    // A pax path carrying traversal is judged by its real name.
    e.push(E::PaxLong("../escape", b"x"));
    bad_pack(&e, "'..'");
}

#[test]
fn pack_yaml_rows() {
    bad_pack(&valid()[1..], "no pack.yaml at the root");

    let mut nested = valid();
    nested[0] = E::File("sub/pack.yaml", PACK_YAML.as_bytes());
    bad_pack(&nested, "no pack.yaml at the root");

    let big = format!("{PACK_YAML}description: {}\n", "x".repeat(70_000));
    let mut e = valid();
    e[0] = E::File("pack.yaml", big.as_bytes());
    bad_pack(&e, "above 65536 bytes");

    let mut e = valid();
    e[0] = E::File("pack.yaml", b"name: notify\nversion: 2.1.0\nunknown: 1\n");
    bad_pack(&e, "pack.yaml");
}

#[test]
fn coordinate_mismatches_are_refused() {
    let yaml = PACK_YAML.replace("2.1.0\ndesc", "2.1.1\ndesc");
    let mut e = valid();
    e[0] = E::File("pack.yaml", yaml.as_bytes());
    assert_eq!(
        validate(&e).expect_err("version").to_string(),
        "pack.yaml version 2.1.1 does not match the coordinate 2.1.0"
    );
    let yaml = PACK_YAML.replace("name: notify", "name: notifier");
    e[0] = E::File("pack.yaml", yaml.as_bytes());
    assert_eq!(
        validate(&e).expect_err("name").to_string(),
        "pack.yaml is named 'notifier', not 'notify'"
    );
}

#[test]
fn pipelines_folder_needs_a_yaml_file() {
    bad_pack(&valid()[..2], "no pipelines/");
    let mut e = valid();
    e[2] = E::File("pipelines/notes.txt", b"x");
    bad_pack(&e, "no pipelines/");
    e[2] = E::File("pipelines/deep/x.yaml", b"x");
    bad_pack(&e, "no pipelines/");
    e[2] = E::File("pipelines/x.yml", b"x");
    assert!(validate(&e).is_ok());
}

#[test]
fn a_git_requires_is_refused_listing_all() {
    let yaml = "name: notify\nversion: 2.1.0\nrequires:\n  tools: { git: https://github.com/acme/caffeine-tools, ref: v0.3.0 }\n  local: { path: ../lib }\n  base: { hub: base, version: 1.0.0 }\n";
    let mut e = valid();
    e[0] = E::File("pack.yaml", yaml.as_bytes());
    let err = validate(&e).expect_err("non-hub");
    assert_eq!(err.status(), 400);
    assert_eq!(
        err.to_string(),
        "notify 2.1.0 requires packs this registry does not hold or you cannot see:\n  \
         local (path: ../lib) — a hub version can only require hub packs\n  \
         tools (git: https://github.com/acme/caffeine-tools @ v0.3.0) — a hub version can only require hub packs"
    );
}

/// A tar.zst whose one file streams `size` zero bytes — the archive is tiny,
/// the unpacked size is not, and nothing here holds it whole.
fn zero_bomb(size: u64) -> Vec<u8> {
    let enc = zstd::stream::write::Encoder::new(Vec::new(), 1).expect("enc");
    let mut b = tar::Builder::new(enc);
    let mut h = Header::new_gnu();
    h.set_mode(0o644);
    h.set_size(size);
    b.append_data(&mut h, "zeros", io::repeat(0).take(size))
        .expect("bomb");
    b.into_inner().expect("tar").finish().expect("zstd")
}

#[test]
fn caps_are_enforced_while_reading() {
    let bomb = zero_bomb(PUBLISH_CAPS.unpacked_bytes + 1024);
    assert!(bomb.len() < 64 * 1024, "the bomb is small: {}", bomb.len());
    let err = CaffeinePackArchiver
        .validate(&bomb, "notify", "2.1.0")
        .expect_err("bomb");
    assert!(matches!(err, PackError::TooLarge(_)), "{err:?}");
    assert_eq!(err.status(), 413);

    let big = vec![0u8; usize::try_from(PUBLISH_CAPS.compressed_bytes).expect("fits") + 1];
    assert!(matches!(
        CaffeinePackArchiver.validate(&big, "notify", "2.1.0"),
        Err(PackError::TooLarge(_))
    ));

    let names: Vec<String> = (0..=PUBLISH_CAPS.entries)
        .map(|i| format!("f{i}"))
        .collect();
    let mut e = valid();
    e.extend(names.iter().map(|n| E::File(n, b"")));
    assert!(matches!(validate(&e), Err(PackError::TooLarge(_))));
}

#[test]
fn walk_counts_stream_and_kept_separately() {
    let caps = |unpacked, entries| PackCaps {
        compressed_bytes: u64::MAX,
        unpacked_bytes: unpacked,
        entries,
    };
    let t = tar(&[E::File("a", &[1u8; 4096]), E::File("b", b"x")]);
    // Stream cap below the tar's size: refused as too large, not as corrupt.
    let r = walk(
        &t[..],
        &caps(2048, 10),
        &caps(u64::MAX, 10),
        |p| Ok(Some(p.to_owned())),
        |_| None,
    );
    assert!(matches!(r, Err(PackError::TooLarge(_))), "{r:?}");
    // Kept bytes: only what is kept counts.
    let r = walk(
        &t[..],
        &caps(1 << 20, 10),
        &caps(100, 10),
        |p| Ok(Some(p.to_owned())),
        |_| Some(u64::MAX),
    );
    assert!(matches!(r, Err(PackError::TooLarge(_))), "{r:?}");
    // Skipped entries count against the stream but not against what is kept.
    let r = walk(
        &t[..],
        &caps(1 << 20, 10),
        &caps(1, 0),
        |_| Ok(None),
        |_| Some(u64::MAX),
    );
    assert!(r.is_ok_and(|t| t.is_empty()));
}

fn forge_tarball(top: &str, extra: &[E]) -> Vec<u8> {
    let p = |s: &str| format!("{top}/{s}");
    let (y, d, pl, x, s) = (
        p("packs/notify/pack.yaml"),
        p("packs/notify/pipelines/"),
        p("packs/notify/pipelines/announce.yaml"),
        p("packs/notify/bin/run.sh"),
        p("elsewhere/link"),
    );
    let mut e = vec![
        E::PaxGlobal,
        E::Dir(top),
        E::File(&pl, b"steps: []\n"),
        E::Exec(&x, b"#!/bin/sh\n"),
        E::File(&y, PACK_YAML.as_bytes()),
        E::Dir(&d),
        // Outside the subdir: skipped unread, even a link.
        E::Raw(&s, EntryType::Symlink),
    ];
    for x in extra {
        e.push(match x {
            E::File(path, data) => E::File(path, data),
            _ => unreachable!("only files"),
        });
    }
    gz(&tar(&e))
}

#[test]
fn repack_drops_top_folder_and_global_header_and_keeps_subdir() {
    let src = forge_tarball("acme-notify-9d01b7c", &[]);
    let out = CaffeinePackArchiver
        .repack(&src, Some("packs/notify"), "notify")
        .expect("repack");
    assert_eq!(out.meta.version, "2.1.0");

    let mut names = Vec::new();
    let mut ar =
        tar::Archive::new(zstd::stream::read::Decoder::new(&out.archive[..]).expect("zstd"));
    for entry in ar.entries().expect("entries") {
        let entry = entry.expect("entry");
        let h = entry.header();
        assert_eq!(h.mtime().expect("mtime"), 0);
        assert_eq!((h.uid().expect("uid"), h.gid().expect("gid")), (0, 0));
        let path = entry.path().expect("path").to_string_lossy().into_owned();
        let mode = h.mode().expect("mode");
        match path.as_str() {
            "bin" | "pipelines" => assert_eq!(mode, 0o755),
            "bin/run.sh" => assert_eq!(mode, 0o755, "exec bit kept"),
            _ => assert_eq!(mode, 0o644, "{path}"),
        }
        names.push(path);
    }
    assert_eq!(
        names,
        [
            "bin",
            "bin/run.sh",
            "pack.yaml",
            "pipelines",
            "pipelines/announce.yaml"
        ]
    );
    // The repacked archive is a publishable pack.
    CaffeinePackArchiver
        .validate(&out.archive, "notify", "2.1.0")
        .expect("publishable");
}

#[test]
fn repack_is_deterministic() {
    let a = CaffeinePackArchiver
        .repack(
            &forge_tarball("acme-notify-aaaa", &[]),
            Some("packs/notify/"),
            "notify",
        )
        .expect("a");
    // Another top folder and global header: same tree, same bytes.
    let b = CaffeinePackArchiver
        .repack(
            &forge_tarball("acme-notify-bbbb", &[]),
            Some("./packs/notify"),
            "notify",
        )
        .expect("b");
    assert_eq!(a.archive, b.archive);
}

#[test]
fn repack_refusals() {
    let src = forge_tarball("t", &[]);
    assert_eq!(
        CaffeinePackArchiver
            .repack(&src, Some("packs/notify"), "notifier")
            .expect_err("name")
            .to_string(),
        "pack.yaml in packs/notify is named 'notify', not 'notifier'"
    );
    assert!(matches!(
        CaffeinePackArchiver.repack(&src, Some("packs/other"), "notify"),
        Err(PackError::BadPack(m)) if m.contains("no pack.yaml at the root of packs/other")
    ));
    assert!(matches!(
        CaffeinePackArchiver.repack(&src, Some("../x"), "notify"),
        Err(PackError::BadPack(_))
    ));
    let two_tops = forge_tarball("t", &[E::File("u/packs/notify/x", b"x")]);
    assert!(matches!(
        CaffeinePackArchiver.repack(&two_tops, Some("packs/notify"), "notify"),
        Err(PackError::BadArchive(_))
    ));
    let case = forge_tarball("t", &[E::File("t/packs/notify/PACK.yaml", b"x")]);
    assert!(matches!(
        CaffeinePackArchiver.repack(&case, Some("packs/notify"), "notify"),
        Err(PackError::BadPack(m)) if m.contains("differ only by case")
    ));
    let link = gz(&tar(&[
        E::File("t/pack.yaml", PACK_YAML.as_bytes()),
        E::File("t/pipelines/a.yaml", b""),
        E::Raw("t/pipelines/b.yaml", EntryType::Symlink),
    ]));
    assert!(matches!(
        CaffeinePackArchiver.repack(&link, None, "notify"),
        Err(PackError::BadPack(m)) if m.contains("only regular files")
    ));
    assert!(matches!(
        CaffeinePackArchiver.repack(b"not gzip", None, "notify"),
        Err(PackError::BadArchive(_))
    ));
}
