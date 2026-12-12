//! The v2 capability advertisement, the command-request parser and `ls-refs`.

use gix_hash::ObjectId;

use crate::pkt::{self, Pkt, PktLines};
use crate::{Error, Ref};

/// At most this many `want` lines per `fetch` (RFC 0056 §6.1).
pub const MAX_WANTS: usize = 8_192;
/// At most this many `have` lines per `fetch`.
pub const MAX_HAVES: usize = 65_536;
/// At most this many `ref-prefix` lines per `ls-refs`.
pub const MAX_REF_PREFIXES: usize = 64;
/// At most this many `shallow` lines per request.
pub const MAX_SHALLOWS: usize = 8_192;
/// The deepest `deepen <n>` served: `1 ≤ n < 2^31` (RFC 0056 §4.2). git's
/// `--unshallow` sends exactly this, its "infinite" depth.
pub const MAX_DEPTH: u32 = 0x7fff_ffff;

/// A parsed v2 command request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// `command=ls-refs`.
    LsRefs(LsRefsArgs),
    /// `command=fetch`.
    Fetch(FetchArgs),
}

/// The arguments of `ls-refs`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LsRefsArgs {
    /// `symrefs`: show `symref-target:` on symbolic refs.
    pub symrefs: bool,
    /// `peel`: show `peeled:` on annotated tags.
    pub peel: bool,
    /// `ref-prefix` lines; empty means every ref.
    pub ref_prefixes: Vec<String>,
    /// `unborn`: show an unborn `HEAD` as `unborn HEAD`.
    pub unborn: bool,
}

/// The arguments of `fetch` this server accepts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchArgs {
    /// `want` lines.
    pub wants: Vec<ObjectId>,
    /// `have` lines.
    pub haves: Vec<ObjectId>,
    /// `done`: skip negotiation and send the pack.
    pub done: bool,
    /// `thin-pack`. Accepted, but no thin pack is produced (see [`crate::fetch_v2`]).
    pub thin_pack: bool,
    /// `no-progress`. Accepted; no progress is ever sent.
    pub no_progress: bool,
    /// `include-tag`: send annotated tags pointing into the pack.
    pub include_tag: bool,
    /// `ofs-delta`: the client reads offset deltas.
    pub ofs_delta: bool,
    /// `shallow` lines: the commits the client's history is cut at.
    pub shallows: Vec<ObjectId>,
    /// `deepen <n>`.
    pub depth: Option<u32>,
}

/// The capability advertisement, the body of the `info/refs` answer in v2.
pub fn advertise_v2() -> Vec<u8> {
    let mut out = Vec::new();
    for line in [
        "version 2\n".to_owned(),
        format!("agent=batlehub/{}\n", env!("CARGO_PKG_VERSION")),
        "ls-refs=unborn\n".to_owned(),
        "fetch=shallow\n".to_owned(),
        "object-format=sha1\n".to_owned(),
    ] {
        pkt::write(&mut out, line.as_bytes());
    }
    out.extend_from_slice(pkt::FLUSH);
    out
}

/// Parse one v2 command request: `command=…`, capabilities, an optional
/// delimiter and the arguments, then the flush that ends it. Nothing may follow.
pub fn parse_request(body: &[u8]) -> Result<Command, Error> {
    let mut lines = PktLines::new(body);
    let command = match next(&mut lines)? {
        Pkt::Data(line) => match line.strip_prefix(b"command=") {
            Some(b"ls-refs") => Kind::LsRefs,
            Some(b"fetch") => Kind::Fetch,
            _ => return Err(Error::UnknownCommand),
        },
        Pkt::Flush => return Err(Error::EmptyRequest),
        Pkt::Delim | Pkt::ResponseEnd => return Err(Error::UnexpectedPacket),
    };
    let has_args = loop {
        match next(&mut lines)? {
            Pkt::Data(cap) => capability(cap)?,
            Pkt::Delim => break true,
            Pkt::Flush => break false,
            Pkt::ResponseEnd => return Err(Error::UnexpectedPacket),
        }
    };
    let parsed = match command {
        Kind::LsRefs => {
            let mut args = LsRefsArgs::default();
            if has_args {
                each_arg(&mut lines, |arg| ls_refs_arg(&mut args, arg))?;
            }
            Command::LsRefs(args)
        }
        Kind::Fetch => {
            let mut args = FetchArgs::default();
            if has_args {
                each_arg(&mut lines, |arg| fetch_arg(&mut args, arg))?;
            }
            Command::Fetch(args)
        }
    };
    if !lines.is_empty() {
        return Err(Error::TrailingData);
    }
    Ok(parsed)
}

