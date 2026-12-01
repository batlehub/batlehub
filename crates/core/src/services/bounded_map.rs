//! Making room in an in-process cache without emptying it.
//!
//! Clearing a full cache wholesale is a cliff: every key misses at once and
//! the whole load lands on the database or the upstream together. Dropping the
//! oldest half instead keeps the hot, recent entries, and the sort it costs is
//! paid once per `cap / 2` inserts.

use std::collections::HashMap;
use std::hash::Hash;
use std::time::{Duration, Instant};

/// Bring a full `map` below `cap` before an insert: first drop the entries
/// older than `useless_after` (when they can no longer answer anything), then,
/// if that freed too little, the oldest until half the cap is left. `at` reads
/// an entry's time. A map below `cap` is left alone.
pub fn make_room<K: Eq + Hash, V>(
    map: &mut HashMap<K, V>,
    cap: usize,
    at: impl Fn(&V) -> Instant,
    useless_after: Option<Duration>,
) {
    if map.len() < cap {
        return;
    }
    if let Some(age) = useless_after {
        map.retain(|_, v| at(v).elapsed() < age);
        if map.len() < cap {
            return;
        }
    }
    let drop = map.len().saturating_sub(cap / 2);
    let mut times: Vec<Instant> = map.values().map(&at).collect();
    // The `drop`-th oldest time; `select_nth_unstable` panics out of range.
    let Some(i) = drop.checked_sub(1).filter(|i| *i < times.len()) else {
        return;
    };
    let cutoff = *times.select_nth_unstable(i).1;
    // Everything older than the cutoff goes, and as many of its ties as needed.
    let older = times.iter().filter(|t| **t < cutoff).count();
    let mut ties = drop.saturating_sub(older);
    map.retain(|_, v| {
        let t = at(v);
        if t < cutoff {
            return false;
        }
        if t == cutoff && ties > 0 {
            ties -= 1;
            return false;
        }
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_map_keeps_its_newest_half() {
        let t0 = Instant::now();
        let mut map: HashMap<u32, Instant> = (0..10)
            .map(|i| (i, t0 + Duration::from_secs(u64::from(i))))
            .collect();
        make_room(&mut map, 10, |t| *t, None);
        let mut kept: Vec<u32> = map.keys().copied().collect();
        kept.sort_unstable();
        assert_eq!(kept, vec![5, 6, 7, 8, 9]);
    }

    #[test]
    fn useless_entries_go_first_and_may_be_enough() {
        let old = Instant::now() - Duration::from_secs(120);
        let mut map: HashMap<u32, Instant> = (0..10).map(|i| (i, old)).collect();
        map.insert(99, Instant::now());
        make_room(&mut map, 10, |t| *t, Some(Duration::from_secs(60)));
        assert_eq!(map.keys().copied().collect::<Vec<_>>(), vec![99]);
    }

    #[test]
    fn a_map_below_its_cap_is_untouched_even_when_all_equal() {
        let t = Instant::now();
        let mut map: HashMap<u32, Instant> = (0..9).map(|i| (i, t)).collect();
        make_room(&mut map, 10, |t| *t, None);
        assert_eq!(map.len(), 9);
        map.insert(9, t);
        make_room(&mut map, 10, |t| *t, None);
        assert_eq!(map.len(), 5, "ties still free half");
    }
}
