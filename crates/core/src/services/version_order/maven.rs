//! Maven's version order: a port of `org.apache.maven.artifact.versioning.
//! ComparableVersion` as Maven 3.8 ships it, which is what `mvn` uses to pick
//! `LATEST`, resolve a range and order `maven-metadata.xml`.
//!
//! A version is parsed into nested lists: `.` separates items of one list, `-`
//! opens a sub-list, and a digit/letter transition does too (`1.0alpha2` reads
//! as `[1, 0, [alpha, [2]]]`). Qualifiers rank
//! `alpha < beta < milestone < rc = cr < snapshot < "" = ga = final = release < sp`,
//! and an unknown one ranks after all of them, alphabetically.

use std::cmp::Ordering;

const QUALIFIERS: [&str; 7] = ["alpha", "beta", "milestone", "rc", "snapshot", "", "sp"];
/// Index of the release qualifier `""` in [`QUALIFIERS`].
const RELEASE_INDEX: usize = 5;

#[derive(Debug)]
enum Item {
    /// Digits with leading zeros stripped, compared by length then text, so any
    /// length is exact (Maven uses `BigInteger` past 18 digits).
    Int(String),
    Str(String),
    List(Vec<Item>),
}

/// Rank of a qualifier: a known one by its index, an unknown one after all of
/// them and by its own text, as Maven's `comparableQualifier` does.
fn qualifier_rank(q: &str) -> (usize, &str) {
    match QUALIFIERS.iter().position(|k| *k == q) {
        Some(i) => (i, ""),
        None => (QUALIFIERS.len(), q),
    }
}

fn new_string(value: &str, followed_by_digit: bool) -> Item {
    let value = match (followed_by_digit, value) {
        (true, "a") => "alpha",
        (true, "b") => "beta",
        (true, "m") => "milestone",
        _ => value,
    };
    let value = match value {
        "ga" | "final" | "release" => "",
        "cr" => "rc",
        v => v,
    };
    Item::Str(value.to_owned())
}

fn new_int(digits: &str) -> Item {
    let trimmed = digits.trim_start_matches('0');
    Item::Int(trimmed.to_owned())
}

fn parse_item(is_digit: bool, buf: &str) -> Item {
    if is_digit {
        new_int(buf)
    } else {
        new_string(buf, false)
    }
}

impl Item {
    fn is_null(&self) -> bool {
        match self {
            Item::Int(v) => v.is_empty(),
            Item::Str(v) => qualifier_rank(v) == (RELEASE_INDEX, ""),
            Item::List(l) => l.is_empty(),
        }
    }

    /// `compareTo(null)`: how this item ranks against a missing one.
    fn cmp_missing(&self) -> Ordering {
        match self {
            Item::Int(v) => {
                if v.is_empty() {
                    Ordering::Equal
                } else {
                    Ordering::Greater
                }
            }
            Item::Str(v) => qualifier_rank(v).cmp(&(RELEASE_INDEX, "")),
            Item::List(l) => l.first().map_or(Ordering::Equal, Item::cmp_missing),
        }
    }

    fn cmp(&self, other: &Item) -> Ordering {
        match (self, other) {
            (Item::Int(a), Item::Int(b)) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
            (Item::Int(_), _) => Ordering::Greater,
            (Item::Str(_), Item::Int(_)) => Ordering::Less,
            (Item::Str(a), Item::Str(b)) => qualifier_rank(a).cmp(&qualifier_rank(b)),
            (Item::Str(_), Item::List(_)) => Ordering::Less,
            (Item::List(_), Item::Int(_)) => Ordering::Less,
            (Item::List(_), Item::Str(_)) => Ordering::Greater,
            (Item::List(a), Item::List(b)) => cmp_lists(a, b),
        }
    }
}