enum Kind {
    LsRefs,
    Fetch,
}

/// The next packet, with the trailing newline of a data line removed.
fn next<'a>(lines: &mut PktLines<'a>) -> Result<Pkt<'a>, Error> {
    match lines.next().ok_or(Error::Truncated)?? {
        Pkt::Data(d) => Ok(Pkt::Data(d.strip_suffix(b"\n").unwrap_or(d))),
        other => Ok(other),
    }
}

fn each_arg(
    lines: &mut PktLines<'_>,
    mut f: impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    loop {
        match next(lines)? {
            Pkt::Data(arg) => f(arg)?,
            Pkt::Flush => return Ok(()),
            Pkt::Delim | Pkt::ResponseEnd => return Err(Error::UnexpectedPacket),
        }
    }
}

/// The capabilities a client may send are the ones advertised, plus `agent`.
fn capability(cap: &[u8]) -> Result<(), Error> {
    if cap.starts_with(b"agent=") {
        return Ok(());
    }
    match cap.strip_prefix(b"object-format=") {
        Some(b"sha1") => Ok(()),
        Some(_) => Err(Error::ObjectFormat),
        None => Err(Error::UnknownCapability),
    }
}

fn ls_refs_arg(args: &mut LsRefsArgs, arg: &[u8]) -> Result<(), Error> {
    match arg {
        b"symrefs" => args.symrefs = true,
        b"peel" => args.peel = true,
        b"unborn" => args.unborn = true,
        _ => {
            let prefix = arg
                .strip_prefix(b"ref-prefix ")
                .ok_or(Error::UnknownArgument)?;
            if args.ref_prefixes.len() >= MAX_REF_PREFIXES {
                return Err(Error::TooMany("ref-prefix"));
            }
            let prefix = std::str::from_utf8(prefix).map_err(|_| Error::UnknownArgument)?;
            args.ref_prefixes.push(prefix.to_owned());
        }
    }
    Ok(())
}

fn fetch_arg(args: &mut FetchArgs, arg: &[u8]) -> Result<(), Error> {
    match arg {
        b"done" => args.done = true,
        b"thin-pack" => args.thin_pack = true,
        b"no-progress" => args.no_progress = true,
        b"include-tag" => args.include_tag = true,
        b"ofs-delta" => args.ofs_delta = true,
        _ => {
            if let Some(id) = arg.strip_prefix(b"want ") {
                if args.wants.len() >= MAX_WANTS {
                    return Err(Error::TooMany("want"));
                }
                args.wants.push(object_id(id)?);
            } else if let Some(id) = arg.strip_prefix(b"have ") {
                if args.haves.len() >= MAX_HAVES {
                    return Err(Error::TooMany("have"));
                }
                args.haves.push(object_id(id)?);
            } else if let Some(id) = arg.strip_prefix(b"shallow ") {
                push_shallow(&mut args.shallows, id)?;
            } else if let Some(n) = arg.strip_prefix(b"deepen ") {
                args.depth = Some(depth(n)?);
            } else {
                deepen_variant(arg)?;
                return Err(Error::UnknownArgument);
            }
        }
    }
    Ok(())
}

pub(crate) fn push_shallow(shallows: &mut Vec<ObjectId>, hex: &[u8]) -> Result<(), Error> {
    if shallows.len() >= MAX_SHALLOWS {
        return Err(Error::TooMany("shallow"));
    }
    shallows.push(object_id(hex)?);
    Ok(())
}

/// `deepen <n>`: decimal digits only, `1..=MAX_DEPTH`.
pub(crate) fn depth(n: &[u8]) -> Result<u32, Error> {
    if n.is_empty() || n.len() > 10 || !n.iter().all(u8::is_ascii_digit) {
        return Err(Error::Depth);
    }
    std::str::from_utf8(n)
        .ok()
        .and_then(|n| n.parse::<u32>().ok())
        .filter(|n| (1..=MAX_DEPTH).contains(n))
        .ok_or(Error::Depth)
}

