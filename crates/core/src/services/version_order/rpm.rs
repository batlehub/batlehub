//! RPM's version order, `rpmvercmp` over `[epoch:]version[-release]`, as
//! `rpm --eval '%{lua: print(rpm.vercmp(a, b))}'` and dnf compare them.
//!
//! Segments are maximal runs of digits or of letters; everything else only
//! separates them. A numeric segment beats an alphabetic one, `~` sorts before
//! everything (even the end, `1.0~rc1 < 1.0`), and `^` after the end but before
//! any further segment (`1.0 < 1.0^post1 < 1.0.1`).

use std::cmp::Ordering;

fn split(v: &str) -> (&str, &str, &str) {
    let (epoch, rest) = match v.split_once(':') {
        Some((e, r)) if !e.is_empty() && e.bytes().all(|b| b.is_ascii_digit()) => (e, r),
        _ => ("", v),
    };
    match rest.rsplit_once('-') {
        Some((version, release)) => (epoch, version, release),
        None => (epoch, rest, ""),
    }
}

fn rpmvercmp(a: &[u8], b: &[u8]) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    let sep = |c: u8| !c.is_ascii_alphanumeric() && c != b'~' && c != b'^';
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        while a.get(i).is_some_and(|&c| sep(c)) {
            i += 1;
        }
        while b.get(j).is_some_and(|&c| sep(c)) {
            j += 1;
        }
        let (ca, cb) = (a.get(i).copied(), b.get(j).copied());
        if ca == Some(b'~') || cb == Some(b'~') {
            if ca != Some(b'~') {
                return Ordering::Greater;
            }
            if cb != Some(b'~') {
                return Ordering::Less;
            }
            i += 1;
            j += 1;
            continue;
        }
        if ca == Some(b'^') || cb == Some(b'^') {
            if ca.is_none() {
                return Ordering::Less;
            }
            if cb.is_none() {
                return Ordering::Greater;
            }
            if ca != Some(b'^') {
                return Ordering::Greater;
            }
            if cb != Some(b'^') {
                return Ordering::Less;
            }
            i += 1;
            j += 1;
            continue;
        }
        let (Some(first), Some(_)) = (ca, cb) else {
            break;
        };
        let numeric = first.is_ascii_digit();
        let run = |s: &[u8], start: usize| {
            let mut end = start;
            while s.get(end).is_some_and(|c| {
                if numeric {
                    c.is_ascii_digit()
                } else {
                    c.is_ascii_alphabetic()
                }
            }) {
                end += 1;
            }
            end
        };
        let (ei, ej) = (run(a, i), run(b, j));
        if ej == j {
            // `b` has a segment of the other kind here: numeric beats alpha.
            return if numeric {
                Ordering::Greater
            } else {
                Ordering::Less
            };
        }
        let (mut sa, mut sb) = (
            a.get(i..ei).unwrap_or_default(),
            b.get(j..ej).unwrap_or_default(),
        );
        if numeric {
            while sa.first() == Some(&b'0') {
                sa = sa.get(1..).unwrap_or_default();
            }
            while sb.first() == Some(&b'0') {
                sb = sb.get(1..).unwrap_or_default();
            }
            match sa.len().cmp(&sb.len()) {
                Ordering::Equal => {}
                other => return other,
            }
        }
        match sa.cmp(sb) {
            Ordering::Equal => {}
            other => return other,
        }
        i = ei;
        j = ej;
    }
    match (i >= a.len(), j >= b.len()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less,
        _ => Ordering::Greater,
    }
}

fn cmp_number(a: &str, b: &str) -> Ordering {
    let (a, b) = (a.trim_start_matches('0'), b.trim_start_matches('0'));
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

/// RPM's order of `a` and `b`, oldest first. A missing epoch is `0`.
pub fn cmp(a: &str, b: &str) -> Ordering {
    let (ea, va, ra) = split(a);
    let (eb, vb, rb) = split(b);
    cmp_number(ea, eb)
        .then_with(|| rpmvercmp(va.as_bytes(), vb.as_bytes()))
        .then_with(|| rpmvercmp(ra.as_bytes(), rb.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::cmp;
    use std::cmp::Ordering;

    /// Cases from rpm's `tests/rpmvercmp.at`.
    #[test]
    fn the_rpmvercmp_fixtures_hold() {
        for (a, b, ord) in [
            ("1.0", "1.0", Ordering::Equal),
            ("1.0", "2.0", Ordering::Less),
            ("2.0.1", "2.0", Ordering::Greater),
            ("2.0", "2.0.1a", Ordering::Less),
            ("5.5p1", "5.5p2", Ordering::Less),
            ("5.5p10", "5.5p1", Ordering::Greater),
            ("10xyz", "10.1xyz", Ordering::Less),
            ("xyz10", "xyz10.1", Ordering::Less),
            ("xyz.4", "8", Ordering::Less),
            ("5.5p1", "5.5.p1", Ordering::Equal),
            ("10b2", "10a1", Ordering::Greater),
            ("1.0010", "1.9", Ordering::Greater),
            ("1.05", "1.5", Ordering::Equal),
            ("1.0", "1", Ordering::Greater),
            ("2.50", "2.5", Ordering::Greater),
            ("fc4", "fc.4", Ordering::Equal),
            ("FC5", "fc4", Ordering::Less),
            ("2a", "2.0", Ordering::Less),
            ("1.0~rc1", "1.0", Ordering::Less),
            ("1.0~rc1", "1.0~rc2", Ordering::Less),
            ("1.0~rc1~git123", "1.0~rc1", Ordering::Less),
            ("1.0^", "1.0", Ordering::Greater),
            ("1.0^git1", "1.0^git2", Ordering::Less),
            ("1.0^git1", "1.01", Ordering::Less),
            ("1.0^20160101", "1.0.1", Ordering::Less),
            ("1.0~rc1^git1", "1.0~rc1", Ordering::Greater),
            ("1:1.0-1", "2.0-1", Ordering::Greater),
            ("1.0-10", "1.0-9", Ordering::Greater),
        ] {
            assert_eq!(cmp(a, b), ord, "{a} vs {b}");
            assert_eq!(cmp(b, a), ord.reverse(), "{b} vs {a}");
        }
    }
}
