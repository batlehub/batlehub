//! Debian's version order, `dpkg --compare-versions`: `[epoch:]upstream[-revision]`,
//! the epoch compared as a number, then the upstream version and the revision
//! each with `verrevcmp`, in which `~` sorts before anything, even the end of
//! the string (`1.0~rc1 < 1.0`), and letters sort before other symbols.

use std::cmp::Ordering;

fn split(v: &str) -> (&str, &str, &str) {
    let (epoch, rest) = match v.split_once(':') {
        Some((e, r)) if !e.is_empty() && e.bytes().all(|b| b.is_ascii_digit()) => (e, r),
        _ => ("", v),
    };
    match rest.rsplit_once('-') {
        Some((upstream, revision)) => (epoch, upstream, revision),
        None => (epoch, rest, ""),
    }
}

/// dpkg's `order()`: a digit or the end is 0, a letter its code, `~` is -1,
/// anything else its code plus 256.
fn order(c: Option<u8>) -> i32 {
    match c {
        None => 0,
        Some(c) if c.is_ascii_digit() => 0,
        Some(c) if c.is_ascii_alphabetic() => i32::from(c),
        Some(b'~') => -1,
        Some(c) => i32::from(c) + 256,
    }
}

fn verrevcmp(a: &[u8], b: &[u8]) -> Ordering {
    let (mut i, mut j) = (0, 0);
    let digit = |s: &[u8], k: usize| s.get(k).is_some_and(u8::is_ascii_digit);
    while i < a.len() || j < b.len() {
        while (i < a.len() && !digit(a, i)) || (j < b.len() && !digit(b, j)) {
            let (ac, bc) = (order(a.get(i).copied()), order(b.get(j).copied()));
            if ac != bc {
                return ac.cmp(&bc);
            }
            i += 1;
            j += 1;
        }
        while a.get(i) == Some(&b'0') {
            i += 1;
        }
        while b.get(j) == Some(&b'0') {
            j += 1;
        }
        let mut first_diff = Ordering::Equal;
        while digit(a, i) && digit(b, j) {
            if first_diff == Ordering::Equal {
                first_diff = a.get(i).cmp(&b.get(j));
            }
            i += 1;
            j += 1;
        }
        if digit(a, i) {
            return Ordering::Greater;
        }
        if digit(b, j) {
            return Ordering::Less;
        }
        if first_diff != Ordering::Equal {
            return first_diff;
        }
    }
    Ordering::Equal
}

fn cmp_number(a: &str, b: &str) -> Ordering {
    let (a, b) = (a.trim_start_matches('0'), b.trim_start_matches('0'));
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

/// Debian's order of `a` and `b`, oldest first.
pub fn cmp(a: &str, b: &str) -> Ordering {
    let (ea, ua, ra) = split(a);
    let (eb, ub, rb) = split(b);
    cmp_number(ea, eb)
        .then_with(|| verrevcmp(ua.as_bytes(), ub.as_bytes()))
        .then_with(|| verrevcmp(ra.as_bytes(), rb.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::cmp;
    use std::cmp::Ordering;

    /// Cases from dpkg's `t/dpkg_version.t` and Debian Policy §5.6.12.
    #[test]
    fn the_dpkg_fixtures_hold() {
        for (a, b, ord) in [
            ("1.0", "1.0", Ordering::Equal),
            ("1.0", "1.0-0", Ordering::Equal),
            ("0:1.0", "1.0", Ordering::Equal),
            ("1:0.1", "2.0", Ordering::Greater),
            ("1.0~rc1", "1.0", Ordering::Less),
            ("1.0~~", "1.0~", Ordering::Less),
            ("1.0~", "1.0~a", Ordering::Less),
            ("1.0", "1.0a", Ordering::Less),
            ("1.0a", "1.0+", Ordering::Less),
            ("1.0-1", "1.0-2", Ordering::Less),
            ("1.0-10", "1.0-9", Ordering::Greater),
            ("1.10", "1.9", Ordering::Greater),
            ("1.001", "1.1", Ordering::Equal),
            ("2.30-1ubuntu1", "2.30-1", Ordering::Greater),
            ("7.6p2-4", "7.6-0", Ordering::Greater),
            ("1.2.3-1+deb12u1", "1.2.3-1", Ordering::Greater),
        ] {
            assert_eq!(cmp(a, b), ord, "{a} vs {b}");
            assert_eq!(cmp(b, a), ord.reverse(), "{b} vs {a}");
        }
    }
}
