//! Packs in memory (RFC 0056 §5.4, §14 q6): the object source a mirror serves
//! and completes thin packs from, and the ingest that turns a received pack
//! stream into a pack and its index without touching a file system.
//!
//! Every bound of §14 q10, q21, q25 is applied here, before anything is
//! inflated: the object count from the pack header, each object's decoded
//! size from its entry header (a delta's from the first bytes of its
//! instructions), and the bytes the deepest delta chain keeps alive while
//! the index is written, charged to the byte budget before the traversal
//! that would allocate them.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use gix_hash::ObjectId;
use gix_pack::data::entry::{Header, Location};
use gix_pack::data::input;

use batlehub_core::ports::GitMirrorError;

use super::budget::{BudgetPermit, MAX_OBJECTS, OBJECT_CAP_BYTES, PER_OBJECT_BYTES};

const SHA1: gix_hash::Kind = gix_hash::Kind::Sha1;

/// The 16 MiB per-object cap as gix-pack takes it.
const ALLOC_LIMIT: Option<usize> = Some(16 * 1024 * 1024);

/// One pack and its index, held in memory.
pub struct Pack {
    index: gix_pack::index::File<Bytes>,
    data: gix_pack::data::File<Bytes>,
}

/// A pack's index opened before its pack is read: what the object count is
/// charged from (§14 q25).
pub struct OpenIndex {
    key: String,
    index: gix_pack::index::File<Bytes>,
}

impl OpenIndex {
    /// Open `bytes` as the index stored at `key`.
    pub fn new(key: &str, bytes: Bytes) -> Result<Self, GitMirrorError> {
        let index =
            gix_pack::index::File::from_data(bytes, PathBuf::from(format!("{key}.idx")), SHA1)
                .map_err(|_| GitMirrorError::InvalidSnapshot)?;
        Ok(Self {
            key: key.to_owned(),
            index,
        })
    }

    pub fn objects(&self) -> u64 {
        u64::from(self.index.num_objects())
    }

    /// Pair the index with its pack, which must be the one it indexes.
    pub fn with_pack(self, bytes: Bytes) -> Result<Pack, GitMirrorError> {
        // The pack's id is the CRC32 of this path: each pack keeps its key.
        let data = gix_pack::data::File::from_data(bytes, PathBuf::from(self.key), SHA1)
            .map_err(|_| GitMirrorError::InvalidSnapshot)?
            .with_alloc_limit_bytes(ALLOC_LIMIT);
        if data.checksum() != self.index.pack_checksum()
            || data.num_objects() != self.index.num_objects()
        {
            return Err(GitMirrorError::InvalidSnapshot);
        }
        Ok(Pack {
            index: self.index,
            data,
        })
    }
}

impl Pack {
    pub fn checksum(&self) -> ObjectId {
        self.data.checksum()
    }
}

/// Every pack of a snapshot: the object database a fetch is answered from.
#[derive(Clone, Default)]
pub struct PackSet(Arc<Vec<Arc<Pack>>>);

impl PackSet {
    pub fn new(packs: Vec<Pack>) -> Self {
        Self(Arc::new(packs.into_iter().map(Arc::new).collect()))
    }

