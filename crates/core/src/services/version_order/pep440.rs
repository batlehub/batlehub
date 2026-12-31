//! PyPI's version order, PEP 440 as `packaging.version.Version` implements it:
//! what pip uses to pick the newest release.
//!
//! The sort key is `(epoch, release, pre, post, dev, local)`, with the release
//! compared after its trailing zeros are dropped (`1.0 == 1.0.0`), a dev
//! release of a final version below its own pre-releases (`1.0.dev0 < 1.0a1`)
//! and a local label above the public version (`1.0 < 1.0+ubuntu1`).

use std::cmp::Ordering;
use std::sync::LazyLock;

use regex::Regex;

/// `packaging`'s `VERSION_PATTERN`, anchored, case-insensitive.
static PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)^\s*v?
        (?:(?P<epoch>[0-9]+)!)?
        (?P<release>[0-9]+(?:\.[0-9]+)*)
        (?P<pre>[-_.]?(?P<pre_l>alpha|a|beta|b|preview|pre|c|rc)[-_.]?(?P<pre_n>[0-9]+)?)?
        (?P<post>(?:-(?P<post_n1>[0-9]+))|(?:[-_.]?(?P<post_l>post|rev|r)[-_.]?(?P<post_n2>[0-9]+)?))?
        (?P<dev>[-_.]?(?P<dev_l>dev)[-_.]?(?P<dev_n>[0-9]+)?)?
        (?:\+(?P<local>[a-z0-9]+(?:[-_.][a-z0-9]+)*))?
        \s*$",
    )
    .ok()
});

/// A number as digits with leading zeros dropped, compared by length then text,
/// so an arbitrarily long segment is still exact.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Num(usize, String);

fn num(digits: &str) -> Num {
    let t = digits.trim_start_matches('0');
    Num(t.len(), t.to_owned())
}

/// `-Infinity < value < +Infinity`, `packaging`'s sentinels.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Bound<T> {
    Low,
    At(T),
    High,
}

/// A local segment: alphanumerics below numbers, as `packaging` does.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum LocalPart {
    Text(String),
    Number(Num),
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    epoch: Num,
    release: Vec<Num>,
    /// `(rank, number)`, rank 0 = a, 1 = b, 2 = rc.
    pre: Bound<(u8, Num)>,
    post: Bound<Num>,
    dev: Bound<Num>,
    local: Bound<Vec<LocalPart>>,
}

fn key(version: &str) -> Option<Key> {
    let re = PATTERN.as_ref()?;
    let caps = re.captures(version)?;
    let get = |name: &str| caps.name(name).map(|m| m.as_str());

    let epoch = get("epoch").map_or(Num(0, String::new()), num);
    let mut release: Vec<Num> = get("release")?.split('.').map(num).collect();
    while release.last().is_some_and(|n| n.0 == 0) {
        release.pop();
    }

    let pre = get("pre_l").map(|l| {
        let rank = match l.to_ascii_lowercase().as_str() {
            "a" | "alpha" => 0,
            "b" | "beta" => 1,
            _ => 2,
        };
        (rank, get("pre_n").map_or(Num(0, String::new()), num))
    });
    let post = get("post").map(|_| {
        get("post_n1")
            .or_else(|| get("post_n2"))
            .map_or(Num(0, String::new()), num)
    });
    let dev = get("dev_l").map(|_| get("dev_n").map_or(Num(0, String::new()), num));
    let local = get("local").map(|l| {
        l.split(['-', '_', '.'])
            .map(|part| {
                if part.bytes().all(|b| b.is_ascii_digit()) {
                    LocalPart::Number(num(part))
                } else {
                    LocalPart::Text(part.to_ascii_lowercase())
                }
            })
            .collect::<Vec<_>>()
    });

    Some(Key {
        epoch,
        release,
        // A dev release of a final version sorts before its pre-releases.
        pre: match (&pre, &post, &dev) {
            (None, None, Some(_)) => Bound::Low,
            (None, _, _) => Bound::High,
            (Some(p), _, _) => Bound::At(p.clone()),
        },
        post: post.map_or(Bound::Low, Bound::At),
        dev: dev.map_or(Bound::High, Bound::At),
        local: local.map_or(Bound::Low, Bound::At),
    })
}

/// PEP 440's order of `a` and `b`, oldest first. `None` when either is not a
/// PEP 440 version, for the caller's fallback.
pub fn cmp(a: &str, b: &str) -> Option<Ordering> {
    Some(key(a)?.cmp(&key(b)?))
}

#[cfg(test)]
mod tests {
    use super::cmp;
    use std::cmp::Ordering;

    /// PEP 440's own example of the full ordering, from its "Summary of
    /// permitted suffixes and relative ordering".
    #[test]
    fn the_pep_example_is_ascending() {
        let versions = [
            "1.dev0",
            "1.0.dev456",
            "1.0a1",
            "1.0a2.dev456",
            "1.0a12.dev456",
            "1.0a12",
            "1.0b1.dev456",
            "1.0b2",
            "1.0b2.post345.dev456",
            "1.0b2.post345",
            "1.0rc1.dev456",
            "1.0rc1",
            "1.0",
            "1.0+abc.5",
            "1.0+abc.7",
            "1.0+5",
            "1.0.post456.dev34",
            "1.0.post456",
            "1.0.15",
            "1.1.dev1",
        ];
        for (i, low) in versions.iter().enumerate() {
            for high in &versions[i + 1..] {
                assert_eq!(cmp(low, high), Some(Ordering::Less), "{low} < {high}");
            }
        }
    }

    #[test]
    fn normalised_spellings_are_equal() {
        for (a, b) in [
            ("1.0", "1.0.0"),
            ("1.0", "v1.0"),
            ("1.0alpha1", "1.0a1"),
            ("1.0-beta.2", "1.0b2"),
            ("1.0c1", "1.0rc1"),
            ("1.0pre1", "1.0rc1"),
            ("1.0-1", "1.0.post1"),
            ("1.0.rev1", "1.0.post1"),
            ("1.0.dev", "1.0.dev0"),
            ("1.0RC1", "1.0rc1"),
            ("0!1.0", "1.0"),
            ("01.002", "1.2"),
        ] {
            assert_eq!(cmp(a, b), Some(Ordering::Equal), "{a} = {b}");
        }
    }

    #[test]
    fn epochs_win_and_unparseable_versions_are_none() {
        assert_eq!(cmp("1!0.1", "2.0"), Some(Ordering::Greater));
        assert_eq!(cmp("1.10", "1.9"), Some(Ordering::Greater));
        assert_eq!(cmp("not a version", "1.0"), None);
        assert_eq!(cmp("1.0", "1.0-"), None);
    }
}
