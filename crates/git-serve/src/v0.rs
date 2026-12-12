//! Protocol v0 over stateless HTTP: the ref advertisement, and upload-pack's
//! `multi_ack_detailed` negotiation.
//!
//! Nothing is kept between requests. A stateless client restates its wants,
//! its `shallow`/`deepen` lines and the haves already acknowledged as common in
//! every `POST`, so each body is answered on its own, as `git upload-pack
//! --stateless-rpc` answers it: the shallow list when deepening, one answer
//! per flush-terminated round of haves, and the pack after `done`.

use std::collections::{HashMap, HashSet};

use gix_hash::ObjectId;

use crate::fetch::{self, Cut, FetchResponse, Wanted};
use crate::pkt::{self, Pkt, PktLines};
use crate::request::{deepen_variant, depth, object_id, push_shallow};
use crate::{Error, Ref, MAX_HAVES, MAX_WANTS};

/// At most this many flush-terminated rounds of haves in one request body
/// (RFC 0056 §6.1). A stateless client sends one per `POST`; the server cannot
/// count the `POST`s of one negotiation, each of which is a request of its own.
pub const MAX_ROUNDS: usize = 32;

/// The advertisement is yielded in chunks of about this many bytes.
const CHUNK: usize = 32 * 1024;

/// The ref advertisement of v0, the body of `info/refs` after the transport's
/// own `# service=` header: one line per ref (its peeled target on a `^{}`
/// line after it), the capabilities on the first, then a flush. Yielded in
/// chunks as it is written, so a large ref list is never held whole twice.
/// An unborn `HEAD` (a null target) is left out: v0 has no way to say it.
pub fn advertise_v0<R: AsRef<[Ref]>>(refs: R) -> AdvertiseV0<R> {
    AdvertiseV0 {
        refs,
        next: 0,
        started: false,
        finished: false,
    }
}

/// The chunks of [`advertise_v0`].
pub struct AdvertiseV0<R> {
    refs: R,
    next: usize,
    /// The first line, which carries the capabilities, is written.
    started: bool,
    finished: bool,
}

fn capabilities_of(refs: &[Ref]) -> String {
    let mut caps =
        String::from("multi_ack_detailed side-band-64k ofs-delta shallow no-progress include-tag");
    let head = refs.iter().find_map(|r| {
        (r.name == "HEAD" && !r.target.is_null()).then_some(r.symref_target.as_ref())?
    });
    if let Some(target) = head {
        caps.push_str(" symref=HEAD:");
        caps.push_str(target);
    }
    caps.push_str(concat!(" agent=batlehub/", env!("CARGO_PKG_VERSION")));
    caps
}

impl<R: AsRef<[Ref]>> Iterator for AdvertiseV0<R> {
    type Item = Result<Vec<u8>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished {
            return None;
        }
        let refs = self.refs.as_ref();
        let mut out = Vec::new();
        let written = (|| {
            if !self.started && refs.iter().all(|r| r.target.is_null()) {
                self.started = true;
                let line = format!(
                    "{} capabilities^{{}}\0{}\n",
                    ObjectId::null(gix_hash::Kind::Sha1),
                    capabilities_of(refs)
                );
                pkt::data(&mut out, line.as_bytes())?;
            }
            while out.len() < CHUNK {
                let Some(r) = refs.get(self.next) else {
                    out.extend_from_slice(pkt::FLUSH);
                    self.finished = true;
                    break;
                };
                self.next = self.next.saturating_add(1);
                if r.target.is_null() {
                    continue;
                }
                let line = if self.started {
                    format!("{} {}\n", r.target, r.name)
                } else {
                    self.started = true;
                    format!("{} {}\0{}\n", r.target, r.name, capabilities_of(refs))
                };
                pkt::data(&mut out, line.as_bytes())?;
                if let Some(p) = r.peeled {
                    pkt::data(&mut out, format!("{p} {}^{{}}\n", r.name).as_bytes())?;
                }
            }
            Ok(())
        })();
        match written {
            Ok(()) => Some(Ok(out)),
            Err(e) => {
                self.finished = true;
                Some(Err(e))
            }
        }
    }
}