    /// The same packs plus `more`.
    pub fn with(&self, more: Vec<Pack>) -> Self {
        let packs = self
            .0
            .iter()
            .cloned()
            .chain(more.into_iter().map(Arc::new))
            .collect();
        Self(Arc::new(packs))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Objects over every pack, duplicates counted once per pack.
    pub fn objects(&self) -> u64 {
        self.0
            .iter()
            .map(|p| u64::from(p.index.num_objects()))
            .fold(0, u64::saturating_add)
    }

    /// Every object id, each once.
    pub fn ids(&self) -> Vec<ObjectId> {
        let mut seen = std::collections::HashSet::new();
        self.0
            .iter()
            .flat_map(|p| p.index.iter().map(|e| e.oid))
            .filter(|id| seen.insert(*id))
            .collect()
    }

    fn locate(&self, id: &gix_hash::oid) -> Option<(&Pack, u32)> {
        self.0
            .iter()
            .find_map(|p| p.index.lookup(id).map(|i| (p.as_ref(), i)))
    }

    fn pack(&self, pack_id: u32) -> Option<&Pack> {
        self.0
            .iter()
            .map(Arc::as_ref)
            .find(|p| p.data.id == pack_id)
    }
}

/// [`Pack`]'s twin of `gix_pack::Bundle::get_object_by_index`, which is only
/// written for memory-mapped files.
fn decode<'a>(
    pack: &Pack,
    idx: u32,
    out: &'a mut Vec<u8>,
    cache: &mut dyn gix_pack::cache::DecodeEntry,
) -> gix_error::Result<(gix_object::Data<'a>, Location)> {
    let ofs = pack.index.pack_offset_at_index(idx);
    let entry = pack.data.entry(ofs)?;
    let header_size = entry.header_size();
    let mut inflate = gix_zlib::Inflate::default();
    let outcome = pack.data.decode_entry(
        entry,
        out,
        &mut inflate,
        &|id, _| {
            pack.index
                .lookup(id)
                .map(|i| {
                    pack.data
                        .entry(pack.index.pack_offset_at_index(i))
                        .map(gix_pack::data::decode::entry::ResolvedBase::InPack)
                })
                .transpose()
        },
        cache,
    )?;
    Ok((
        gix_object::Data {
            kind: outcome.kind,
            data: out.as_slice(),
            object_hash: SHA1,
        },
        Location {
            pack_id: pack.data.id,
            pack_offset: ofs,
            entry_size: outcome.compressed_size.saturating_add(header_size),
        },
    ))
}

impl gix_pack::Find for PackSet {
    fn contains(&self, id: &gix_hash::oid) -> bool {
        self.locate(id).is_some()
    }

    fn try_find_cached<'a>(
        &self,
        id: &gix_hash::oid,
        buffer: &'a mut Vec<u8>,
        cache: &mut dyn gix_pack::cache::DecodeEntry,
    ) -> gix_error::Result<Option<(gix_object::Data<'a>, Option<Location>)>> {
        let Some((pack, idx)) = self.locate(id) else {
            return Ok(None);
        };
        let (data, location) = decode(pack, idx, buffer, cache)?;
        Ok(Some((data, Some(location))))
    }

    fn location_by_oid(
        &self,
        id: &gix_hash::oid,
        buf: &mut Vec<u8>,
    ) -> gix_error::Result<Option<Location>> {
        Ok(gix_pack::Find::try_find(self, id, buf)?.and_then(|(_, l)| l))
    }

    fn pack_offsets_and_oid(
        &self,
        pack_id: u32,
    ) -> gix_error::Result<Option<Vec<(gix_pack::data::Offset, ObjectId)>>> {
        Ok(self
            .pack(pack_id)
            .map(|p| p.index.iter().map(|e| (e.pack_offset, e.oid)).collect()))
    }

    fn entry_by_location(&self, location: &Location) -> Option<gix_pack::find::Entry> {
        let pack = self.pack(location.pack_id)?;
        let data = pack
            .data
            .entry_slice(location.entry_range(location.pack_offset))?;
        Some(gix_pack::find::Entry {
            data: data.to_vec(),
            version: pack.data.version(),
        })
    }
}

impl gix_object::Find for PackSet {
    fn try_find<'a>(
        &self,
        id: &gix_hash::oid,
        buffer: &'a mut Vec<u8>,
    ) -> gix_error::Result<Option<gix_object::Data<'a>>> {
        Ok(gix_pack::Find::try_find(self, id, buffer)?.map(|(data, _)| data))
    }
}

// ── ingest ──────────────────────────────────────────────────────────────────

/// A pack and its index, both built in memory.
pub struct Ingested {
    pub pack: Bytes,
    pub index: Bytes,
    pub checksum: ObjectId,
    pub objects: u32,
}

/// What one ingest may spend.
pub struct IngestBounds<'a> {
    /// Bytes the new pack and its index may add to the repository: what
    /// `max_repo_bytes` leaves after the packs already held.
    pub room: u64,
    /// Objects already held, counted against [`MAX_OBJECTS`].
    pub held_objects: u64,
    /// Charged as the pack and index grow, and for the delta chains.
    pub permit: &'a mut BudgetPermit,
    pub interrupt: &'a AtomicBool,
}

