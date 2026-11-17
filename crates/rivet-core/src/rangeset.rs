//! Sorted, disjoint set of half-open byte ranges `[start, end)`. Tracks which
//! parts of a file are on disk (for resume) and what is still missing.

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RangeSet {
    r: Vec<(u64, u64)>,
}

impl RangeSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build from possibly unsorted / overlapping ranges.
    pub fn from_ranges(ranges: &[(u64, u64)]) -> Self {
        let mut s = Self::new();
        for &(a, b) in ranges {
            s.insert(a, b);
        }
        s
    }

    pub fn ranges(&self) -> &[(u64, u64)] {
        &self.r
    }

    pub fn is_empty(&self) -> bool {
        self.r.is_empty()
    }

    pub fn clear(&mut self) {
        self.r.clear();
    }

    /// Total bytes covered.
    pub fn len(&self) -> u64 {
        self.r.iter().map(|(a, b)| b - a).sum()
    }

    /// Insert `[a, b)`, merging with neighbours that overlap or touch.
    pub fn insert(&mut self, a: u64, b: u64) {
        if b <= a {
            return;
        }
        // First range whose end >= a (could merge), via binary search.
        let i = self.r.partition_point(|&(_, e)| e < a);
        let mut j = i;
        let (mut na, mut nb) = (a, b);
        while j < self.r.len() && self.r[j].0 <= b {
            na = na.min(self.r[j].0);
            nb = nb.max(self.r[j].1);
            j += 1;
        }
        self.r.splice(i..j, [(na, nb)]);
    }

    /// End of the contiguous covered run that contains `pos`, or `pos` if
    /// `pos` itself isn't covered.
    pub fn contiguous_end(&self, pos: u64) -> u64 {
        let i = self.r.partition_point(|&(_, e)| e <= pos);
        match self.r.get(i) {
            Some(&(a, b)) if a <= pos => b,
            _ => pos,
        }
    }

    pub fn covers(&self, a: u64, b: u64) -> bool {
        b <= a || self.contiguous_end(a) >= b
    }

    /// The missing ranges within `[0, total)`.
    pub fn gaps(&self, total: u64) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        let mut pos = 0;
        for &(a, b) in &self.r {
            if a >= total {
                break;
            }
            if a > pos {
                out.push((pos, a));
            }
            pos = pos.max(b);
        }
        if pos < total {
            out.push((pos, total));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_merges() {
        let mut s = RangeSet::new();
        s.insert(10, 20);
        s.insert(30, 40);
        s.insert(0, 5);
        assert_eq!(s.ranges(), &[(0, 5), (10, 20), (30, 40)]);
        s.insert(20, 30); // touches both sides
        assert_eq!(s.ranges(), &[(0, 5), (10, 40)]);
        s.insert(3, 12); // overlaps two
        assert_eq!(s.ranges(), &[(0, 40)]);
        s.insert(5, 5); // empty ignored
        s.insert(50, 45);
        assert_eq!(s.ranges(), &[(0, 40)]);
        assert_eq!(s.len(), 40);
    }

    #[test]
    fn contains_inside_existing() {
        let mut s = RangeSet::from_ranges(&[(0, 100)]);
        s.insert(10, 20);
        assert_eq!(s.ranges(), &[(0, 100)]);
    }

    #[test]
    fn contiguous_end_and_covers() {
        let s = RangeSet::from_ranges(&[(0, 10), (20, 30)]);
        assert_eq!(s.contiguous_end(0), 10);
        assert_eq!(s.contiguous_end(5), 10);
        assert_eq!(s.contiguous_end(10), 10);
        assert_eq!(s.contiguous_end(15), 15);
        assert_eq!(s.contiguous_end(20), 30);
        assert!(s.covers(2, 8) && s.covers(20, 30) && !s.covers(5, 25) && s.covers(7, 7));
    }

    #[test]
    fn gaps() {
        let s = RangeSet::from_ranges(&[(10, 20), (30, 40)]);
        assert_eq!(s.gaps(50), vec![(0, 10), (20, 30), (40, 50)]);
        assert_eq!(s.gaps(35), vec![(0, 10), (20, 30)]);
        assert_eq!(RangeSet::new().gaps(5), vec![(0, 5)]);
        assert!(RangeSet::from_ranges(&[(0, 5)]).gaps(5).is_empty());
    }

    #[test]
    fn randomized_against_bitmap() {
        let mut seed = 12345u64;
        let mut rnd = |m: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % m
        };
        for _ in 0..200 {
            let mut s = RangeSet::new();
            let mut bits = [false; 64];
            for _ in 0..12 {
                let a = rnd(64);
                let b = a + rnd(64 - a + 1);
                s.insert(a, b);
                for x in a..b {
                    bits[x as usize] = true;
                }
                // invariants: sorted, disjoint, non-touching, non-empty
                for w in s.ranges().windows(2) {
                    assert!(w[0].1 < w[1].0);
                }
                assert!(s.ranges().iter().all(|(a, b)| a < b));
                assert_eq!(s.len(), bits.iter().filter(|&&x| x).count() as u64);
                let gaps: u64 = s.gaps(64).iter().map(|(a, b)| b - a).sum();
                assert_eq!(gaps + s.len(), 64);
            }
        }
    }
}