/// The capabilities a v0 client asked for on its `want` lines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct V0Caps {
    pub multi_ack_detailed: bool,
    pub side_band_64k: bool,
    pub ofs_delta: bool,
    pub include_tag: bool,
    /// Accepted; no progress is ever sent.
    pub no_progress: bool,
    /// Accepted, never produced (see [`crate::fetch_v2`]).
    pub thin_pack: bool,
}

/// One parsed v0 `upload-pack` request body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct V0Request {
    pub wants: Vec<ObjectId>,
    pub caps: V0Caps,
    pub shallows: Vec<ObjectId>,
    pub depth: Option<u32>,
    /// The flush-terminated rounds of haves, in order.
    pub rounds: Vec<Vec<ObjectId>>,
    /// The haves before `done`, when the body ends with it.
    pub done: Option<Vec<ObjectId>>,
}

/// Parse a v0 request: `want` lines (capabilities after the id), `shallow`
/// and `deepen` lines, a flush; then rounds of `have` lines, each ended by a
/// flush, the last possibly by `done` instead. Nothing may follow `done`.
pub fn parse_v0(body: &[u8]) -> Result<V0Request, Error> {
    let mut lines = PktLines::new(body);
    let mut req = V0Request::default();
    loop {
        let line = match next(&mut lines)? {
            Some(Pkt::Data(line)) => line,
            Some(Pkt::Flush) => break,
            Some(Pkt::Delim | Pkt::ResponseEnd) => return Err(Error::UnexpectedPacket),
            None => return Err(Error::Truncated),
        };
        if let Some(rest) = line.strip_prefix(b"want ") {
            if req.wants.len() >= MAX_WANTS {
                return Err(Error::TooMany("want"));
            }
            let (id, caps) = match rest.split_first_chunk::<40>() {
                Some((id, caps)) => (&id[..], caps),
                None => (rest, &[][..]),
            };
            req.wants.push(object_id(id)?);
            capabilities(&mut req.caps, caps)?;
        } else if let Some(id) = line.strip_prefix(b"shallow ") {
            push_shallow(&mut req.shallows, id)?;
        } else if let Some(n) = line.strip_prefix(b"deepen ") {
            req.depth = Some(depth(n)?);
        } else {
            deepen_variant(line)?;
            return Err(Error::UnknownArgument);
        }
    }
    if req.wants.is_empty() {
        return Err(Error::NoWant);
    }
    let mut haves = 0usize;
    let mut round = Vec::new();
    loop {
        match next(&mut lines)? {
            Some(Pkt::Data(b"done")) => {
                req.done = Some(round);
                return match lines.next() {
                    None => Ok(req),
                    Some(_) => Err(Error::TrailingData),
                };
            }
            Some(Pkt::Data(line)) => {
                let id = line.strip_prefix(b"have ").ok_or(Error::UnknownArgument)?;
                if haves >= MAX_HAVES {
                    return Err(Error::TooMany("have"));
                }
                haves = haves.saturating_add(1);
                round.push(object_id(id)?);
            }
            Some(Pkt::Flush) => {
                if req.rounds.len() >= MAX_ROUNDS {
                    return Err(Error::TooMany("round"));
                }
                req.rounds.push(std::mem::take(&mut round));
            }
            Some(Pkt::Delim | Pkt::ResponseEnd) => return Err(Error::UnexpectedPacket),
            None if round.is_empty() => return Ok(req),
            None => return Err(Error::Truncated),
        }
    }
}

fn next<'a>(lines: &mut PktLines<'a>) -> Result<Option<Pkt<'a>>, Error> {
    match lines.next().transpose()? {
        Some(Pkt::Data(d)) => Ok(Some(Pkt::Data(d.strip_suffix(b"\n").unwrap_or(d)))),
        other => Ok(other),
    }
}