/// Shared by every stage of one ingest: the first refusal wins, and is what
/// the ingest answers rather than gix's own error for the aborted stream.
struct Charger<'a> {
    room: Cell<u64>,
    permit: RefCell<&'a mut BudgetPermit>,
    refusal: Cell<Option<GitMirrorError>>,
}

impl Charger<'_> {
    /// Record `e` unless something was refused first, and answer the I/O
    /// error that aborts the stage.
    fn refuse(&self, e: GitMirrorError) -> io::Error {
        self.note(e);
        io::Error::other("refused")
    }

    fn note(&self, e: GitMirrorError) {
        let first = self.refusal.take();
        self.refusal.set(first.or(Some(e)));
    }

    /// Charge bytes the repository will hold.
    fn repo_bytes(&self, n: u64) -> Result<(), GitMirrorError> {
        let left = self
            .room
            .get()
            .checked_sub(n)
            .ok_or(GitMirrorError::TooLarge)?;
        self.room.set(left);
        self.memory(n)
    }

    /// Charge bytes held in memory only.
    fn memory(&self, n: u64) -> Result<(), GitMirrorError> {
        self.permit.borrow_mut().grow(n)
    }
}

/// Index `input`, a pack stream, into a pack and index in memory. Ref-deltas
/// whose base is in `bases` are completed from it (a thin pack, §14 q14);
/// anything else that is not a whole, connected pack fails.
///
/// The error is `TooLarge` or `Busy` for a bound, `Upstream` for a malformed
/// or interrupted stream.
pub fn ingest(
    input: &mut dyn BufRead,
    bases: &PackSet,
    bounds: IngestBounds<'_>,
) -> Result<Ingested, GitMirrorError> {
    let charger = Charger {
        room: Cell::new(bounds.room),
        permit: RefCell::new(bounds.permit),
        refusal: Cell::new(None),
    };
    let result = ingest_inner(
        input,
        bases,
        bounds.held_objects,
        bounds.interrupt,
        &charger,
    );
    match (result, charger.refusal.take()) {
        (Ok(done), None) => Ok(done),
        (_, Some(refused)) => Err(refused),
        (Err(e), None) => {
            tracing::warn!(error = %e, "git mirror: the received pack does not index");
            Err(GitMirrorError::Upstream)
        }
    }
}

fn ingest_inner(
    input: &mut dyn BufRead,
    bases: &PackSet,
    held_objects: u64,
    interrupt: &AtomicBool,
    charger: &Charger<'_>,
) -> Result<Ingested, Box<dyn std::error::Error>> {
    let stream = Bounded {
        inner: input,
        charger,
        interrupt,
        left: charger.room.get(),
    };
    let entries = input::BytesToEntriesIter::new_from_header(
        io::BufReader::new(stream),
        input::Mode::Verify,
        input::EntryDataMode::KeepAndCrc32,
        SHA1,
    )?;
    let version = entries.version();
    // The header's count, before any entry is read.
    let declared = u64::try_from(entries.size_hint().0)?;
    if held_objects.saturating_add(declared) > MAX_OBJECTS {
        charger.note(GitMirrorError::TooLarge);
        return Err("object count".into());
    }
    let completed = input::LookupRefDeltaObjectsIter::new(
        entries,
        bases.clone(),
        gix_zlib::Compression::BEST_SPEED,
    );
    let checked = Checked {
        inner: completed,
        charger,
        objects: held_objects,
        cost: HashMap::new(),
        deepest: 0,
        finished: false,
    };
    let out = Rc::new(RefCell::new(ChargedCursor {
        buf: io::Cursor::new(Vec::new()),
        charger,
    }));
    let mut written =
        input::EntriesToBytesIter::new(checked, SharedCursor(Rc::clone(&out)), version, SHA1);
    let pack_bytes: Rc<Cell<Option<Bytes>>> = Rc::new(Cell::new(None));
    let mut index = ChargedVec {
        buf: Vec::new(),
        charger,
    };
    let outcome = gix_pack::index::write_data_iter_to_stream(
        gix_pack::index::Version::V2,
        {
            let out = Rc::clone(&out);
            let pack_bytes = Rc::clone(&pack_bytes);
            move || {
                let bytes = Bytes::from(std::mem::take(out.borrow_mut().buf.get_mut()));
                pack_bytes.set(Some(bytes.clone()));
                Ok((resolve, bytes))
            }
        },
        &mut written,
        Some(1),
        &mut gix_utils::progress::Discard,
        &mut index,
        interrupt,
        SHA1,
        ALLOC_LIMIT,
        version,
    )?;
    drop(written);
    let pack = pack_bytes.take().ok_or("the pack was never resolved")?;
    Ok(Ingested {
        checksum: outcome.data_hash,
        objects: outcome.num_objects,
        pack,
        index: Bytes::from(index.buf),
    })
}

