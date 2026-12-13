//! `fetch`: want validation, negotiation, and the pack, copied from the
//! object source's own packs.

use std::collections::{HashMap, HashSet, VecDeque};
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
/// * `deepen <n>` and the client's `shallow` lines cut the history (see
///   [`Cut`]); the `shallow-info` section then precedes `packfile`.
/// * The commits reachable from the common haves are subtracted from the
///   wants'; trees and blobs are diffed against each sent commit's parents,
///   so what the client holds through a have is not resent — except, as
///   gix-pack's `TreeAdditionsComparedToAncestor` does, the parent commit and
///   root tree each diff is taken against.
/// * Entries are copied from the source's packs, deltas included; an object
///   stored whole is sent whole. No thin pack is produced even when asked for:
///   gix-pack would make one against any base outside the pack, not only
///   against bases the client has.
/// * A pack that would carry one of the `held` commits is refused with
///   [`Error::Withheld`]: a want of a descendant is refused too, while a held
///   commit below the shallow cut, or behind the haves, is not sent and does
///   not refuse.
/// * A want whose tag chain ends at a tree or a blob is served: the tags, and
///   the tree's whole contents or the blob.
pub fn fetch_v2<O>(
    args: &FetchArgs,
    refs: &[Ref],
    held: &[ObjectId],
    objects: O,
) -> Result<FetchResponse, Error>
where
    O: gix_pack::Find + Send + Clone + 'static,
{
    let (head, counts) = plan(args, refs, held, &objects)?;
    respond(head, counts, objects)
}

/// The response: `head` first, then, when `counts` is given, the pack in
/// side-band-64k band 1 and the closing flush.
pub(crate) fn respond<O>(
    head: Vec<u8>,
    counts: Option<Vec<output::Count>>,
    objects: O,
) -> Result<FetchResponse, Error>
where
    O: gix_pack::Find + Send + Clone + 'static,
{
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
    held: &[ObjectId],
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
    let wanted = Wanted::peel(objects, &args.wants, &mut buf)?;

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
    let cut = Cut::new(objects, &wanted.tips, &args.shallows, args.depth, &mut buf)?;
    if args.depth.is_some() || !args.shallows.is_empty() {
        pkt::write(&mut head, b"shallow-info\n");
        cut.write_lines(&mut head);
        head.extend_from_slice(pkt::DELIM);
    }
    pkt::write(&mut head, b"packfile\n");
    let counts = count(
        objects,
        wanted,
        &cut,
        common,
        args.include_tag,
        refs,
        held,
        &mut buf,
    )?;
    Ok((head, Some(counts)))
}

/// The wants, peeled: the tag objects on the way, the commits they end at,
/// and the trees and blobs a tag chain ends at instead (no history: neither
/// depth nor haves apply to them).
pub(crate) struct Wanted {
    pub(crate) tags: Vec<ObjectId>,
    pub(crate) tips: Vec<ObjectId>,
    pub(crate) others: Vec<ObjectId>,
}

impl Wanted {
    pub(crate) fn peel<O: gix_pack::Find>(
        objects: &O,
        wants: &[ObjectId],
        buf: &mut Vec<u8>,
    ) -> Result<Self, Error> {
        let mut out = Self {
            tags: Vec::new(),
            tips: Vec::new(),
            others: Vec::new(),
        };
        for want in wants {
            let (tags, end, kind) = peel(objects, *want, buf)?;
            out.tags.extend(tags);
            if kind == Kind::Commit {
                out.tips.push(end);
            } else {
                out.others.push(end);
            }
        }
        Ok(out)
    }
}

/// Where the history sent stops, as git's `upload-pack` cuts it.
///
/// With `deepen <n>`, the commits at most `n - 1` parents from a want are
/// sent, and those at exactly `n - 1` are the new boundary (`shallow`); a
/// client boundary that now falls inside is `unshallow`ed and its parents
/// become wants. Every boundary, the client's and the new one, is a graft for
/// the walks: a commit whose parents are not followed, and whose whole tree
/// is sent, since no parent's tree is there to diff against.
#[derive(Default)]
pub(crate) struct Cut {
    grafts: HashSet<ObjectId>,
    shallow: Vec<ObjectId>,
    unshallow: Vec<ObjectId>,
    extra_tips: Vec<ObjectId>,
}

