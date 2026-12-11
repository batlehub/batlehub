//! `fetch`: want validation, negotiation, and the pack, copied from the
//! object source's own packs.

use std::collections::HashSet;
use std::io;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use gix_hash::ObjectId;
use gix_object::{CommitRefIter, Kind, TagRefIter};
use gix_pack::data::output;

use crate::pkt;
use crate::{Error, FetchArgs, Ref};

type EntryChunks = Box<dyn Iterator<Item = gix_error::Result<Vec<output::Entry>>> + Send>;

/// The answer to `fetch`, as a sequence of chunks, each one or more whole
/// pkt-lines: the acknowledgments section if there is one, then the
/// `packfile` section in side-band-64k band 1, then the closing flush.
///
/// The pack is produced as the iterator is driven, one small batch of objects
/// at a time. An `Err` mid-pack ends the iteration; the bytes already sent
/// are then an incomplete pack the client will reject.
pub struct FetchResponse {
    head: Option<Vec<u8>>,
    pack: Option<output::bytes::FromEntriesIter<EntryChunks, SharedBuf>>,
    buf: SharedBuf,
}

impl Iterator for FetchResponse {
    type Item = Result<Vec<u8>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(head) = self.head.take() {
            return Some(Ok(head));
        }
        loop {
            let pack = self.pack.as_mut()?;
            match pack.next() {
                Some(Ok(_)) => {
                    let bytes = self.buf.take();
                    if !bytes.is_empty() {
                        let mut out = Vec::new();
                        pkt::band1(&mut out, &bytes);
                        return Some(Ok(out));
                    }
                }
                Some(Err(e)) => {
                    self.pack = None;
                    return Some(Err(Error::Odb(e)));
                }
                None => {
                    self.pack = None;
                    return Some(Ok(pkt::FLUSH.to_vec()));
                }
            }
        }
    }
}

/// The writer `FromEntriesIter` owns; the response drains it after each step.
#[derive(Clone, Default)]
struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl SharedBuf {
    fn take(&self) -> Vec<u8> {
        // A poisoned lock means a writer panicked mid-write; its bytes are
        // still the pack's, in order.
        let mut guard = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *guard)
    }
}