/// Index `pack`, a whole pack already in its final form (a consolidation's),
/// without copying it: only the index is built, under the bounds and charges
/// of [`ingest`]. A pack whose trailer does not match its bytes fails.
pub fn index(pack: Bytes, bounds: IngestBounds<'_>) -> Result<Ingested, GitMirrorError> {
    let charger = Charger {
        room: Cell::new(bounds.room),
        permit: RefCell::new(bounds.permit),
        refusal: Cell::new(None),
    };
    let result = index_inner(&pack, bounds.held_objects, bounds.interrupt, &charger);
    match (result, charger.refusal.take()) {
        (Ok(done), None) => Ok(done),
        (_, Some(refused)) => Err(refused),
        (Err(e), None) => {
            tracing::warn!(error = %e, "git mirror: a consolidated pack does not index");
            Err(GitMirrorError::InvalidSnapshot)
        }
    }
}

fn index_inner(
    pack: &Bytes,
    held_objects: u64,
    interrupt: &AtomicBool,
    charger: &Charger<'_>,
) -> Result<Ingested, Box<dyn std::error::Error>> {
    let entries = input::BytesToEntriesIter::new_from_header(
        io::BufReader::new(pack.as_ref()),
        input::Mode::Verify,
        input::EntryDataMode::KeepAndCrc32,
        SHA1,
    )?;
    let version = entries.version();
    let declared = u64::try_from(entries.size_hint().0)?;
    if held_objects.saturating_add(declared) > MAX_OBJECTS {
        charger.note(GitMirrorError::TooLarge);
        return Err("object count".into());
    }
    let mut checked = Checked {
        inner: entries,
        charger,
        objects: held_objects,
        cost: HashMap::new(),
        deepest: 0,
        finished: false,
    };
    let mut index = ChargedVec {
        buf: Vec::new(),
        charger,
    };
    let data = pack.clone();
    let outcome = gix_pack::index::write_data_iter_to_stream(
        gix_pack::index::Version::V2,
        move || Ok((resolve, data)),
        &mut checked,
        Some(1),
        &mut gix_utils::progress::Discard,
        &mut index,
        interrupt,
        SHA1,
        ALLOC_LIMIT,
        version,
    )?;
    Ok(Ingested {
        checksum: outcome.data_hash,
        objects: outcome.num_objects,
        pack: pack.clone(),
        index: Bytes::from(index.buf),
    })
}

fn resolve(range: gix_pack::data::EntryRange, data: &Bytes) -> Option<&[u8]> {
    let start = usize::try_from(range.start).ok()?;
    let end = usize::try_from(range.end).ok()?;
    data.get(start..end)
}

/// The received stream: refused past the room the repository has (a stream
/// is never larger than the pack it completes into), and stopped when the
/// refresh is interrupted (lease lost, deadline).
struct Bounded<'a, 'c> {
    inner: &'a mut dyn BufRead,
    charger: &'a Charger<'c>,
    interrupt: &'a AtomicBool,
    left: u64,
}

impl Read for Bounded<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.interrupt.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted"));
        }
        let n = self.inner.read(buf)?;
        self.left = u64::try_from(n)
            .ok()
            .and_then(|n| self.left.checked_sub(n))
            .ok_or_else(|| self.charger.refuse(GitMirrorError::TooLarge))?;
        Ok(n)
    }
}