impl Cut {
    pub(crate) fn new<O: gix_pack::Find>(
        objects: &O,
        tips: &[ObjectId],
        client: &[ObjectId],
        depth: Option<u32>,
        buf: &mut Vec<u8>,
    ) -> Result<Self, Error> {
        // A shallow line the source does not hold as a commit is ignored, as
        // git ignores one it does not have.
        let mut client_set = HashSet::new();
        let mut client_order = Vec::new();
        for id in client {
            if parents(objects, id, buf)?.is_some() && client_set.insert(*id) {
                client_order.push(*id);
            }
        }
        let Some(depth) = depth else {
            return Ok(Self {
                grafts: client_set,
                ..Self::default()
            });
        };
        // Breadth first, so a commit is first met at its shortest distance.
        let mut dist: HashMap<ObjectId, u32> = HashMap::new();
        let mut queue = VecDeque::new();
        for tip in tips {
            if dist.insert(*tip, 0).is_none() {
                queue.push_back(*tip);
            }
        }
        let mut interior = HashSet::new();
        let mut boundary = Vec::new();
        while let Some(id) = queue.pop_front() {
            let d = dist.get(&id).copied().unwrap_or_default();
            if d.saturating_add(1) >= depth {
                boundary.push(id);
                continue;
            }
            let Some(ps) = parents(objects, &id, buf)? else {
                continue;
            };
            interior.insert(id);
            for p in ps {
                if let std::collections::hash_map::Entry::Vacant(e) = dist.entry(p) {
                    e.insert(d.saturating_add(1));
                    queue.push_back(p);
                }
            }
        }
        let shallow = boundary
            .iter()
            .filter(|b| !client_set.contains(*b))
            .copied()
            .collect();
        let unshallow: Vec<ObjectId> = client_order
            .into_iter()
            .filter(|c| interior.contains(c))
            .collect();
        let mut extra_tips = Vec::new();
        for id in &unshallow {
            extra_tips.extend(parents(objects, id, buf)?.unwrap_or_default());
        }
        let mut grafts = client_set;
        grafts.extend(boundary);
        Ok(Self {
            grafts,
            shallow,
            unshallow,
            extra_tips,
        })
    }

    /// The `shallow` and `unshallow` lines, as both protocol versions send them.
    pub(crate) fn write_lines(&self, out: &mut Vec<u8>) {
        for id in &self.shallow {
            pkt::write(out, format!("shallow {id}\n").as_bytes());
        }
        for id in &self.unshallow {
            pkt::write(out, format!("unshallow {id}\n").as_bytes());
        }
    }

    pub(crate) fn extra_tips(&self) -> &[ObjectId] {
        &self.extra_tips
    }
}

/// The objects to pack: the wants' history down to the cut, less the common
/// haves' history; [`Error::Withheld`] when that history holds a `held` commit.
#[allow(clippy::too_many_arguments)] // the plan's parts, shared by v0 and v2
pub(crate) fn count<O>(
    objects: &O,
    wanted: Wanted,
    cut: &Cut,
    common: Vec<ObjectId>,
    include_tag: bool,
    refs: &[Ref],
    held: &[ObjectId],
    buf: &mut Vec<u8>,
) -> Result<Vec<output::Count>, Error>
where
    O: gix_pack::Find + Send + Clone,
{
    let excluded = ancestry(objects, common, &HashSet::new(), &cut.grafts, buf)?;
    let mut tips = wanted.tips;
    tips.extend_from_slice(&cut.extra_tips);
    let commits = ancestry(objects, tips, &excluded, &cut.grafts, buf)?;
    if let Some(h) = held.iter().find(|h| commits.contains(*h)) {
        return Err(Error::Withheld(*h));
    }
    let mut tags = wanted.tags;
    if include_tag {
        for r in refs
            .iter()
            .filter(|r| r.peeled.is_some_and(|p| commits.contains(&p)))
        {
            tags.extend(peel(objects, r.target, buf)?.0);
        }
    }
    let (boundary, interior): (Vec<ObjectId>, Vec<ObjectId>) =
        commits.into_iter().partition(|c| cut.grafts.contains(c));

    // Tags as they are (their commits are counted below); each inner commit's
    // tree diffed against its parents', so what a have already carries is not
    // counted again; a boundary commit's tree whole.
    use output::count::objects::ObjectExpansion;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (ids, expansion) in [
        (tags, ObjectExpansion::AsIs),
        (interior, ObjectExpansion::TreeAdditionsComparedToAncestor),
        (boundary, ObjectExpansion::TreeContents),
        (wanted.others, ObjectExpansion::TreeContents),
    ] {
        if ids.is_empty() {
            continue;
        }
        let interrupt = AtomicBool::new(false);
        let (counts, _) = output::count::objects(
            objects.clone(),
            Box::new(ids.into_iter().map(Ok)),
            &gix_utils::progress::Discard,
            &interrupt,
            output::count::objects::Options {
                thread_limit: Some(1),
                input_object_expansion: expansion,
                ..Default::default()
            },
        )
        .map_err(Error::Odb)?;
        out.extend(counts.into_iter().filter(|c| seen.insert(c.id)));
    }
    Ok(out)
}