impl io::Write for SharedBuf {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Answer `fetch` from `objects`, with `refs` the advertisement the client saw.
///
/// * Every want must be reachable from an advertised ref (a tip or an
///   ancestor of one), else [`Error::NotOurRef`].
/// * Without `done`: the haves the source holds are acknowledged and the pack
///   follows (`ready`); with none in common the answer is `NAK` alone and the
///   client sends another round.
/// * The commits reachable from the common haves are subtracted from the
///   wants'; trees and blobs are diffed against each sent commit's parents,
///   so what the client holds through a have is not resent — except, as
///   gix-pack's `TreeAdditionsComparedToAncestor` does, the parent commit and
///   root tree each diff is taken against.
/// * Entries are copied from the source's packs, deltas included; an object
///   stored whole is sent whole. No thin pack is produced even when asked for:
///   gix-pack would make one against any base outside the pack, not only
///   against bases the client has.
pub fn fetch_v2<O>(args: &FetchArgs, refs: &[Ref], objects: O) -> Result<FetchResponse, Error>
where
    O: gix_pack::Find + Send + Clone + 'static,
{
    let (head, counts) = plan(args, refs, &objects)?;
    let Some(counts) = counts else {
        return Ok(FetchResponse {
            head: Some(head),
            pack: None,
            buf: SharedBuf::default(),
        });
    };
    let count = u32::try_from(counts.len()).map_err(|_| Error::TooMany("object"))?;
    let entries = output::entry::iter_from_counts(
        counts,
        objects,
        Box::new(gix_utils::progress::Discard),
        output::entry::iter_from_counts::Options {
            thread_limit: Some(1),
            allow_thin_pack: false,
            ..Default::default()
        },
    )
    .map_err(Error::Odb)?;
    let chunks: EntryChunks = Box::new(gix_parallel::InOrderIter::from(entries).map(|chunk| {
        let chunk = chunk?;
        // A missing object becomes an "invalid" entry gix-pack would skip,
        // leaving the header's count wrong: refuse instead.
        if chunk.iter().any(output::Entry::is_invalid) {
            return Err(gix_error::not_found("object missing from the source").into());
        }
        Ok(chunk)
    }));
    let buf = SharedBuf::default();
    Ok(FetchResponse {
        head: Some(head),
        pack: Some(output::bytes::FromEntriesIter::new(
            chunks,
            buf.clone(),
            count,
            gix_pack::data::Version::V2,
            gix_hash::Kind::Sha1,
        )),
        buf,
    })
}

/// The response head, and the objects to pack (`None` when the answer is
/// `NAK` alone).
fn plan<O>(
    args: &FetchArgs,
    refs: &[Ref],
    objects: &O,
) -> Result<(Vec<u8>, Option<Vec<output::Count>>), Error>
where
    O: gix_pack::Find + Send + Clone,
{
    if args.wants.is_empty() {
        return Err(Error::NoWant);
    }
    if !args.ofs_delta {
        return Err(Error::OfsDeltaRequired);
    }
    let mut buf = Vec::new();
    check_reachable(objects, &args.wants, refs, &mut buf)?;

    let common: Vec<ObjectId> = args
        .haves
        .iter()
        .filter(|h| objects.contains(h))
        .copied()
        .collect();

    let mut head = Vec::new();
    if !args.done {
        pkt::write(&mut head, b"acknowledgments\n");
        if common.is_empty() {
            pkt::write(&mut head, b"NAK\n");
            head.extend_from_slice(pkt::FLUSH);
            return Ok((head, None));
        }
        for id in &common {
            pkt::write(&mut head, format!("ACK {id}\n").as_bytes());
        }
        pkt::write(&mut head, b"ready\n");
        head.extend_from_slice(pkt::DELIM);
    }
    pkt::write(&mut head, b"packfile\n");

    let excluded = ancestry(objects, common, &HashSet::new(), &mut buf)?;
    let mut inputs = Vec::new();
    let mut tips = Vec::new();
    for want in &args.wants {
        let (tags, commit) = peel(objects, *want, &mut buf)?;
        inputs.extend(tags);
        tips.push(commit);
    }
    let commits = ancestry(objects, tips, &excluded, &mut buf)?;
    if args.include_tag {
        let sent: HashSet<&ObjectId> = commits.iter().collect();
        inputs.extend(
            refs.iter()
                .filter(|r| r.peeled.is_some_and(|p| sent.contains(&p)))
                .map(|r| r.target),
        );
    }
    inputs.extend(commits);

    // Each sent commit's tree is diffed against its parents' trees, so what a
    // have already carries is not counted again.
    let interrupt = AtomicBool::new(false);
    let (counts, _) = output::count::objects(
        objects.clone(),
        Box::new(inputs.into_iter().map(Ok)),
        &gix_utils::progress::Discard,
        &interrupt,
        output::count::objects::Options {
            thread_limit: Some(1),
            input_object_expansion:
                output::count::objects::ObjectExpansion::TreeAdditionsComparedToAncestor,
            ..Default::default()
        },
    )
    .map_err(Error::Odb)?;
    Ok((head, Some(counts)))
}

/// Refuse a want that is neither an advertised tip nor an ancestor of one.
fn check_reachable<O: gix_pack::Find>(
    objects: &O,
    wants: &[ObjectId],
    refs: &[Ref],
    buf: &mut Vec<u8>,
) -> Result<(), Error> {
    let tips: HashSet<ObjectId> = refs
        .iter()
        .flat_map(|r| std::iter::once(r.target).chain(r.peeled))
        .collect();
    for want in wants {
        if !objects.contains(want) {
            return Err(Error::NotOurRef(*want));
        }
    }
    let mut missing: HashSet<ObjectId> = wants
        .iter()
        .filter(|w| !tips.contains(*w))
        .copied()
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut seen = HashSet::new();
    let mut queue: Vec<ObjectId> = tips.into_iter().collect();
    while let Some(id) = queue.pop() {
        if !seen.insert(id) {
            continue;
        }
        missing.remove(&id);
        if missing.is_empty() {
            return Ok(());
        }
        if let Some(parents) = parents(objects, &id, buf)? {
            queue.extend(parents);
        }
    }
    match missing.into_iter().next() {
        Some(id) => Err(Error::NotOurRef(id)),
        None => Ok(()),
    }
}

/// Every commit reachable from `starts` and not in `stop`, starts included.
/// A start that is not a commit the source holds is skipped.
fn ancestry<O: gix_pack::Find>(
    objects: &O,
    starts: Vec<ObjectId>,
    stop: &HashSet<ObjectId>,
    buf: &mut Vec<u8>,
) -> Result<HashSet<ObjectId>, Error> {
    let mut seen = HashSet::new();
    let mut queue = starts;
    while let Some(id) = queue.pop() {
        if stop.contains(&id) || seen.contains(&id) {
            continue;
        }
        if let Some(parents) = parents(objects, &id, buf)? {
            seen.insert(id);
            queue.extend(parents);
        }
    }
    Ok(seen)
}

/// A commit's parents, or `None` if `id` is not a commit the source holds.
fn parents<O: gix_pack::Find>(
    objects: &O,
    id: &ObjectId,
    buf: &mut Vec<u8>,
) -> Result<Option<Vec<ObjectId>>, Error> {
    match objects.try_find(id, buf).map_err(Error::Odb)? {
        Some((data, _)) if data.kind == Kind::Commit => Ok(Some(
            CommitRefIter::from_bytes(data.data, data.object_hash)
                .parent_ids()
                .collect(),
        )),
        _ => Ok(None),
    }
}

/// Follow `want`'s tag chain: the tag objects on the way, and the commit it ends at.
fn peel<O: gix_pack::Find>(
    objects: &O,
    want: ObjectId,
    buf: &mut Vec<u8>,
) -> Result<(Vec<ObjectId>, ObjectId), Error> {
    let mut tags = Vec::new();
    let mut id = want;
    loop {
        let Some((data, _)) = objects.try_find(&id, buf).map_err(Error::Odb)? else {
            return Err(Error::NotOurRef(want));
        };
        match data.kind {
            Kind::Commit => return Ok((tags, id)),
            Kind::Tag => {
                tags.push(id);
                if tags.len() > MAX_TAG_CHAIN {
                    return Err(Error::UnsupportedWant(want));
                }
                id = TagRefIter::from_bytes(data.data, data.object_hash)
                    .target_id()
                    .map_err(Error::Odb)?;
            }
            // shortcut: a tag of a tree or blob (linux's v2.6.11-tree) is
            // refused; serving it needs a second, TreeContents, count pass.
            Kind::Tree | Kind::Blob => return Err(Error::UnsupportedWant(want)),
        }
    }
}

/// Deeper tag-of-tag chains than this are refused rather than followed.
const MAX_TAG_CHAIN: usize = 16;

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use gix_pack::data::entry::Location;