/// Entries checked against the bounds before the index writer resolves any
/// of them.
struct Checked<'a, 'c, I> {
    inner: I,
    charger: &'a Charger<'c>,
    objects: u64,
    /// Per entry, by pack offset: the bytes its delta chain holds decoded.
    cost: HashMap<u64, u64>,
    deepest: u64,
    finished: bool,
}

impl<I> Checked<'_, '_, I> {
    fn check(&mut self, entry: &input::Entry) -> Result<(), GitMirrorError> {
        self.objects = self.objects.saturating_add(1);
        if self.objects > MAX_OBJECTS {
            return Err(GitMirrorError::TooLarge);
        }
        self.charger.memory(PER_OBJECT_BYTES)?;
        let size = match entry.header {
            Header::Commit | Header::Tree | Header::Blob | Header::Tag => entry.decompressed_size,
            Header::OfsDelta { .. } | Header::RefDelta { .. } => {
                delta_result_size(entry).ok_or(GitMirrorError::Upstream)?
            }
        };
        if size > OBJECT_CAP_BYTES {
            return Err(GitMirrorError::TooLarge);
        }
        let base = match entry.header {
            Header::OfsDelta { base_distance } => {
                Header::verified_base_pack_offset(entry.pack_offset, base_distance)
                    .and_then(|ofs| self.cost.get(&ofs).copied())
                    .ok_or(GitMirrorError::Upstream)?
            }
            // A ref-delta left in the pack has its base somewhere in it, not
            // known until resolved: charge it as deep as the deepest chain.
            Header::RefDelta { .. } => self.deepest,
            _ => 0,
        };
        let cost = base.saturating_add(size);
        self.cost.insert(entry.pack_offset, cost);
        self.deepest = self.deepest.max(cost);
        Ok(())
    }
}

impl<I> Iterator for Checked<'_, '_, I>
where
    I: Iterator<Item = gix_error::Result<input::Entry>>,
{
    type Item = gix_error::Result<input::Entry>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished {
            return None;
        }
        match self.inner.next() {
            Some(Ok(entry)) => Some(match self.check(&entry) {
                Ok(()) => Ok(entry),
                Err(e) => {
                    self.finished = true;
                    Err(gix_error::Error::from_error(self.charger.refuse(e)))
                }
            }),
            Some(Err(e)) => Some(Err(e)),
            None => {
                self.finished = true;
                // The traversal keeps a chain's bases decoded while children
                // remain: charge the deepest before it runs.
                self.cost = HashMap::new();
                match self.charger.memory(self.deepest) {
                    Ok(()) => None,
                    Err(e) => Some(Err(gix_error::Error::from_error(self.charger.refuse(e)))),
                }
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

/// The size a delta decodes to: the second varint of its instructions, read
/// from their first inflated bytes.
fn delta_result_size(entry: &input::Entry) -> Option<u64> {
    let compressed = entry.compressed.as_deref()?;
    let mut head = [0u8; 32];
    let (_, _, written) = gix_zlib::Inflate::default()
        .once(compressed, &mut head)
        .ok()?;
    let mut bytes = head.get(..written)?.iter();
    let mut varint = || {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let b = *bytes.next()?;
            value |= u64::from(b & 0x7f).checked_shl(shift)?;
            if b & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    };
    let _base = varint()?;
    varint()
}

/// The completed pack being written, charged as it grows.
struct ChargedCursor<'a, 'c> {
    buf: io::Cursor<Vec<u8>>,
    charger: &'a Charger<'c>,
}

#[derive(Clone)]
struct SharedCursor<'a, 'c>(Rc<RefCell<ChargedCursor<'a, 'c>>>);

impl Write for SharedCursor<'_, '_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut out = self.0.borrow_mut();
        let len = u64::try_from(out.buf.get_ref().len()).unwrap_or(u64::MAX);
        let end = out
            .buf
            .position()
            .saturating_add(u64::try_from(data.len()).unwrap_or(u64::MAX));
        if let Some(growth) = end.checked_sub(len).filter(|g| *g > 0) {
            out.charger
                .repo_bytes(growth)
                .map_err(|e| out.charger.refuse(e))?;
        }
        out.buf.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for SharedCursor<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.borrow_mut().buf.read(buf)
    }
}

impl Seek for SharedCursor<'_, '_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0.borrow_mut().buf.seek(pos)
    }
}