fn cmp_lists(a: &[Item], b: &[Item]) -> Ordering {
    let len = a.len().max(b.len());
    for i in 0..len {
        let ord = match (a.get(i), b.get(i)) {
            (Some(l), Some(r)) => l.cmp(r),
            (Some(l), None) => l.cmp_missing(),
            (None, Some(r)) => r.cmp_missing().reverse(),
            (None, None) => Ordering::Equal,
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

/// Drop trailing null items (`0`, `""`, an empty list), looking past nested
/// lists, as Maven's `ListItem.normalize` does.
fn normalize(list: &mut Vec<Item>) {
    let mut i = list.len();
    while i > 0 {
        i -= 1;
        if let Some(Item::List(inner)) = list.get_mut(i) {
            normalize(inner);
        }
        match list.get(i) {
            Some(item) if item.is_null() => {
                list.remove(i);
            }
            Some(Item::List(_)) => {}
            _ => break,
        }
    }
}

/// A stack of lists under construction; the last one is the current list.
/// Closing them all nests each into the one before it.
struct Builder {
    stack: Vec<Vec<Item>>,
}

impl Builder {
    fn current(&mut self) -> &mut Vec<Item> {
        if self.stack.is_empty() {
            self.stack.push(Vec::new());
        }
        let last = self.stack.len() - 1;
        &mut self.stack[last]
    }

    fn push(&mut self, item: Item) {
        self.current().push(item);
    }

    fn open(&mut self) {
        self.stack.push(Vec::new());
    }

    fn current_is_empty(&mut self) -> bool {
        self.current().is_empty()
    }

    fn finish(mut self) -> Vec<Item> {
        while self.stack.len() > 1 {
            let mut inner = self.stack.pop().unwrap_or_default();
            normalize(&mut inner);
            self.push(Item::List(inner));
        }
        let mut root = self.stack.pop().unwrap_or_default();
        normalize(&mut root);
        root
    }
}

fn parse(version: &str) -> Vec<Item> {
    let version = version.to_lowercase();
    let mut b = Builder {
        stack: vec![Vec::new()],
    };
    let mut is_digit = false;
    let mut start = 0;
    for (i, c) in version.char_indices() {
        match c {
            '.' => {
                if i == start {
                    b.push(Item::Int(String::new()));
                } else {
                    b.push(parse_item(is_digit, &version[start..i]));
                }
                start = i + 1;
            }
            '-' => {
                if i == start {
                    b.push(Item::Int(String::new()));
                } else {
                    b.push(parse_item(is_digit, &version[start..i]));
                }
                start = i + 1;
                b.open();
            }
            c if c.is_ascii_digit() => {
                if !is_digit && i > start {
                    b.push(new_string(&version[start..i], true));
                    start = i;
                    b.open();
                }
                is_digit = true;
            }
            _ => {
                if is_digit && i > start {
                    b.push(parse_item(true, &version[start..i]));
                    start = i;
                    b.open();
                }
                is_digit = false;
            }
        }
    }
    if version.len() > start {
        // `1.0.0.X1 < 1.0.0-X2`: a trailing `.X` qualifier reads as `-X`.
        if !is_digit && !b.current_is_empty() {
            b.open();
        }
        b.push(parse_item(is_digit, &version[start..]));
    }
    b.finish()
}

/// Maven's order of `a` and `b`, oldest first.
pub fn cmp(a: &str, b: &str) -> Ordering {
    cmp_lists(&parse(a), &parse(b))
}

#[cfg(test)]
mod tests {
    use super::cmp;
    use std::cmp::Ordering;

    /// Each list is strictly ascending: Maven's own `ComparableVersionTest`
    /// fixtures, `VERSIONS_QUALIFIER` and `VERSIONS_NUMBER`.
    fn assert_ascending(versions: &[&str]) {
        for (i, low) in versions.iter().enumerate() {
            for high in &versions[i + 1..] {
                assert_eq!(cmp(low, high), Ordering::Less, "{low} < {high}");
                assert_eq!(cmp(high, low), Ordering::Greater, "{high} > {low}");
            }
            assert_eq!(cmp(low, low), Ordering::Equal, "{low} = {low}");
        }
    }

    #[test]
    fn qualifiers_are_in_maven_order() {
        assert_ascending(&[
            "1-alpha2snapshot",
            "1-alpha2",
            "1-alpha-123",
            "1-beta-2",
            "1-beta123",
            "1-m2",
            "1-m11",
            "1-rc",
            "1-cr2",
            "1-rc123",
            "1-SNAPSHOT",
            "1",
            "1-sp",
            "1-sp2",
            "1-sp123",
            "1-abc",
            "1-def",
            "1-pom-1",
            "1-1-snapshot",
            "1-1",
            "1-2",
            "1-123",
        ]);
    }

    #[test]
    fn numbers_are_in_maven_order() {
        assert_ascending(&[
            "2.0", "2.0.a", "2-1", "2.0.2", "2.0.123", "2.1.0", "2.1-a", "2.1b", "2.1-c", "2.1-1",
            "2.1.0.1", "2.2", "2.123", "11.a2", "11.a11", "11.b2", "11.b11", "11.m2", "11.m11",
            "11", "11.a", "11b", "11c", "11m",
        ]);
    }

    /// Maven's equality fixtures: different spellings of one version.
    #[test]
    fn equivalent_spellings_are_equal() {
        for (a, b) in [
            ("1", "1.0"),
            ("1", "1.0.0"),
            ("1.0", "1.0.0"),
            ("1", "1-0"),
            ("1.0.0", "1-0-0"),
            ("1a", "1-a"),
            ("1x", "1.x"),
            ("1a1", "1-alpha-1"),
            ("1b2", "1-beta-2"),
            ("1m3", "1-milestone-3"),
            ("1X", "1x"),
            ("1A", "1a"),
            ("1RC", "1rc"),
            ("1cr", "1rc"),
            ("1ga", "1"),
            ("1release", "1"),
            ("1final", "1"),
            ("1-ga", "1"),
            ("1.0.0-final", "1"),
            ("01", "1"),
        ] {
            assert_eq!(cmp(a, b), Ordering::Equal, "{a} = {b}");
        }
    }

    /// What the generic order gets wrong and Maven does not.
    #[test]
    fn a_release_beats_its_milestones_and_a_service_pack_beats_the_release() {
        assert_eq!(cmp("1.0-M1", "1.0"), Ordering::Less);
        assert_eq!(cmp("1.0", "1.0-sp1"), Ordering::Less);
        assert_eq!(cmp("1.0-SNAPSHOT", "1.0"), Ordering::Less);
        assert_eq!(cmp("1.0.RELEASE", "1.0"), Ordering::Equal);
        assert_eq!(
            cmp("99999999999999999999", "100000000000000000000"),
            Ordering::Less
        );
    }
}
