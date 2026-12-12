#![no_main]

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use gix_hash::ObjectId;
use gix_object::Kind;
use gix_pack::data::entry::Location;
use libfuzzer_sys::fuzz_target;

use batlehub_git_serve::{
    parse_v0, upload_pack_v0, Pkt, PktLines, Ref, MAX_HAVES, MAX_ROUNDS, MAX_SHALLOWS, MAX_WANTS,
};

// RFC 0056 §7.3: the v0 negotiation is what a v0 client controls. The raw
// input goes through the parser, which answers a bounded request or an error
// rendering as one `ERR` line. The same bytes also drive a well-formed
// negotiation over a small history — haves known and unknown, rounds,
// `done`, `shallow` and `deepen` — whose answer must always be pkt-lines.

#[derive(Clone)]
struct Loose(Arc<HashMap<ObjectId, (Kind, Vec<u8>)>>);

impl gix_pack::Find for Loose {
    fn contains(&self, id: &gix_hash::oid) -> bool {
        self.0.contains_key(id)
    }

    fn try_find_cached<'a>(
        &self,
        id: &gix_hash::oid,
        buffer: &'a mut Vec<u8>,
        _: &mut dyn gix_pack::cache::DecodeEntry,
    ) -> gix_error::Result<Option<(gix_object::Data<'a>, Option<Location>)>> {
        Ok(self.0.get(id).map(|(kind, data)| {
            buffer.clone_from(data);
            (
                gix_object::Data {
                    kind: *kind,
                    object_hash: gix_hash::Kind::Sha1,
                    data: buffer.as_slice(),
                },
                None,
            )
        }))
    }

    fn location_by_oid(
        &self,
        _: &gix_hash::oid,
        _: &mut Vec<u8>,
    ) -> gix_error::Result<Option<Location>> {
        Ok(None)
    }

    fn pack_offsets_and_oid(
        &self,
        _: u32,
    ) -> gix_error::Result<Option<Vec<(gix_pack::data::Offset, ObjectId)>>> {
        Ok(None)
    }

    fn entry_by_location(&self, _: &Location) -> Option<gix_pack::find::Entry> {
        None
    }
}

/// Eight commits on a line, one file changing per commit.
fn history() -> &'static (Loose, Vec<ObjectId>) {
    static H: OnceLock<(Loose, Vec<ObjectId>)> = OnceLock::new();
    H.get_or_init(|| {
        let mut db = HashMap::new();
        let mut add = |kind: Kind, data: Vec<u8>| {
            let id = gix_object::compute_hash(gix_hash::Kind::Sha1, kind, &data).expect("sha1");
            db.insert(id, (kind, data));
            id
        };
        let mut commits: Vec<ObjectId> = Vec::new();
        for i in 0..8 {
            let blob = add(Kind::Blob, format!("content {i}\n").into_bytes());
            let mut tree = b"100644 f\0".to_vec();
            tree.extend_from_slice(blob.as_slice());
            let tree = add(Kind::Tree, tree);
            let parent = commits.last().map(|c| format!("parent {c}\n")).unwrap_or_default();
            commits.push(add(
                Kind::Commit,
                format!("tree {tree}\n{parent}author A <a@b> {i} +0000\ncommitter A <a@b> {i} +0000\n\nc{i}\n")
                    .into_bytes(),
            ));
        }
        (Loose(Arc::new(db)), commits)
    })
}

fn line(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(format!("{:04x}{text}\n", text.len() + 5).as_bytes());
}

/// A well-formed body chosen by `data`: the first byte picks the depth, the
/// second a client boundary, the rest are haves (known or not), flushes and
/// at most one `done`.
fn negotiation(data: &[u8], commits: &[ObjectId]) -> Vec<u8> {
    let tip = commits[commits.len() - 1];
    let mut out = Vec::new();
    line(
        &mut out,
        &format!("want {tip} multi_ack_detailed side-band-64k ofs-delta include-tag"),
    );
    if let Some(&b) = data.first() {
        if b % 3 != 0 {
            line(&mut out, &format!("deepen {}", b / 3 % 10 + 1));
        }
    }
    if let Some(&b) = data.get(1) {
        if b % 2 == 1 {
            line(
                &mut out,
                &format!("shallow {}", commits[usize::from(b / 2) % commits.len()]),
            );
        }
    }
    out.extend_from_slice(b"0000");
    for &b in data.iter().skip(2) {
        match b % 4 {
            0 | 1 => line(
                &mut out,
                &format!("have {}", commits[usize::from(b / 4) % commits.len()]),
            ),
            2 => line(&mut out, &format!("have {}", "5".repeat(40))),
            _ if b & 4 == 0 => out.extend_from_slice(b"0000"),
            _ => {
                line(&mut out, "done");
                return out;
            }
        }
    }
    out.extend_from_slice(b"0000");
    out
}

fn all_pkt_lines(out: &[u8]) {
    for pkt in PktLines::new(out) {
        assert!(matches!(pkt, Ok(Pkt::Data(_) | Pkt::Flush)), "{out:?}");
    }
}

fuzz_target!(|data: &[u8]| {
    match parse_v0(data) {
        Ok(req) => {
            assert!(req.wants.len() <= MAX_WANTS);
            assert!(req.shallows.len() <= MAX_SHALLOWS);
            assert!(req.rounds.len() <= MAX_ROUNDS);
            let haves: usize = req.rounds.iter().map(Vec::len).sum::<usize>()
                + req.done.as_ref().map_or(0, Vec::len);
            assert!(haves <= MAX_HAVES);
            assert!(req.depth.is_none_or(|d| d >= 1));
        }
        Err(e) => {
            let pkt = e.to_pkt();
            assert!(pkt.len() <= 65_520 && pkt.get(4..8) == Some(&b"ERR "[..]));
        }
    }

    let (db, commits) = history();
    let refs = [Ref {
        name: "refs/heads/main".into(),
        target: commits[commits.len() - 1],
        peeled: None,
        symref_target: None,
    }];
    let body = negotiation(data, commits);
    match upload_pack_v0(&body, &refs, &[], db.clone()) {
        Ok(chunks) => {
            let out: Vec<u8> = chunks
                .collect::<Result<Vec<_>, _>>()
                .expect("a complete history packs")
                .concat();
            all_pkt_lines(&out);
        }
        Err(e) => {
            // A well-formed body over a complete history is refused only for
            // having nothing to answer, or more rounds than one body may hold.
            assert!(
                matches!(
                    e,
                    batlehub_git_serve::Error::Truncated
                        | batlehub_git_serve::Error::TooMany("round")
                ),
                "{e}"
            );
        }
    }
});