/// The index being written, charged as it grows.
struct ChargedVec<'a, 'c> {
    buf: Vec<u8>,
    charger: &'a Charger<'c>,
}

impl Write for ChargedVec<'_, '_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.charger
            .repo_bytes(u64::try_from(data.len()).unwrap_or(u64::MAX))
            .map_err(|e| self.charger.refuse(e))?;
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Pack builders for the fuzz target's zip-bomb seed and the tests: a pack
/// as a forge would send it, whole objects and deltas.
#[doc(hidden)]
pub mod fuzzing {
    use std::io::Write as _;

    use gix_hash::ObjectId;
    use gix_pack::data::entry::Header;

    /// One entry of [`pack`].
    pub enum Entry {
        Blob(Vec<u8>),
        /// A delta against the entry at this index.
        Ofs(usize, Vec<u8>),
        /// A delta against an object outside the pack (a thin pack).
        Ref(ObjectId, Vec<u8>),
    }

    fn deflate(data: &[u8]) -> Option<Vec<u8>> {
        let mut z = gix_zlib::stream::deflate::Write::new(Vec::new(), gix_zlib::Compression::BEST);
        z.write_all(data).ok()?;
        z.flush().ok()?;
        Some(z.into_inner())
    }

    fn varint(mut n: u64, out: &mut Vec<u8>) {
        loop {
            let low = u8::try_from(n & 0x7f).unwrap_or(0);
            n >>= 7;
            if n == 0 {
                out.push(low);
                return;
            }
            out.push(low | 0x80);
        }
    }

    /// Delta instructions: copy all of a `base_size` base (at most 16 MiB − 1),
    /// then insert `extra`.
    pub fn copy_all_then(base_size: u64, extra: u8) -> Option<Vec<u8>> {
        if base_size == 0 || base_size > 0xff_ffff {
            return None;
        }
        let mut d = Vec::new();
        varint(base_size, &mut d);
        varint(base_size.checked_add(1)?, &mut d);
        d.push(0x80 | 0x10 | 0x20 | 0x40);
        d.extend_from_slice(u32::try_from(base_size).ok()?.to_le_bytes().get(..3)?);
        d.extend_from_slice(&[0x01, extra]);
        Some(d)
    }

    /// The pack holding `entries`, with its trailer.
    pub fn pack(entries: &[Entry]) -> Option<Vec<u8>> {
        let count = u32::try_from(entries.len()).ok()?;
        let mut out = gix_pack::data::header::encode(gix_pack::data::Version::V2, count).to_vec();
        let mut offsets = Vec::new();
        for e in entries {
            let at = u64::try_from(out.len()).ok()?;
            offsets.push(at);
            let (header, data) = match e {
                Entry::Blob(d) => (Header::Blob, d),
                Entry::Ofs(base, d) => (
                    Header::OfsDelta {
                        base_distance: at.checked_sub(*offsets.get(*base)?)?,
                    },
                    d,
                ),
                Entry::Ref(base_id, d) => (Header::RefDelta { base_id: *base_id }, d),
            };
            header
                .write_to(u64::try_from(data.len()).ok()?, &mut out)
                .ok()?;
            out.extend(deflate(data)?);
        }
        let mut h = gix_hash::hasher(gix_hash::Kind::Sha1);
        h.update(&out);
        out.extend_from_slice(h.try_finalize().ok()?.as_slice());
        Some(out)
    }