/// Refuse a want that is neither an advertised tip nor an ancestor of one.
pub(crate) fn check_reachable<O: gix_pack::Find>(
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

/// Every commit reachable from `starts` and not in `stop`, starts included,
/// not following the parents of a graft. A start that is not a commit the
/// source holds is skipped.
fn ancestry<O: gix_pack::Find>(
    objects: &O,
    starts: Vec<ObjectId>,
    stop: &HashSet<ObjectId>,
    grafts: &HashSet<ObjectId>,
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
            if !grafts.contains(&id) {
                queue.extend(parents);
            }
        }
    }
    Ok(seen)
}

/// A commit's parents, or `None` if `id` is not a commit the source holds.
pub(crate) fn parents<O: gix_pack::Find>(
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

/// Follow `want`'s tag chain: the tag objects on the way, and the object it
/// ends at (a commit, or a tree or blob such as linux's `v2.6.11-tree`).
fn peel<O: gix_pack::Find>(
    objects: &O,
    want: ObjectId,
    buf: &mut Vec<u8>,
) -> Result<(Vec<ObjectId>, ObjectId, Kind), Error> {
    let mut tags = Vec::new();
    let mut id = want;
    loop {
        let Some((data, _)) = objects.try_find(&id, buf).map_err(Error::Odb)? else {
            return Err(Error::NotOurRef(want));
        };
        match data.kind {
            Kind::Commit | Kind::Tree | Kind::Blob => return Ok((tags, id, data.kind)),
            Kind::Tag => {
                tags.push(id);
                if tags.len() > MAX_TAG_CHAIN {
                    return Err(Error::UnsupportedWant(want));
                }
                id = TagRefIter::from_bytes(data.data, data.object_hash)
                    .target_id()
                    .map_err(Error::Odb)?;
            }
        }
    }
}

/// `refs` less every ref whose commit has one of the `held` commits in its
/// history (the ref's own commit included), for an advertisement that must
/// not list a branch or tag a fetch of it would refuse. `HEAD` goes with the
/// branch it names. One walk for every ref together, each commit settled
/// once, so its cost is bounded by the commits `objects` holds.
pub fn without_held<O: gix_pack::Find>(
    objects: &O,
    refs: Vec<Ref>,
    held: &[ObjectId],
) -> Result<Vec<Ref>, Error> {
    if held.is_empty() {
        return Ok(refs);
    }
    let held: HashSet<ObjectId> = held.iter().copied().collect();
    let mut reaches: HashMap<ObjectId, bool> = HashMap::new();
    let mut buf = Vec::new();
    let mut out = Vec::with_capacity(refs.len());
    for r in refs {
        let tip = r.peeled.unwrap_or(r.target);
        if !reaches_held(objects, tip, &held, &mut reaches, &mut buf)? {
            out.push(r);
        }
    }
    Ok(out)
}

/// Whether `tip`'s history holds a commit of `held`, memoised in `reaches`
/// for every commit the walk settles. Post-order: a commit is settled once
/// its parents are.
fn reaches_held<O: gix_pack::Find>(
    objects: &O,
    tip: ObjectId,
    held: &HashSet<ObjectId>,
    reaches: &mut HashMap<ObjectId, bool>,
    buf: &mut Vec<u8>,
) -> Result<bool, Error> {
    let mut stack: Vec<(ObjectId, Option<Vec<ObjectId>>)> = vec![(tip, None)];
    while let Some((id, expanded)) = stack.pop() {
        if reaches.contains_key(&id) {
            continue;
        }
        if held.contains(&id) {
            reaches.insert(id, true);
            continue;
        }
        match expanded {
            Some(ps) => {
                let any = ps.iter().any(|p| reaches.get(p).copied().unwrap_or(false));
                reaches.insert(id, any);
            }
            // A tree or blob (a tag of one) has no history.
            None => match parents(objects, &id, buf)? {
                None => {
                    reaches.insert(id, false);
                }
                Some(ps) => {
                    let todo: Vec<ObjectId> = ps
                        .iter()
                        .filter(|p| !reaches.contains_key(*p))
                        .copied()
                        .collect();
                    stack.push((id, Some(ps)));
                    stack.extend(todo.into_iter().map(|p| (p, None)));
                }
            },
        }
    }
    Ok(reaches.get(&tip).copied().unwrap_or(false))
}

/// Deeper tag-of-tag chains than this are refused rather than followed.
const MAX_TAG_CHAIN: usize = 16;

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;

    use gix_pack::data::entry::Location;

    use super::*;
    use crate::pkt::{Pkt, PktLines};

    /// Loose objects only: every entry is deflated from its data.
    #[derive(Clone, Default)]
    pub(crate) struct Loose(Arc<HashMap<ObjectId, (Kind, Vec<u8>)>>);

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
    pub(crate) fn history(n: usize) -> (Loose, Vec<(ObjectId, ObjectId, ObjectId)>) {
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

    /// `db` plus an annotated tag `v1` on `commit`, and the tag's id.
    pub(crate) fn with_tag(db: &Loose, commit: ObjectId) -> (Loose, ObjectId) {
        let mut map = (*db.0).clone();
        let data = format!("object {commit}\ntype commit\ntag v1\ntagger A <a@b> 0 +0000\n\nv1\n")
            .into_bytes();
        let id = gix_object::compute_hash(gix_hash::Kind::Sha1, Kind::Tag, &data)
            .unwrap_or_else(|_| ObjectId::null(gix_hash::Kind::Sha1));
        map.insert(id, (Kind::Tag, data));
        (Loose(Arc::new(map)), id)
    }

    /// The ref `with_tag` names.
    pub(crate) fn tag_ref(tag: ObjectId, commit: ObjectId) -> Ref {
        Ref {
            name: "refs/tags/v1".into(),
            target: tag,
            peeled: Some(commit),
            symref_target: None,
        }
    }

    pub(crate) fn head_ref(id: ObjectId) -> Vec<Ref> {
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

    /// The plan with nothing held.
    fn plan(
        args: &FetchArgs,
        refs: &[Ref],
        objects: &Loose,
    ) -> Result<(Vec<u8>, Option<Vec<output::Count>>), Error> {
        super::plan(args, refs, &[], objects)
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

    /// RFC 0056 §4.2: a tag the caller's ref view filtered out is not
    /// wantable by its object id, though its commit is reachable from a branch.
    #[test]
    fn a_want_on_a_tag_left_out_of_the_refs_is_refused() {
        let (db, h) = history(2);
        let (db, tag) = with_tag(&db, h[0].0);
        let filtered = head_ref(h[1].0);
        assert!(matches!(
            plan(&args(vec![tag], vec![], true), &filtered, &db),
            Err(Error::NotOurRef(id)) if id == tag
        ));
        let mut listed = filtered;
        listed.push(tag_ref(tag, h[0].0));
        assert!(plan(&args(vec![tag], vec![], true), &listed, &db).is_ok());
    }

    #[test]
    fn without_done_and_nothing_in_common_the_answer_is_nak_alone() {
        let (db, h) = history(2);
        let unknown = ObjectId::from_hex(b"3333333333333333333333333333333333333333")
            .unwrap_or_else(|_| ObjectId::null(gix_hash::Kind::Sha1));
        let chunks: Vec<_> = fetch_v2(
            &args(vec![h[1].0], vec![unknown], false),
            &head_ref(h[1].0),
            &[],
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
            &[],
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

    fn shallow_args(
        wants: Vec<ObjectId>,
        haves: Vec<ObjectId>,
        shallows: Vec<ObjectId>,
        depth: Option<u32>,
    ) -> FetchArgs {
        FetchArgs {
            shallows,
            depth,
            ..args(wants, haves, true)
        }
    }

    #[test]
    fn deepen_one_sends_the_tip_alone_and_names_it_shallow() {
        let (db, h) = history(5);
        let plan = plan(
            &shallow_args(vec![h[4].0], vec![], vec![], Some(1)),
            &head_ref(h[4].0),
            &db,
        );
        let head = plan
            .as_ref()
            .map(|(head, _)| head.clone())
            .unwrap_or_default();
        let lines: Vec<Pkt<'_>> = PktLines::new(&head)
            .collect::<Result<_, _>>()
            .unwrap_or_default();
        let shallow = format!("shallow {}\n", h[4].0);
        assert_eq!(
            lines,
            [
                Pkt::Data(b"shallow-info\n"),
                Pkt::Data(shallow.as_bytes()),
                Pkt::Delim,
                Pkt::Data(b"packfile\n"),
            ]
        );
        // The tip, its tree and blob; not its parent, which the boundary cuts.
        assert_eq!(counted(plan), HashSet::from([h[4].0, h[4].1, h[4].2]));
    }

    #[test]
    fn deepen_n_sends_n_commits_with_the_boundary_s_whole_tree() {
        let (db, h) = history(6);
        let sent = counted(plan(
            &shallow_args(vec![h[5].0], vec![], vec![], Some(3)),
            &head_ref(h[5].0),
            &db,
        ));
        let expected: HashSet<ObjectId> =
            h[3..].iter().flat_map(|(c, t, b)| [*c, *t, *b]).collect();
        assert_eq!(sent, expected);
    }

    #[test]
    fn deepening_unshallows_the_client_boundary_and_sends_only_what_is_behind_it() {
        let (db, h) = history(6);
        let plan = plan(
            &shallow_args(vec![h[5].0], vec![h[5].0], vec![h[5].0], Some(3)),
            &head_ref(h[5].0),
            &db,
        );
        let head = plan
            .as_ref()
            .map(|(head, _)| head.clone())
            .unwrap_or_default();
        let text = String::from_utf8_lossy(&head).into_owned();
        assert!(text.contains(&format!("shallow {}", h[3].0)), "{text}");
        assert!(text.contains(&format!("unshallow {}", h[5].0)), "{text}");
        let expected: HashSet<ObjectId> =
            h[3..5].iter().flat_map(|(c, t, b)| [*c, *t, *b]).collect();
        assert_eq!(counted(plan), expected);
    }

    #[test]
    fn a_shallow_client_s_boundary_cuts_the_haves_closure_and_the_walk() {
        let (db, h) = history(4);
        // The client holds h[2] alone (a depth-1 clone): a fetch of h[3]
        // sends h[3] only, and an empty shallow-info section.
        let plan = plan(
            &shallow_args(vec![h[3].0], vec![h[2].0], vec![h[2].0], None),
            &head_ref(h[3].0),
            &db,
        );
        let head = plan
            .as_ref()
            .map(|(head, _)| head.clone())
            .unwrap_or_default();
        assert!(head.starts_with(b"0011shallow-info\n0001000dpackfile\n"));
        let sent = counted(plan);
        assert!(sent.contains(&h[3].0) && sent.contains(&h[3].2));
        assert!(!sent.contains(&h[1].0) && !sent.contains(&h[0].0));
    }

    /// `db` plus an annotated tag `name` of `target`, a `kind` object.
    fn with_tag_of(db: &Loose, target: ObjectId, kind: &str, name: &str) -> (Loose, ObjectId) {
        let mut map = (*db.0).clone();
        let data =
            format!("object {target}\ntype {kind}\ntag {name}\ntagger A <a@b> 0 +0000\n\n{name}\n")
                .into_bytes();
        let id = gix_object::compute_hash(gix_hash::Kind::Sha1, Kind::Tag, &data)
            .unwrap_or_else(|_| ObjectId::null(gix_hash::Kind::Sha1));
        map.insert(id, (Kind::Tag, data));
        (Loose(Arc::new(map)), id)
    }

    #[test]
    fn a_tag_of_a_tree_or_of_a_blob_is_served_whole() {
        let (db, h) = history(2);
        let (db, tree_tag) = with_tag_of(&db, h[0].1, "tree", "v-tree");
        let (db, blob_tag) = with_tag_of(&db, h[1].2, "blob", "v-blob");
        let mut refs = head_ref(h[1].0);
        for (name, tag, peeled) in [("v-tree", tree_tag, h[0].1), ("v-blob", blob_tag, h[1].2)] {
            refs.push(Ref {
                name: format!("refs/tags/{name}"),
                target: tag,
                peeled: Some(peeled),
                symref_target: None,
            });
        }
        assert_eq!(
            counted(plan(&args(vec![tree_tag], vec![], true), &refs, &db)),
            HashSet::from([tree_tag, h[0].1, h[0].2]),
            "the tag, the tree and what it holds; no commit"
        );
        assert_eq!(
            counted(plan(&args(vec![blob_tag], vec![], true), &refs, &db)),
            HashSet::from([blob_tag, h[1].2])
        );
        // Beside a commit want, with a have and a depth: the tree is whole.
        let sent = counted(plan(
            &shallow_args(vec![h[1].0, tree_tag], vec![h[0].0], vec![], Some(1)),
            &refs,
            &db,
        ));
        assert!(sent.contains(&tree_tag) && sent.contains(&h[0].1) && sent.contains(&h[1].0));
        // The whole response is a pack git can read.
        let out: Vec<u8> = fetch_v2(&args(vec![tree_tag], vec![], true), &refs, &[], db)
            .map(|r| r.collect::<Result<Vec<_>, _>>().unwrap_or_default())
            .unwrap_or_default()
            .concat();
        assert!(out.windows(4).any(|w| w == b"PACK"));
    }

    #[test]
    fn a_pack_that_would_carry_a_held_commit_is_refused() {
        let (db, h) = history(4);
        let refs = head_ref(h[3].0);
        let held = [h[1].0];
        let withheld = |a: &FetchArgs| super::plan(a, &refs, &held, &db);
        // A want of a descendant: the held commit is in its history.
        assert!(matches!(
            withheld(&args(vec![h[3].0], vec![], true)),
            Err(Error::Withheld(id)) if id == h[1].0
        ));
        // The client already has it: nothing held is sent.
        assert!(withheld(&args(vec![h[3].0], vec![h[1].0], true)).is_ok());
        // Above the shallow cut: served; down to it: refused.
        assert!(withheld(&shallow_args(vec![h[3].0], vec![], vec![], Some(2))).is_ok());
        assert!(matches!(
            withheld(&shallow_args(vec![h[3].0], vec![], vec![], Some(3))),
            Err(Error::Withheld(_))
        ));
        // A want behind it: served.
        assert!(withheld(&args(vec![h[0].0], vec![], true)).is_ok());
        assert!(Error::Withheld(h[1].0)
            .to_string()
            .starts_with("upload-pack: commit "));
    }

    #[test]
    fn refs_whose_history_holds_a_held_commit_leave_the_advertisement() {
        let (db, h) = history(4);
        let (db, tag) = with_tag(&db, h[0].0);
        let (db, tree_tag) = with_tag_of(&db, h[3].1, "tree", "v-tree");
        let branch = |name: &str, id: ObjectId| Ref {
            name: name.into(),
            target: id,
            peeled: None,
            symref_target: None,
        };
        let refs = vec![
            Ref {
                symref_target: Some("refs/heads/main".into()),
                ..branch("HEAD", h[3].0)
            },
            branch("refs/heads/main", h[3].0),
            branch("refs/heads/held", h[1].0),
            branch("refs/heads/old", h[0].0),
            tag_ref(tag, h[0].0),
            Ref {
                name: "refs/tags/v-tree".into(),
                target: tree_tag,
                peeled: Some(h[3].1),
                symref_target: None,
            },
        ];
        let names = |refs: Vec<Ref>| refs.into_iter().map(|r| r.name).collect::<Vec<_>>();
        assert_eq!(
            without_held(&db, refs.clone(), &[h[1].0]).map(names).ok(),
            Some(vec![
                "refs/heads/old".to_owned(),
                "refs/tags/v1".to_owned(),
                "refs/tags/v-tree".to_owned()
            ])
        );
        assert_eq!(without_held(&db, refs.clone(), &[]).ok(), Some(refs));
    }
}
