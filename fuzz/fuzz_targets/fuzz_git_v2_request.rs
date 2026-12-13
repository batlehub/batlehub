#![no_main]

use libfuzzer_sys::fuzz_target;

use batlehub_git_serve::{
    ls_refs, parse_request, Command, Ref, MAX_HAVES, MAX_REF_PREFIXES, MAX_WANTS,
};

// The v2 command request is the first thing a git client controls (RFC 0056
// §7.3): whatever it sends, the parser answers a bounded `Command` or an
// error, and an error always renders as one `ERR` pkt-line.
fuzz_target!(|body: &[u8]| {
    match parse_request(body) {
        Ok(Command::Fetch(args)) => {
            assert!(args.wants.len() <= MAX_WANTS);
            assert!(args.haves.len() <= MAX_HAVES);
        }
        Ok(Command::LsRefs(args)) => {
            assert!(args.ref_prefixes.len() <= MAX_REF_PREFIXES);
            // An unborn HEAD (a null target) and a branch: `unborn`,
            // `symrefs` and the prefixes decide which are listed.
            let refs = [
                Ref {
                    name: "HEAD".into(),
                    target: gix_hash::ObjectId::null(gix_hash::Kind::Sha1),
                    peeled: None,
                    symref_target: Some("refs/heads/trunk".into()),
                },
                Ref {
                    name: "refs/heads/main".into(),
                    target: gix_hash::ObjectId::empty_tree(gix_hash::Kind::Sha1),
                    peeled: None,
                    symref_target: None,
                },
            ];
            let out = ls_refs(&args, &refs).expect("a short ref always fits a pkt-line");
            assert!(out.ends_with(b"0000"));
        }
        Err(e) => {
            let pkt = e.to_pkt();
            assert!(pkt.len() <= 65_520 && pkt.get(4..8) == Some(&b"ERR "[..]));
        }
    }
});