    use super::*;
    use crate::pkt::{Pkt, PktLines};

    /// Loose objects only: every entry is deflated from its data.
    #[derive(Clone, Default)]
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

    /// A linear history, one file whose content changes per commit:
    /// returns the source and, per commit, (commit, tree, blob).
    fn history(n: usize) -> (Loose, Vec<(ObjectId, ObjectId, ObjectId)>) {
        let mut db = HashMap::new();
        let mut add = |kind: Kind, data: Vec<u8>| {
            let id = gix_object::compute_hash(gix_hash::Kind::Sha1, kind, &data)
                .unwrap_or_else(|_| ObjectId::null(gix_hash::Kind::Sha1));
            db.insert(id, (kind, data));
            id
        };
        let mut out: Vec<(ObjectId, ObjectId, ObjectId)> = Vec::new();
        for i in 0..n {
            let blob = add(Kind::Blob, format!("content {i}\n").into_bytes());
            let mut tree = b"100644 f\0".to_vec();
            tree.extend_from_slice(blob.as_slice());
            let tree = add(Kind::Tree, tree);
            let parent = out
                .last()
                .map(|(c, _, _)| format!("parent {c}\n"))
                .unwrap_or_default();
            let commit = add(
                Kind::Commit,
                format!(
                    "tree {tree}\n{parent}author A <a@b> {i} +0000\ncommitter A <a@b> {i} +0000\n\nc{i}\n"
                )
                .into_bytes(),
            );
            out.push((commit, tree, blob));
        }
        (Loose(Arc::new(db)), out)
    }

    fn head_ref(id: ObjectId) -> Vec<Ref> {
        vec![Ref {
            name: "refs/heads/main".into(),
            target: id,
            peeled: None,
            symref_target: None,
        }]
    }

    fn args(wants: Vec<ObjectId>, haves: Vec<ObjectId>, done: bool) -> FetchArgs {
        FetchArgs {
            wants,
            haves,
            done,
            ofs_delta: true,
            ..Default::default()
        }
    }

    fn counted(plan: Result<(Vec<u8>, Option<Vec<output::Count>>), Error>) -> HashSet<ObjectId> {
        plan.ok()
            .and_then(|(_, c)| c)
            .unwrap_or_default()
            .into_iter()
            .map(|c| c.id)
            .collect()
    }

    #[test]
    fn a_clone_counts_the_whole_history() {
        let (db, h) = history(3);
        let sent = counted(plan(
            &args(vec![h[2].0], vec![], true),
            &head_ref(h[2].0),
            &db,
        ));
        for (c, t, b) in &h {
            assert!(sent.contains(c) && sent.contains(t) && sent.contains(b));
        }
        assert_eq!(sent.len(), 9);
    }

