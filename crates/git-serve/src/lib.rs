//! The server half of git's smart protocol, versions 2 and 0 (RFC 0056 §6.1).
//!
//! No I/O of its own: the caller hands in the request body, the ref view (an
//! already filtered list of [`Ref`]) and an object source implementing
//! [`gix_pack::Find`]; this crate answers with the bytes to send back. The
//! transport framing that is not git's own (HTTP, or the `0002` response-end
//! packet a stateless-connect helper adds) is the caller's.
//!
//! v2: the capability advertisement, `ls-refs` and `fetch`; v0: the ref
//! advertisement and the stateless `multi_ack_detailed` negotiation. Both
//! serve `deepen <n>` and `shallow`; `deepen-since`, `deepen-not`,
//! `deepen-relative`, `filter` and every other unknown argument are refused
//! with `ERR`, never ignored.

mod fetch;
mod pkt;
mod request;
mod v0;

pub use fetch::{fetch_v2, without_held, FetchResponse};
pub use pkt::{Pkt, PktLines, MAX_DATA_LEN};
pub use request::{
    advertise_v2, ls_refs, parse_request, Command, FetchArgs, LsRefsArgs, MAX_DEPTH, MAX_HAVES,
    MAX_REF_PREFIXES, MAX_SHALLOWS, MAX_WANTS,
};
pub use v0::{advertise_v0, parse_v0, upload_pack_v0, AdvertiseV0, V0Caps, V0Request, MAX_ROUNDS};

use gix_hash::ObjectId;

/// One advertised ref, as the caller's (already filtered) ref view holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ref {
    /// Full name, e.g. `refs/heads/main` or `HEAD`.
    pub name: String,
    /// The object the ref points at; null for an unborn `HEAD`, whose
    /// `symref_target` names a branch that does not exist.
    pub target: ObjectId,
    /// For an annotated tag, the object the tag chain ends at.
    pub peeled: Option<ObjectId>,
    /// For a symbolic ref such as `HEAD`, the ref it points to.
    pub symref_target: Option<String>,
}

/// Why a request was refused. Every `Display` text is fixed (RFC 0056 §7.3):
/// none echoes request bytes beyond an object id the client sent itself.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A pkt-line header is not four hex digits, or is a reserved length.
    #[error("malformed pkt-line")]
    PktLine,
    /// The body ends in the middle of a pkt-line, or without its flush.
    #[error("truncated request")]
    Truncated,
    /// Bytes follow the request's final flush packet.
    #[error("data after the end of the request")]
    TrailingData,
    /// A packet appears where the grammar does not allow it.
    #[error("unexpected packet in request")]
    UnexpectedPacket,
    /// The request is a lone flush packet.
    #[error("empty request")]
    EmptyRequest,
    /// A command other than `ls-refs` or `fetch`.
    #[error("unknown command")]
    UnknownCommand,
    /// A capability line this server did not advertise.
    #[error("unknown capability")]
    UnknownCapability,
    /// An `object-format` other than `sha1`.
    #[error("unsupported object format")]
    ObjectFormat,
    /// A command argument this server does not know or did not advertise.
    #[error("unknown argument")]
    UnknownArgument,
    /// `deepen-since`, `deepen-not` or `deepen-relative` (§14 q5).
    #[error("deepen-since, deepen-not and deepen-relative are not supported")]
    DeepenUnsupported,
    /// A `deepen` outside `1..2^31`, or not a decimal number.
    #[error("deepen must be between 1 and 2147483647")]
    Depth,
    /// A v0 client that did not ask for `multi_ack_detailed`, the only
    /// negotiation a stateless server can hold.
    #[error("multi_ack_detailed is required")]
    MultiAckRequired,
    /// A v0 client that did not ask for `side-band-64k`.
    #[error("side-band-64k is required")]
    SideBandRequired,
    /// More lines of one kind than §6.1 allows.
    #[error("too many {0} lines")]
    TooMany(&'static str),
    /// An object id that is not 40 lowercase-or-uppercase hex digits.
    #[error("malformed object id")]
    BadObjectId,
    /// The client did not send `ofs-delta`, and the deltas copied from the
    /// mirror's packs are offset deltas.
    #[error("ofs-delta is required")]
    OfsDeltaRequired,
    /// A `fetch` without any `want`.
    #[error("no want")]
    NoWant,
    /// A want that no advertised ref reaches.
    #[error("upload-pack: not our ref {0}")]
    NotOurRef(ObjectId),
    /// A want whose tag chain is deeper than 16.
    #[error("upload-pack: unsupported want {0}")]
    UnsupportedWant(ObjectId),
    /// The pack would carry a commit the caller holds (RFC 0018 verdict):
    /// a want of it, or of a descendant whose history down to the cut and
    /// beyond the haves contains it.
    #[error("upload-pack: commit {0} is held")]
    Withheld(ObjectId),
    /// An advertised ref too long for one pkt-line.
    #[error("line too long")]
    LineTooLong,
    /// The object source failed, or holds a corrupt or incomplete object graph.
    #[error("internal error")]
    Odb(#[source] gix_error::Error),
}

impl Error {
    /// The `ERR` pkt-line to answer with in place of the response.
    pub fn to_pkt(&self) -> Vec<u8> {
        let line = format!("ERR {self}\n");
        let payload = line.as_bytes();
        let mut out = Vec::new();
        pkt::write(&mut out, payload.get(..MAX_DATA_LEN).unwrap_or(payload));
        out
    }
}