/// What follows a want's id: nothing, or a space and the capabilities. A
/// client only names what was advertised (plus `agent`); anything else is
/// refused rather than ignored.
fn capabilities(caps: &mut V0Caps, line: &[u8]) -> Result<(), Error> {
    if line.is_empty() {
        return Ok(());
    }
    let list = line.strip_prefix(b" ").ok_or(Error::BadObjectId)?;
    for cap in list.split(|b| *b == b' ').filter(|c| !c.is_empty()) {
        match cap {
            b"multi_ack_detailed" => caps.multi_ack_detailed = true,
            b"side-band-64k" => caps.side_band_64k = true,
            b"ofs-delta" => caps.ofs_delta = true,
            b"include-tag" => caps.include_tag = true,
            b"no-progress" => caps.no_progress = true,
            b"thin-pack" => caps.thin_pack = true,
            b"shallow" => {}
            _ if cap.starts_with(b"agent=") => {}
            _ => match cap.strip_prefix(b"object-format=") {
                Some(b"sha1") => {}
                Some(_) => return Err(Error::ObjectFormat),
                None => return Err(Error::UnknownCapability),
            },
        }
    }
    Ok(())
}

/// Answer one v0 `upload-pack` request from `objects`, `refs` being the
/// advertisement the client saw.
///
/// The answer is, in order: with `deepen`, the `shallow`/`unshallow` lines and
/// a flush; per round, `ACK <id> common` for each have the source holds, an
/// `ACK <id> ready` once every want reaches a common commit, and `NAK`; after
/// `done`, `ACK <last common>` (or `NAK`) and the pack, as in v2, refused as
/// v2 refuses it when it would carry a `held` commit.
pub fn upload_pack_v0<O>(
    body: &[u8],
    refs: &[Ref],
    held: &[ObjectId],
    objects: O,
) -> Result<FetchResponse, Error>
where
    O: gix_pack::Find + Send + Clone + 'static,
{
    let req = parse_v0(body)?;
    if !req.caps.multi_ack_detailed {
        return Err(Error::MultiAckRequired);
    }
    if !req.caps.side_band_64k {
        return Err(Error::SideBandRequired);
    }
    if !req.caps.ofs_delta {
        return Err(Error::OfsDeltaRequired);
    }
    if req.rounds.is_empty() && req.done.is_none() && req.depth.is_none() {
        return Err(Error::Truncated);
    }
    let mut buf = Vec::new();
    fetch::check_reachable(&objects, &req.wants, refs, &mut buf)?;
    let wanted = Wanted::peel(&objects, &req.wants, &mut buf)?;
    let cut = Cut::new(&objects, &wanted.tips, &req.shallows, req.depth, &mut buf)?;

    let mut head = Vec::new();
    if req.depth.is_some() {
        cut.write_lines(&mut head);
        head.extend_from_slice(pkt::FLUSH);
    }
    let mut tips = wanted.tips.clone();
    tips.extend_from_slice(cut.extra_tips());
    let mut talk = Negotiation {
        objects: &objects,
        tips,
        reach: None,
        common: Vec::new(),
        known: HashSet::new(),
        last: None,
    };
    for round in &req.rounds {
        let (got_common, got_other) = talk.haves(round, &mut head, &mut buf)?;
        if got_common && !got_other && talk.ready(&mut buf)? {
            if let Some(last) = talk.last {
                pkt::write(&mut head, format!("ACK {last} ready\n").as_bytes());
            }
        }
        pkt::write(&mut head, b"NAK\n");
    }
    let Some(last_haves) = &req.done else {
        return fetch::respond(head, None, objects);
    };
    talk.haves(last_haves, &mut head, &mut buf)?;
    match talk.last {
        Some(last) => pkt::write(&mut head, format!("ACK {last}\n").as_bytes()),
        None => pkt::write(&mut head, b"NAK\n"),
    }
    let common = talk.common;
    let counts = fetch::count(
        &objects,
        wanted,
        &cut,
        common,
        req.caps.include_tag,
        refs,
        held,
        &mut buf,
    )?;
    fetch::respond(head, Some(counts), objects)
}

/// The haves seen so far in this body, and whether every want reaches one.
struct Negotiation<'o, O> {
    objects: &'o O,
    tips: Vec<ObjectId>,
    reach: Option<Reach>,
    /// The haves the source holds.
    common: Vec<ObjectId>,
    known: HashSet<ObjectId>,
    /// The last of them seen, which `ready` and the answer to `done` name.
    last: Option<ObjectId>,
}