    #[test]
    fn the_haves_closure_is_subtracted_from_the_wants() {
        let (db, h) = history(4);
        let sent = counted(plan(
            &args(vec![h[3].0], vec![h[1].0], true),
            &head_ref(h[3].0),
            &db,
        ));
        // New since the have: commits 2 and 3, their trees and blobs.
        for (c, t, b) in &h[2..] {
            assert!(sent.contains(c) && sent.contains(t) && sent.contains(b));
        }
        // Behind the have: nothing of commit 0, and not blob 1.
        assert!(!sent.contains(&h[0].0) && !sent.contains(&h[0].1) && !sent.contains(&h[0].2));
        assert!(!sent.contains(&h[1].2));
    }

    #[test]
    fn a_want_no_ref_reaches_is_refused() {
        let (db, h) = history(3);
        // Only commit 1 is advertised: 2 is its descendant, not reachable from it.
        let refs = head_ref(h[1].0);
        assert!(matches!(
            plan(&args(vec![h[2].0], vec![], true), &refs, &db),
            Err(Error::NotOurRef(id)) if id == h[2].0
        ));
        // An ancestor of an advertised tip is fine.
        assert!(plan(&args(vec![h[0].0], vec![], true), &refs, &db).is_ok());
        // An unknown object is refused the same way.
        let unknown = ObjectId::from_hex(b"3333333333333333333333333333333333333333")
            .unwrap_or_else(|_| ObjectId::null(gix_hash::Kind::Sha1));
        assert!(matches!(
            plan(&args(vec![unknown], vec![], true), &refs, &db),
            Err(Error::NotOurRef(_))
        ));
        // A tree, even one inside the history, is not a reachable want.
        assert!(matches!(
            plan(&args(vec![h[0].1], vec![], true), &refs, &db),
            Err(Error::NotOurRef(_))
        ));
    }

    #[test]
    fn without_done_and_nothing_in_common_the_answer_is_nak_alone() {
        let (db, h) = history(2);
        let unknown = ObjectId::from_hex(b"3333333333333333333333333333333333333333")
            .unwrap_or_else(|_| ObjectId::null(gix_hash::Kind::Sha1));
        let chunks: Vec<_> = fetch_v2(
            &args(vec![h[1].0], vec![unknown], false),
            &head_ref(h[1].0),
            db,
        )
        .map(|r| r.collect::<Result<Vec<_>, _>>().unwrap_or_default())
        .unwrap_or_default();
        assert_eq!(chunks.concat(), b"0014acknowledgments\n0008NAK\n0000");
    }

    #[test]
    fn without_done_a_common_have_is_acked_and_the_pack_follows() {
        let (db, h) = history(2);
        let out: Vec<u8> = fetch_v2(
            &args(vec![h[1].0], vec![h[0].0], false),
            &head_ref(h[1].0),
            db,
        )
        .map(|r| r.collect::<Result<Vec<_>, _>>().unwrap_or_default())
        .unwrap_or_default()
        .concat();
        let lines: Vec<Pkt<'_>> = PktLines::new(&out)
            .collect::<Result<_, _>>()
            .unwrap_or_default();
        let ack = format!("ACK {}\n", h[0].0);
        assert_eq!(lines.first(), Some(&Pkt::Data(b"acknowledgments\n")));
        assert_eq!(lines.get(1), Some(&Pkt::Data(ack.as_bytes())));
        assert_eq!(lines.get(2), Some(&Pkt::Data(b"ready\n")));
        assert_eq!(lines.get(3), Some(&Pkt::Delim));
        assert_eq!(lines.get(4), Some(&Pkt::Data(b"packfile\n")));
        assert_eq!(lines.last(), Some(&Pkt::Flush));
        let pack: Vec<u8> = lines
            .iter()
            .filter_map(|l| match l {
                Pkt::Data(d) => d.strip_prefix(&[1]),
                _ => None,
            })
            .flatten()
            .copied()
            .collect();
        assert_eq!(pack.get(..4), Some(&b"PACK"[..]));
    }

    #[test]
    fn ofs_delta_and_a_want_are_required() {
        let (db, h) = history(1);
        let mut a = args(vec![h[0].0], vec![], true);
        a.ofs_delta = false;
        assert!(matches!(
            plan(&a, &head_ref(h[0].0), &db),
            Err(Error::OfsDeltaRequired)
        ));
        assert!(matches!(
            plan(&args(vec![], vec![], true), &head_ref(h[0].0), &db),
            Err(Error::NoWant)
        ));
    }
}