/// `deepen-since`, `deepen-not` and `deepen-relative` are refused by name
/// (§14 q5), so the client is told why rather than "unknown argument".
pub(crate) fn deepen_variant(arg: &[u8]) -> Result<(), Error> {
    if arg.starts_with(b"deepen-since ")
        || arg.starts_with(b"deepen-not ")
        || arg == b"deepen-relative"
    {
        return Err(Error::DeepenUnsupported);
    }
    Ok(())
}

pub(crate) fn object_id(hex: &[u8]) -> Result<ObjectId, Error> {
    if hex.len() != 40 {
        return Err(Error::BadObjectId);
    }
    ObjectId::from_hex(hex).map_err(|_| Error::BadObjectId)
}

/// Answer `ls-refs`: one line per ref matching a prefix, then a flush. An
/// unborn `HEAD` (a null target) is `unborn HEAD symref-target:<branch>`, sent
/// as git sends it: only when the client asked for both `unborn` and
/// `symrefs`.
pub fn ls_refs(args: &LsRefsArgs, refs: &[Ref]) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    for r in refs.iter().filter(|r| {
        args.ref_prefixes.is_empty()
            || args
                .ref_prefixes
                .iter()
                .any(|p| r.name.starts_with(p.as_str()))
    }) {
        let mut line = if !r.target.is_null() {
            format!("{} {}", r.target, r.name)
        } else if args.unborn && args.symrefs && r.symref_target.is_some() {
            format!("unborn {}", r.name)
        } else {
            continue;
        };
        if let (true, Some(t)) = (args.symrefs, &r.symref_target) {
            line.push_str(" symref-target:");
            line.push_str(t);
        }
        if let (true, Some(p)) = (args.peel, &r.peeled) {
            line.push_str(&format!(" peeled:{p}"));
        }
        line.push('\n');
        pkt::data(&mut out, line.as_bytes())?;
    }
    out.extend_from_slice(pkt::FLUSH);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "1111111111111111111111111111111111111111";
    const B: &str = "2222222222222222222222222222222222222222";

    fn body(lines: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for l in lines {
            match *l {
                "0000" | "0001" | "0002" => out.extend_from_slice(l.as_bytes()),
                _ => pkt::write(&mut out, format!("{l}\n").as_bytes()),
            }
        }
        out
    }

    fn fetch_with(arg: &str, n: usize) -> Vec<u8> {
        let mut lines = vec!["command=fetch", "0001"];
        let args: Vec<String> = (0..n).map(|_| format!("{arg} {A}")).collect();
        lines.extend(args.iter().map(String::as_str));
        lines.push("0000");
        body(&lines)
    }

    fn id(hex: &str) -> ObjectId {
        ObjectId::from_hex(hex.as_bytes()).unwrap_or_else(|_| ObjectId::null(gix_hash::Kind::Sha1))
    }

    #[test]
    fn advertisement_is_v2() {
        let adv = advertise_v2();
        let lines: Vec<_> = PktLines::new(&adv)
            .collect::<Result<_, _>>()
            .unwrap_or_default();
        assert_eq!(lines.first(), Some(&Pkt::Data(b"version 2\n")));
        assert!(lines.contains(&Pkt::Data(b"ls-refs=unborn\n")));
        assert!(lines.contains(&Pkt::Data(b"fetch=shallow\n")));
        assert_eq!(lines.last(), Some(&Pkt::Flush));
    }

    #[test]
    fn parses_ls_refs_as_git_sends_it() {
        let req = body(&[
            "command=ls-refs",
            "agent=git/2.53.0",
            "object-format=sha1",
            "0001",
            "peel",
            "symrefs",
            "unborn",
            "ref-prefix HEAD",
            "ref-prefix refs/heads/",
            "0000",
        ]);
        let Ok(Command::LsRefs(args)) = parse_request(&req) else {
            panic!("ls-refs not parsed");
        };
        assert!(args.peel && args.symrefs && args.unborn);
        assert_eq!(args.ref_prefixes, ["HEAD", "refs/heads/"]);
    }

    #[test]
    fn parses_fetch_as_git_sends_it() {
        let req = body(&[
            "command=fetch",
            "agent=git/2.53.0",
            "0001",
            "thin-pack",
            "no-progress",
            "include-tag",
            "ofs-delta",
            &format!("want {A}"),
            &format!("have {B}"),
            "done",
            "0000",
        ]);
        let Ok(Command::Fetch(args)) = parse_request(&req) else {
            panic!("fetch not parsed");
        };
        assert_eq!(args.wants, [id(A)]);
        assert_eq!(args.haves, [id(B)]);
        assert!(args.done && args.thin_pack && args.no_progress && args.include_tag);
    }

    #[test]
    fn a_command_without_arguments_parses() {
        let req = body(&["command=ls-refs", "0000"]);
        assert_eq!(
            parse_request(&req).ok(),
            Some(Command::LsRefs(LsRefsArgs::default()))
        );
    }

    #[test]
    fn unknown_commands_capabilities_and_arguments_are_refused() {
        type Case<'a> = (&'a [&'a str], fn(&Error) -> bool);
        let cases: &[Case<'_>] = &[
            (&["command=push", "0000"], |e| {
                matches!(e, Error::UnknownCommand)
            }),
            (&["command=fetch", "session-id=x", "0000"], |e| {
                matches!(e, Error::UnknownCapability)
            }),
            (&["command=fetch", "object-format=sha256", "0000"], |e| {
                matches!(e, Error::ObjectFormat)
            }),
            (
                &["command=fetch", "0001", "filter blob:none", "0000"],
                |e| matches!(e, Error::UnknownArgument),
            ),
            (&["command=fetch", "0001", "wait-for-done", "0000"], |e| {
                matches!(e, Error::UnknownArgument)
            }),
            (&["command=ls-refs", "0001", "unborn-all", "0000"], |e| {
                matches!(e, Error::UnknownArgument)
            }),
            (&["command=fetch", "0001", "deepen 0", "0000"], |e| {
                matches!(e, Error::Depth)
            }),
            (&["command=fetch", "0001", "deepen-since 1", "0000"], |e| {
                matches!(e, Error::DeepenUnsupported)
            }),
            (&["command=fetch", "0001", "deepen-not v1", "0000"], |e| {
                matches!(e, Error::DeepenUnsupported)
            }),
            (&["command=fetch", "0001", "deepen-relative", "0000"], |e| {
                matches!(e, Error::DeepenUnsupported)
            }),
            (&["command=fetch", "0001", "shallow 12", "0000"], |e| {
                matches!(e, Error::BadObjectId)
            }),
            (&["command=fetch", "0001", "want 12", "0000"], |e| {
                matches!(e, Error::BadObjectId)
            }),
            (&["0000"], |e| matches!(e, Error::EmptyRequest)),
            (&["command=fetch", "0001"], |e| {
                matches!(e, Error::Truncated)
            }),
            (&["command=fetch", "0001", "0001", "0000"], |e| {
                matches!(e, Error::UnexpectedPacket)
            }),
            (&["command=fetch", "0000", "0000"], |e| {
                matches!(e, Error::TrailingData)
            }),
        ];
        for (lines, expected) in cases {
            let err = parse_request(&body(lines)).err();
            assert!(err.as_ref().is_some_and(expected), "{lines:?} gave {err:?}");
        }
    }

    #[test]
    fn shallow_bound_holds_at_and_past_the_limit() {
        let Ok(Command::Fetch(args)) = parse_request(&fetch_with("shallow", MAX_SHALLOWS)) else {
            panic!("shallow lines not parsed");
        };
        assert_eq!(args.shallows.len(), MAX_SHALLOWS);
        assert!(matches!(
            parse_request(&fetch_with("shallow", MAX_SHALLOWS + 1)),
            Err(Error::TooMany("shallow"))
        ));
    }

    #[test]
    fn deepen_is_served_from_one_to_the_bound_and_refused_outside() {
        let deepen = |n: &str| {
            parse_request(&body(&[
                "command=fetch",
                "0001",
                &format!("deepen {n}"),
                "0000",
            ]))
        };
        for (n, expected) in [("1", 1), ("2147483647", MAX_DEPTH)] {
            let Ok(Command::Fetch(args)) = deepen(n) else {
                panic!("deepen {n} refused");
            };
            assert_eq!(args.depth, Some(expected));
        }
        for n in [
            "0",
            "2147483648",
            "4294967296",
            "99999999999",
            "-1",
            "+1",
            "1a",
            "",
            " 1",
        ] {
            assert!(matches!(deepen(n), Err(Error::Depth)), "deepen {n:?}");
        }
    }

    #[test]
    fn want_bound_holds_at_and_past_the_limit() {
        assert!(parse_request(&fetch_with("want", MAX_WANTS)).is_ok());
        assert!(matches!(
            parse_request(&fetch_with("want", MAX_WANTS + 1)),
            Err(Error::TooMany("want"))
        ));
    }

    #[test]
    fn have_bound_holds_at_and_past_the_limit() {
        assert!(parse_request(&fetch_with("have", MAX_HAVES)).is_ok());
        assert!(matches!(
            parse_request(&fetch_with("have", MAX_HAVES + 1)),
            Err(Error::TooMany("have"))
        ));
    }

    #[test]
    fn ref_prefix_bound_holds_at_and_past_the_limit() {
        let req = |n: usize| {
            let prefixes: Vec<String> = (0..n).map(|i| format!("ref-prefix refs/{i}")).collect();
            let mut lines = vec!["command=ls-refs", "0001"];
            lines.extend(prefixes.iter().map(String::as_str));
            lines.push("0000");
            body(&lines)
        };
        assert!(parse_request(&req(MAX_REF_PREFIXES)).is_ok());
        assert!(matches!(
            parse_request(&req(MAX_REF_PREFIXES + 1)),
            Err(Error::TooMany("ref-prefix"))
        ));
    }

    #[test]
    fn ls_refs_filters_by_prefix_and_shows_attributes_on_request() {
        let refs = [
            Ref {
                name: "HEAD".into(),
                target: id(A),
                peeled: None,
                symref_target: Some("refs/heads/main".into()),
            },
            Ref {
                name: "refs/heads/main".into(),
                target: id(A),
                peeled: None,
                symref_target: None,
            },
            Ref {
                name: "refs/tags/v1".into(),
                target: id(B),
                peeled: Some(id(A)),
                symref_target: None,
            },
        ];
        let args = LsRefsArgs {
            symrefs: true,
            peel: true,
            ref_prefixes: vec!["HEAD".into(), "refs/tags/".into()],
            unborn: false,
        };
        let out = ls_refs(&args, &refs).unwrap_or_default();
        let expected = body(&[
            &format!("{A} HEAD symref-target:refs/heads/main"),
            &format!("{B} refs/tags/v1 peeled:{A}"),
            "0000",
        ]);
        assert_eq!(out, expected);

        let bare = ls_refs(&LsRefsArgs::default(), &refs).unwrap_or_default();
        assert_eq!(
            bare,
            body(&[
                &format!("{A} HEAD"),
                &format!("{A} refs/heads/main"),
                &format!("{B} refs/tags/v1"),
                "0000"
            ])
        );
    }

    #[test]
    fn err_pkt_is_one_line() {
        assert_eq!(Error::UnknownCommand.to_pkt(), b"0018ERR unknown command\n");
    }

    #[test]
    fn an_unborn_head_is_listed_only_with_unborn_and_symrefs() {
        let refs = [
            Ref {
                name: "HEAD".into(),
                target: ObjectId::null(gix_hash::Kind::Sha1),
                peeled: None,
                symref_target: Some("refs/heads/main".into()),
            },
            Ref {
                name: "refs/heads/dev".into(),
                target: id(A),
                peeled: None,
                symref_target: None,
            },
        ];
        let both = LsRefsArgs {
            symrefs: true,
            unborn: true,
            ..LsRefsArgs::default()
        };
        assert_eq!(
            ls_refs(&both, &refs).unwrap_or_default(),
            body(&[
                "unborn HEAD symref-target:refs/heads/main",
                &format!("{A} refs/heads/dev"),
                "0000"
            ])
        );
        let dev = body(&[&format!("{A} refs/heads/dev"), "0000"]);
        for args in [
            LsRefsArgs {
                symrefs: true,
                ..LsRefsArgs::default()
            },
            LsRefsArgs {
                unborn: true,
                ..LsRefsArgs::default()
            },
            LsRefsArgs {
                ref_prefixes: vec!["refs/".into()],
                ..both.clone()
            },
        ] {
            assert_eq!(ls_refs(&args, &refs).unwrap_or_default(), dev);
        }
    }
}