impl<O: gix_pack::Find> Negotiation<'_, O> {
    /// Acknowledge one batch of haves: `(got_common, got_other)`.
    fn haves(
        &mut self,
        haves: &[ObjectId],
        out: &mut Vec<u8>,
        buf: &mut Vec<u8>,
    ) -> Result<(bool, bool), Error> {
        let (mut got_common, mut got_other) = (false, false);
        for have in haves {
            if self.objects.contains(have) {
                got_common = true;
                self.last = Some(*have);
                if self.known.insert(*have) {
                    self.common.push(*have);
                    if let Some(reach) = &mut self.reach {
                        reach.add(self.objects, *have, buf)?;
                    }
                }
                pkt::write(out, format!("ACK {have} common\n").as_bytes());
            } else {
                got_other = true;
                if self.ready(buf)? {
                    pkt::write(out, format!("ACK {have} ready\n").as_bytes());
                }
            }
        }
        Ok((got_common, got_other))
    }

    /// git's `ok_to_give_up`: every want reaches a have in common.
    fn ready(&mut self, buf: &mut Vec<u8>) -> Result<bool, Error> {
        if self.common.is_empty() {
            return Ok(false);
        }
        Ok(self.reach(buf)?.is_some_and(|r| r.all()))
    }

    fn reach(&mut self, buf: &mut Vec<u8>) -> Result<Option<&Reach>, Error> {
        if self.reach.is_none() && !self.common.is_empty() {
            let mut reach = Reach::new(self.objects, &self.tips, buf)?;
            for id in &self.common {
                reach.add(self.objects, *id, buf)?;
            }
            self.reach = Some(reach);
        }
        Ok(self.reach.as_ref())
    }
}

/// Which wants reach a common commit, kept up to date as haves come in: the
/// wants' history with child links, so a new common commit marks its
/// descendants once and the whole negotiation walks the history once, however
/// many haves it reads.
struct Reach {
    children: HashMap<ObjectId, Vec<ObjectId>>,
    tips: HashSet<ObjectId>,
    reached: HashSet<ObjectId>,
    tips_reached: usize,
}

impl Reach {
    fn new<O: gix_pack::Find>(
        objects: &O,
        tips: &[ObjectId],
        buf: &mut Vec<u8>,
    ) -> Result<Self, Error> {
        let mut children: HashMap<ObjectId, Vec<ObjectId>> = HashMap::new();
        let mut seen = HashSet::new();
        let mut queue = tips.to_vec();
        while let Some(id) = queue.pop() {
            if !seen.insert(id) {
                continue;
            }
            for p in fetch::parents(objects, &id, buf)?.unwrap_or_default() {
                children.entry(p).or_default().push(id);
                queue.push(p);
            }
        }
        Ok(Self {
            children,
            tips: tips.iter().copied().collect(),
            reached: HashSet::new(),
            tips_reached: 0,
        })
    }

    /// `have` is common: it and its parents (git marks both) reach it, and so
    /// does every descendant of theirs.
    fn add<O: gix_pack::Find>(
        &mut self,
        objects: &O,
        have: ObjectId,
        buf: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let mut queue = vec![have];
        queue.extend(fetch::parents(objects, &have, buf)?.unwrap_or_default());
        while let Some(id) = queue.pop() {
            if !self.reached.insert(id) {
                continue;
            }
            if self.tips.contains(&id) {
                self.tips_reached = self.tips_reached.saturating_add(1);
            }
            if let Some(children) = self.children.get(&id) {
                queue.extend(children.iter().copied());
            }
        }
        Ok(())
    }