    /// §14 q25's comb, the zip bomb of q10: a blob of `size` zeros, then
    /// `depth` deltas each copying all of the previous object and adding a
    /// byte — a few KiB that decode to `depth + 1` objects of `size` bytes.
    pub fn comb(depth: usize, size: u64) -> Option<Vec<u8>> {
        let mut entries = vec![Entry::Blob(vec![0u8; usize::try_from(size).ok()?])];
        for i in 0..depth {
            let level = size.checked_add(u64::try_from(i).ok()?)?;
            entries.push(Entry::Ofs(i, copy_all_then(level, b'x')?));
        }
        pack(&entries)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::fuzzing::{copy_all_then, pack, Entry as E};
    use super::*;
    use crate::git::budget::GitLimits;

    fn comb(depth: usize) -> Vec<u8> {
        super::fuzzing::comb(depth, 15 * 1024 * 1024).unwrap()
    }

    pub(crate) fn blob_id(data: &[u8]) -> ObjectId {
        gix_object::compute_hash(SHA1, gix_object::Kind::Blob, data).unwrap()
    }

    fn run(
        bytes: &[u8],
        bases: &PackSet,
        limits: &GitLimits,
        room: u64,
        held_objects: u64,
    ) -> Result<Ingested, GitMirrorError> {
        let mut permit = limits.charge(0).unwrap();
        let interrupt = AtomicBool::new(false);
        ingest(
            &mut &bytes[..],
            bases,
            IngestBounds {
                room,
                held_objects,
                permit: &mut permit,
                interrupt: &interrupt,
            },
        )
    }

    fn open(i: &Ingested) -> Pack {
        OpenIndex::new("k", i.index.clone())
            .unwrap()
            .with_pack(i.pack.clone())
            .unwrap()
    }

    #[test]
    fn a_pack_is_indexed_and_read_back() {
        let limits = GitLimits::with_slots(64 * 1024 * 1024, 1);
        let base = b"hello world, a blob long enough to delta against".to_vec();
        let bytes = pack(&[
            E::Blob(base.clone()),
            E::Ofs(0, copy_all_then(base.len() as u64, b'!').unwrap()),
        ])
        .unwrap();
        let done = run(&bytes, &PackSet::default(), &limits, u64::MAX, 0).unwrap();
        assert_eq!(done.objects, 2);
        assert_eq!(&done.pack[..], &bytes[..], "a whole pack is kept as sent");
        let set = PackSet::new(vec![open(&done)]);
        let mut want = base.clone();
        want.push(b'!');
        let mut buf = Vec::new();
        let (data, _) = gix_pack::Find::try_find(&set, &blob_id(&want), &mut buf)
            .unwrap()
            .unwrap();
        assert_eq!(data.data, &want[..]);
        assert_eq!(limits.in_use(), 0, "the permit gave everything back");
    }

    #[test]
    fn a_thin_pack_is_completed_from_the_held_packs() {
        let limits = GitLimits::with_slots(64 * 1024 * 1024, 1);
        let base = b"the base lives in an older pack".to_vec();
        let held = run(
            &pack(&[E::Blob(base.clone())]).unwrap(),
            &PackSet::default(),
            &limits,
            u64::MAX,
            0,
        )
        .unwrap();
        let held = PackSet::new(vec![open(&held)]);
        let thin = pack(&[E::Ref(
            blob_id(&base),
            copy_all_then(base.len() as u64, b'+').unwrap(),
        )])
        .unwrap();
        assert!(
            run(&thin, &PackSet::default(), &limits, u64::MAX, 0).is_err(),
            "without the base, a thin pack does not index"
        );
        let done = run(&thin, &held, &limits, u64::MAX, 1).unwrap();
        assert_eq!(done.objects, 2, "the base was inserted");
        let mut want = base;
        want.push(b'+');
        let alone = PackSet::new(vec![open(&done)]);
        let mut buf = Vec::new();
        assert!(gix_pack::Find::try_find(&alone, &blob_id(&want), &mut buf)
            .unwrap()
            .is_some());
    }

    #[test]
    fn a_comb_is_refused_before_it_inflates() {
        let limits = GitLimits::with_slots(256 * 1024 * 1024, 1);
        let bytes = comb(40);
        assert!(bytes.len() < 64 * 1024, "{} bytes", bytes.len());
        let started = std::time::Instant::now();
        assert_eq!(
            run(&bytes, &PackSet::default(), &limits, u64::MAX, 0).err(),
            Some(GitMirrorError::TooLarge)
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        assert_eq!(limits.in_use(), 0);
    }

    #[test]
    fn an_object_over_the_cap_is_refused() {
        let limits = GitLimits::with_slots(256 * 1024 * 1024, 1);
        let big = pack(&[E::Blob(vec![0u8; 17 * 1024 * 1024])]).unwrap();
        assert_eq!(
            run(&big, &PackSet::default(), &limits, u64::MAX, 0).err(),
            Some(GitMirrorError::TooLarge)
        );
    }

    #[test]
    fn a_repository_over_the_object_cap_is_refused_from_the_header() {
        let limits = GitLimits::with_slots(64 * 1024 * 1024, 1);
        let mut bytes =
            gix_pack::data::header::encode(gix_pack::data::Version::V2, (MAX_OBJECTS + 1) as u32)
                .to_vec();
        bytes.extend_from_slice(&[0u8; 20]);
        assert_eq!(
            run(&bytes, &PackSet::default(), &limits, u64::MAX, 0).err(),
            Some(GitMirrorError::TooLarge)
        );
        let one = pack(&[E::Blob(b"x".to_vec())]).unwrap();
        assert_eq!(
            run(&one, &PackSet::default(), &limits, u64::MAX, MAX_OBJECTS).err(),
            Some(GitMirrorError::TooLarge),
            "held objects count"
        );
    }

    #[test]
    fn a_pack_over_max_repo_bytes_is_refused() {
        let limits = GitLimits::with_slots(64 * 1024 * 1024, 1);
        let bytes = pack(&[E::Blob(vec![7u8; 4096])]).unwrap();
        assert_eq!(
            run(&bytes, &PackSet::default(), &limits, 64, 0).err(),
            Some(GitMirrorError::TooLarge)
        );
        assert!(run(&bytes, &PackSet::default(), &limits, 1 << 20, 0).is_ok());
    }

    #[test]
    fn a_full_budget_answers_busy_and_is_given_back() {
        let limits = GitLimits::with_slots(1 << 20, 1);
        let hog = limits.charge((1 << 20) - 64).unwrap();
        let bytes = pack(&[E::Blob(vec![7u8; 4096])]).unwrap();
        assert_eq!(
            run(&bytes, &PackSet::default(), &limits, u64::MAX, 0).err(),
            Some(GitMirrorError::Busy)
        );
        assert_eq!(limits.in_use(), (1 << 20) - 64);
        drop(hog);
        assert!(run(&bytes, &PackSet::default(), &limits, u64::MAX, 0).is_ok());
        assert_eq!(limits.in_use(), 0);
    }

    #[test]
    fn a_whole_pack_is_indexed_in_place() {
        let limits = GitLimits::with_slots(64 * 1024 * 1024, 1);
        let base = b"a consolidated pack holds its bases itself".to_vec();
        let bytes = Bytes::from(
            pack(&[
                E::Blob(base.clone()),
                E::Ofs(0, copy_all_then(base.len() as u64, b'*').unwrap()),
            ])
            .unwrap(),
        );
        let interrupt = AtomicBool::new(false);
        let mut permit = limits.charge(0).unwrap();
        let done = index(
            bytes.clone(),
            IngestBounds {
                room: u64::MAX,
                held_objects: 0,
                permit: &mut permit,
                interrupt: &interrupt,
            },
        )
        .unwrap();
        assert_eq!(done.objects, 2);
        assert!(permit.bytes() > 0, "the index and bookkeeping were charged");
        drop(permit);
        let mut want = base;
        want.push(b'*');
        let set = PackSet::new(vec![open(&done)]);
        let mut buf = Vec::new();
        assert!(gix_pack::Find::try_find(&set, &blob_id(&want), &mut buf)
            .unwrap()
            .is_some());

        let mut corrupt = bytes.to_vec();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 1;
        let mut permit = limits.charge(0).unwrap();
        assert_eq!(
            index(
                Bytes::from(corrupt),
                IngestBounds {
                    room: u64::MAX,
                    held_objects: 0,
                    permit: &mut permit,
                    interrupt: &interrupt,
                },
            )
            .err(),
            Some(GitMirrorError::InvalidSnapshot)
        );
        drop(permit);
        assert_eq!(limits.in_use(), 0);
    }

    #[test]
    fn a_corrupt_pack_is_upstreams_fault() {
        let limits = GitLimits::with_slots(1 << 20, 1);
        let mut bytes = pack(&[E::Blob(b"abc".to_vec())]).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        assert_eq!(
            run(&bytes, &PackSet::default(), &limits, u64::MAX, 0).err(),
            Some(GitMirrorError::Upstream)
        );
    }
}
