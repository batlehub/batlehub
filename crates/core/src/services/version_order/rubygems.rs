//! RubyGems' version order, `Gem::Version#<=>`: what `gem install` and Bundler
//! use to pick the newest release.
//!
//! A version is a list of numeric and alphabetic segments (`1.0.0.pre.2` is
//! `[1, 0, 0, "pre", 2]`, and `-` reads as `.pre.`). Trailing zeros of the
//! release part and of the pre-release part are dropped, a missing segment
//! counts as `0`, and a letter segment sorts below a number, which is what
//! makes any version with a letter a pre-release of the one without.

use std::cmp::Ordering;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Seg {
    /// Digits with leading zeros dropped; compared by length then text.
    Num(String),
    Str(String),
}

static ZERO: Seg = Seg::Num(String::new());

fn is_zero(s: &Seg) -> bool {
    matches!(s, Seg::Num(n) if n.is_empty())
}

/// `Gem::Version::ANCHORED_VERSION_PATTERN`, checked by hand.
fn is_valid(v: &str) -> bool {
    let (release, pre) = match v.split_once('-') {
        Some((r, p)) => (r, Some(p)),
        None => (v, None),
    };
    let mut parts = release.split('.');
    let first_ok = parts
        .next()
        .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    first_ok
        && parts.all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric()))
        && pre.is_none_or(|p| {
            p.split('.')
                .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        })
}

fn canonical_segments(raw: &str) -> Option<Vec<Seg>> {
    let v = raw.trim();
    // `Gem::Version.new("")` is version `0`.
    if v.is_empty() {
        return Some(Vec::new());
    }
    if !is_valid(v) {
        return None;
    }
    let v = v.replace('-', ".pre.");
    let mut segs = Vec::new();
    let mut cur = String::new();
    let mut cur_digit = false;
    let flush = |cur: &mut String, digit: bool, segs: &mut Vec<Seg>| {
        if !cur.is_empty() {
            segs.push(if digit {
                Seg::Num(cur.trim_start_matches('0').to_owned())
            } else {
                Seg::Str(std::mem::take(cur))
            });
            cur.clear();
        }
    };
    for c in v.chars() {
        if c.is_ascii_alphanumeric() {
            let digit = c.is_ascii_digit();
            if !cur.is_empty() && digit != cur_digit {
                flush(&mut cur, cur_digit, &mut segs);
            }
            cur_digit = digit;
            cur.push(c);
        } else {
            flush(&mut cur, cur_digit, &mut segs);
        }
    }
    flush(&mut cur, cur_digit, &mut segs);

    let split = segs
        .iter()
        .position(|s| matches!(s, Seg::Str(_)))
        .unwrap_or(segs.len());
    let mut pre = segs.split_off(split);
    while segs.last().is_some_and(is_zero) {
        segs.pop();
    }
    while pre.last().is_some_and(is_zero) {
        pre.pop();
    }
    segs.extend(pre);
    Some(segs)
}

/// RubyGems' order of `a` and `b`, oldest first. `None` when either is not a
/// valid gem version, for the caller's fallback.
pub fn cmp(a: &str, b: &str) -> Option<Ordering> {
    let (a, b) = (canonical_segments(a)?, canonical_segments(b)?);
    for i in 0..a.len().max(b.len()) {
        let l = a.get(i).unwrap_or(&ZERO);
        let r = b.get(i).unwrap_or(&ZERO);
        let ord = match (l, r) {
            (Seg::Num(x), Seg::Num(y)) => x.len().cmp(&y.len()).then_with(|| x.cmp(y)),
            (Seg::Str(_), Seg::Num(_)) => Ordering::Less,
            (Seg::Num(_), Seg::Str(_)) => Ordering::Greater,
            (Seg::Str(x), Seg::Str(y)) => x.cmp(y),
        };
        if ord != Ordering::Equal {
            return Some(ord);
        }
    }
    Some(Ordering::Equal)
}

#[cfg(test)]
mod tests {
    use super::cmp;
    use std::cmp::Ordering;

    /// Cases from RubyGems' own `test_gem_version.rb` (`test_spaceship`,
    /// `test_prerelease`).
    #[test]
    fn the_rubygems_fixtures_hold() {
        for (a, b, ord) in [
            ("1.0", "1.0.0", Ordering::Equal),
            ("1.0", "1.0.a", Ordering::Greater),
            ("1.8.2", "0.0.0", Ordering::Greater),
            ("1.8.2", "1.8.2.a", Ordering::Greater),
            ("1.8.2.b", "1.8.2.a", Ordering::Greater),
            ("1.8.2.a", "1.8.2", Ordering::Less),
            ("1.8.2.a10", "1.8.2.a9", Ordering::Greater),
            ("", "0", Ordering::Equal),
            ("0.beta.1", "0.0.beta.1", Ordering::Equal),
            ("0.0.beta", "0.0.beta.1", Ordering::Less),
            ("0.0.beta", "0.beta.1", Ordering::Less),
            ("5.a", "5.0.0.rc2", Ordering::Less),
            ("5.x", "5.0.0.rc2", Ordering::Greater),
            ("1.0.0-rc1", "1.0.0", Ordering::Less),
            ("1.0.0-rc1", "1.0.0.pre.rc1", Ordering::Equal),
            ("1.10", "1.9", Ordering::Greater),
        ] {
            assert_eq!(cmp(a, b), Some(ord), "{a} <=> {b}");
        }
    }

    #[test]
    fn a_malformed_version_is_none() {
        assert_eq!(cmp("junk", "1.0"), None);
        assert_eq!(cmp("1.0", "1..0"), None);
    }
}