    fn all(&self) -> bool {
        self.tips_reached >= self.tips.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::tests::{head_ref, history, tag_ref, with_tag};

    const A: &str = "1111111111111111111111111111111111111111";
    const CAPS: &str = " multi_ack_detailed side-band-64k ofs-delta include-tag agent=git/2.53.0";

    fn body(lines: &[String]) -> Vec<u8> {
        let mut out = Vec::new();
        for l in lines {
            match l.as_str() {
                "0000" => out.extend_from_slice(b"0000"),
                _ => pkt::write(&mut out, format!("{l}\n").as_bytes()),
            }
        }
        out
    }

    fn want(id: ObjectId) -> String {
        format!("want {id}{CAPS}")
    }

    fn have(id: impl std::fmt::Display) -> String {
        format!("have {id}")
    }

    fn flush() -> String {
        "0000".into()
    }

    fn answer(body: &[u8], refs: &[Ref], db: crate::fetch::tests::Loose) -> Result<Vec<u8>, Error> {
        Ok(upload_pack_v0(body, refs, &[], db)?
            .collect::<Result<Vec<_>, _>>()?
            .concat())
    }

    /// The pkt-lines before the pack, and the pack's object count.
    fn split(out: &[u8]) -> (Vec<String>, Option<u32>) {
        let mut lines = Vec::new();
        let mut pack = Vec::new();
        for pkt in PktLines::new(out) {
            match pkt {
                Ok(Pkt::Data(d)) if d.first() == Some(&1) => pack.extend_from_slice(&d[1..]),
                Ok(Pkt::Data(d)) => lines.push(String::from_utf8_lossy(d).trim_end().to_owned()),
                Ok(_) => lines.push("0000".into()),
                Err(_) => lines.push("bad".into()),
            }
        }
        let count = pack
            .get(8..12)
            .and_then(|c| <[u8; 4]>::try_from(c).ok())
            .map(u32::from_be_bytes);
        (lines, count)
    }

    #[test]
    fn the_advertisement_carries_the_capabilities_peeled_tags_and_head_s_symref() {
        let (_, h) = history(2);
        let mut refs = head_ref(h[1].0);
        refs.insert(
            0,
            Ref {
                name: "HEAD".into(),
                target: h[1].0,
                peeled: None,
                symref_target: Some("refs/heads/main".into()),
            },
        );
        refs.push(Ref {
            name: "refs/tags/v1".into(),
            target: h[0].1,
            peeled: Some(h[0].0),
            symref_target: None,
        });
        let out: Vec<u8> = advertise_v0(&refs[..])
            .collect::<Result<Vec<_>, _>>()
            .unwrap_or_default()
            .concat();
        let lines: Vec<Pkt<'_>> = PktLines::new(&out)
            .collect::<Result<_, _>>()
            .unwrap_or_default();
        let first = format!(
            "{} HEAD\0multi_ack_detailed side-band-64k ofs-delta shallow no-progress include-tag \
             symref=HEAD:refs/heads/main agent=batlehub/{}\n",
            h[1].0,
            env!("CARGO_PKG_VERSION")
        );
        let main = format!("{} refs/heads/main\n", h[1].0);
        let tag = format!("{} refs/tags/v1\n", h[0].1);
        let peeled = format!("{} refs/tags/v1^{{}}\n", h[0].0);
        assert_eq!(
            lines,
            [
                Pkt::Data(first.as_bytes()),
                Pkt::Data(main.as_bytes()),
                Pkt::Data(tag.as_bytes()),
                Pkt::Data(peeled.as_bytes()),
                Pkt::Flush,
            ]
        );
    }

    #[test]
    fn an_empty_advertisement_still_carries_the_capabilities() {
        let out: Vec<u8> = advertise_v0(Vec::new())
            .collect::<Result<Vec<_>, _>>()
            .unwrap_or_default()
            .concat();
        let text = String::from_utf8_lossy(&out);
        assert!(text.starts_with("00"), "{text}");
        assert!(text.contains(
            "0000000000000000000000000000000000000000 capabilities^{}\0multi_ack_detailed"
        ));
        assert!(text.ends_with("0000"));
        // An unborn HEAD alone is the same empty advertisement, no symref.
        let unborn = |rest: Vec<Ref>| {
            let mut refs = vec![Ref {
                name: "HEAD".into(),
                target: ObjectId::null(gix_hash::Kind::Sha1),
                peeled: None,
                symref_target: Some("refs/heads/main".into()),
            }];
            refs.extend(rest);
            advertise_v0(refs)
                .collect::<Result<Vec<_>, _>>()
                .unwrap_or_default()
                .concat()
        };
        assert_eq!(unborn(Vec::new()), out);
        // Beside a branch, the branch carries the capabilities.
        let (_, h) = history(1);
        let text = String::from_utf8_lossy(&unborn(head_ref(h[0].0))).into_owned();
        assert!(
            text.contains(&format!("{} refs/heads/main\0multi_ack", h[0].0)),
            "{text}"
        );
        assert!(!text.contains("HEAD"), "{text}");
    }

    #[test]
    fn a_long_advertisement_streams_in_chunks() {
        let (_, h) = history(1);
        let refs: Vec<Ref> = (0..5_000)
            .map(|i| Ref {
                name: format!("refs/tags/v{i}"),
                target: h[0].0,
                peeled: None,
                symref_target: None,
            })
            .collect();
        let chunks: Vec<Vec<u8>> = advertise_v0(refs)
            .collect::<Result<_, _>>()
            .unwrap_or_default();
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|c| c.len() < CHUNK + MAX_DATA_LEN_PLUS));
        let all = chunks.concat();
        let lines: Vec<Pkt<'_>> = PktLines::new(&all)
            .collect::<Result<_, _>>()
            .unwrap_or_default();
        assert_eq!(lines.len(), 5_001);
    }

    const MAX_DATA_LEN_PLUS: usize = crate::MAX_DATA_LEN + 4;

    fn wants_n(n: usize) -> Vec<String> {
        let mut lines: Vec<String> = (0..n).map(|_| format!("want {A}{CAPS}")).collect();
        lines.push(flush());
        lines.push("done".into());
        lines
    }

    #[test]
    fn want_have_shallow_and_round_bounds_hold_at_and_past_the_limit() {
        assert!(parse_v0(&body(&wants_n(MAX_WANTS))).is_ok());
        assert!(matches!(
            parse_v0(&body(&wants_n(MAX_WANTS + 1))),
            Err(Error::TooMany("want"))
        ));

        let haves = |n: usize| {
            let mut l = vec![format!("want {A}{CAPS}"), flush()];
            l.extend((0..n).map(|_| have(A)));
            l.push("done".into());
            body(&l)
        };
        assert!(parse_v0(&haves(MAX_HAVES)).is_ok());
        assert!(matches!(
            parse_v0(&haves(MAX_HAVES + 1)),
            Err(Error::TooMany("have"))
        ));

        let shallows = |n: usize| {
            let mut l = vec![format!("want {A}{CAPS}")];
            l.extend((0..n).map(|_| format!("shallow {A}")));
            l.push(flush());
            body(&l)
        };
        assert_eq!(
            parse_v0(&shallows(crate::MAX_SHALLOWS))
                .map(|r| r.shallows.len())
                .ok(),
            Some(crate::MAX_SHALLOWS)
        );
        assert!(matches!(
            parse_v0(&shallows(crate::MAX_SHALLOWS + 1)),
            Err(Error::TooMany("shallow"))
        ));

        let rounds = |n: usize| {
            let mut l = vec![format!("want {A}{CAPS}"), flush()];
            for _ in 0..n {
                l.push(have(A));
                l.push(flush());
            }
            body(&l)
        };
        assert_eq!(
            parse_v0(&rounds(MAX_ROUNDS)).map(|r| r.rounds.len()).ok(),
            Some(MAX_ROUNDS)
        );
        assert!(matches!(
            parse_v0(&rounds(MAX_ROUNDS + 1)),
            Err(Error::TooMany("round"))
        ));
    }

    #[test]
    fn deepen_is_served_at_one_and_at_the_bound_and_refused_outside() {
        let deepen = |n: &str| {
            parse_v0(&body(&[
                format!("want {A}{CAPS}"),
                format!("deepen {n}"),
                flush(),
            ]))
        };
        assert_eq!(deepen("1").map(|r| r.depth).ok(), Some(Some(1)));
        assert_eq!(
            deepen("2147483647").map(|r| r.depth).ok(),
            Some(Some(crate::MAX_DEPTH))
        );
        for n in ["0", "2147483648", "-3", "x"] {
            assert!(matches!(deepen(n), Err(Error::Depth)), "{n}");
        }
        let line = |l: &str| parse_v0(&body(&[format!("want {A}{CAPS}"), l.to_owned(), flush()]));
        assert!(matches!(
            line("deepen-since 1700000000"),
            Err(Error::DeepenUnsupported)
        ));
        assert!(matches!(
            line("deepen-not refs/heads/x"),
            Err(Error::DeepenUnsupported)
        ));
        assert!(matches!(
            line("deepen-relative"),
            Err(Error::DeepenUnsupported)
        ));
        assert!(matches!(
            line("filter blob:none"),
            Err(Error::UnknownArgument)
        ));
    }

    #[test]
    fn malformed_bodies_are_refused() {
        type Case = (Vec<String>, fn(&Error) -> bool);
        let cases: Vec<Case> = vec![
            (vec![flush()], |e| matches!(e, Error::NoWant)),
            (vec![format!("want {A}{CAPS}")], |e| {
                matches!(e, Error::Truncated)
            }),
            (vec![format!("want {A} side-band")], |e| {
                matches!(e, Error::UnknownCapability)
            }),
            (vec![format!("want {A} object-format=sha256")], |e| {
                matches!(e, Error::ObjectFormat)
            }),
            (vec![format!("want {A}x")], |e| {
                matches!(e, Error::BadObjectId)
            }),
            (vec![format!("want {A}{CAPS}"), flush(), have(A)], |e| {
                matches!(e, Error::Truncated)
            }),
            (
                vec![format!("want {A}{CAPS}"), flush(), "done".into(), flush()],
                |e| matches!(e, Error::TrailingData),
            ),
            (
                vec![format!("want {A}{CAPS}"), flush(), "ready".into()],
                |e| matches!(e, Error::UnknownArgument),
            ),
        ];
        for (lines, expected) in cases {
            let err = parse_v0(&body(&lines)).err();
            assert!(err.as_ref().is_some_and(expected), "{lines:?} gave {err:?}");
        }
    }

    #[test]
    fn a_v0_client_must_ask_for_the_capabilities_a_stateless_pack_needs() {
        let (db, h) = history(1);
        let refs = head_ref(h[0].0);
        for (caps, expected) in [
            (" side-band-64k ofs-delta", "multi_ack_detailed is required"),
            (" multi_ack_detailed ofs-delta", "side-band-64k is required"),
            (" multi_ack_detailed side-band-64k", "ofs-delta is required"),
        ] {
            let req = body(&[format!("want {}{caps}", h[0].0), flush(), "done".into()]);
            let err = answer(&req, &refs, db.clone()).err().map(|e| e.to_string());
            assert_eq!(err.as_deref(), Some(expected));
        }
    }

    #[test]
    fn a_clone_is_nak_then_the_whole_pack() {
        let (db, h) = history(3);
        let out = answer(
            &body(&[want(h[2].0), flush(), "done".into()]),
            &head_ref(h[2].0),
            db,
        );
        let (lines, count) = split(&out.unwrap_or_default());
        assert_eq!(lines.first().map(String::as_str), Some("NAK"));
        assert_eq!(lines.last().map(String::as_str), Some("0000"));
        assert_eq!(count, Some(9));
    }

    #[test]
    fn a_round_acks_common_haves_then_ready_then_nak_and_sends_no_pack() {
        let (db, h) = history(4);
        let refs = head_ref(h[3].0);
        let out = answer(
            &body(&[want(h[3].0), flush(), have(h[1].0), flush()]),
            &refs,
            db.clone(),
        );
        let (lines, count) = split(&out.unwrap_or_default());
        assert_eq!(
            lines,
            [
                format!("ACK {} common", h[1].0),
                format!("ACK {} ready", h[1].0),
                "NAK".to_owned()
            ]
        );
        assert_eq!(count, None);

        // An unknown have in the round: no ready at the flush, but once the
        // wants reach a common commit an unknown have is answered ready.
        let out = answer(
            &body(&[
                want(h[3].0),
                flush(),
                have(A),
                have(h[1].0),
                have(A),
                flush(),
            ]),
            &refs,
            db.clone(),
        );
        let (lines, _) = split(&out.unwrap_or_default());
        assert_eq!(
            lines,
            [
                format!("ACK {} common", h[1].0),
                format!("ACK {A} ready"),
                "NAK".to_owned()
            ]
        );

        // Nothing in common: NAK alone.
        let out = answer(&body(&[want(h[3].0), flush(), have(A), flush()]), &refs, db);
        assert_eq!(split(&out.unwrap_or_default()).0, ["NAK"]);
    }

    #[test]
    fn rounds_restated_with_done_ack_the_last_common_and_send_what_is_new() {
        let (db, h) = history(4);
        // The second POST of a stateless negotiation: the common have of the
        // first round restated, then done.
        let out = answer(
            &body(&[
                want(h[3].0),
                flush(),
                have(h[0].0),
                have(h[1].0),
                "done".into(),
            ]),
            &head_ref(h[3].0),
            db,
        );
        let (lines, count) = split(&out.unwrap_or_default());
        assert_eq!(
            lines.get(..3),
            Some(
                &[
                    format!("ACK {} common", h[0].0),
                    format!("ACK {} common", h[1].0),
                    format!("ACK {}", h[1].0),
                ][..]
            )
        );
        // Commits 2 and 3, their trees and blobs, and commit 1 with its root
        // tree, which gix-pack's tree diff names as the base it compared with.
        assert_eq!(count, Some(8));
    }

    #[test]
    fn deepen_answers_the_shallow_list_first_on_every_request() {
        let (db, h) = history(5);
        let refs = head_ref(h[4].0);
        // The first POST of a shallow clone: wants and deepen alone.
        let first = answer(
            &body(&[want(h[4].0), "deepen 1".into(), flush()]),
            &refs,
            db.clone(),
        );
        assert_eq!(
            split(&first.unwrap_or_default()).0,
            [format!("shallow {}", h[4].0), "0000".to_owned()]
        );
        // Then done: the shallow list again, NAK, the tip alone.
        let done = answer(
            &body(&[want(h[4].0), "deepen 1".into(), flush(), "done".into()]),
            &refs,
            db.clone(),
        );
        let (lines, count) = split(&done.unwrap_or_default());
        assert_eq!(
            lines.get(..3),
            Some(
                &[
                    format!("shallow {}", h[4].0),
                    "0000".to_owned(),
                    "NAK".to_owned()
                ][..]
            )
        );
        assert_eq!(count, Some(3));

        // Deepening that clone to 3: the old boundary is unshallowed and the
        // two commits behind it sent.
        let deeper = answer(
            &body(&[
                want(h[4].0),
                format!("shallow {}", h[4].0),
                "deepen 3".into(),
                flush(),
                have(h[4].0),
                "done".into(),
            ]),
            &refs,
            db,
        );
        let (lines, count) = split(&deeper.unwrap_or_default());
        assert_eq!(
            lines.get(..5),
            Some(
                &[
                    format!("shallow {}", h[2].0),
                    format!("unshallow {}", h[4].0),
                    "0000".to_owned(),
                    format!("ACK {} common", h[4].0),
                    format!("ACK {}", h[4].0),
                ][..]
            )
        );
        assert_eq!(count, Some(6));
    }

    #[test]
    fn a_want_no_ref_reaches_is_refused_in_v0_too() {
        let (db, h) = history(3);
        let out = answer(
            &body(&[want(h[2].0), flush(), "done".into()]),
            &head_ref(h[1].0),
            db,
        );
        assert!(matches!(out, Err(Error::NotOurRef(id)) if id == h[2].0));
    }

    /// RFC 0056 §4.2, v0: a want naming a filtered tag's object is refused.
    #[test]
    fn a_want_on_a_tag_left_out_of_the_refs_is_refused() {
        let (db, h) = history(2);
        let (db, tag) = with_tag(&db, h[0].0);
        let req = body(&[want(tag), flush(), "done".into()]);
        let filtered = head_ref(h[1].0);
        assert!(matches!(
            answer(&req, &filtered, db.clone()),
            Err(Error::NotOurRef(id)) if id == tag
        ));
        let mut listed = filtered;
        listed.push(tag_ref(tag, h[0].0));
        assert!(answer(&req, &listed, db).is_ok());
    }

    #[test]
    fn a_v0_pack_that_would_carry_a_held_commit_is_refused() {
        let (db, h) = history(3);
        let refs = head_ref(h[2].0);
        let req = body(&[want(h[2].0), flush(), "done".into()]);
        let held = [h[1].0];
        assert!(matches!(
            upload_pack_v0(&req, &refs, &held, db.clone()),
            Err(Error::Withheld(id)) if id == h[1].0
        ));
        let shallow = body(&[want(h[2].0), "deepen 1".into(), flush(), "done".into()]);
        assert!(upload_pack_v0(&shallow, &refs, &held, db).is_ok());
    }
}
