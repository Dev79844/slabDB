//! The chained hash index under hash joins and hash aggregation. It maps a
//! hash to entry ids 0, 1, 2, ...; the owner stores the entries in flat
//! vectors, so a probe touches the index first and the tuple only on a match.

const NONE: u32 = u32::MAX;

#[derive(Default)]
pub struct HashIndex {
    /// First entry per bucket. The length is a power of two, or zero.
    heads: Vec<u32>,
    /// Hash of each entry, and the next entry in its bucket.
    entries: Vec<(u64, u32)>,
}

impl HashIndex {
    pub fn with_capacity(entries: usize) -> Self {
        let buckets = if entries == 0 { 0 } else { entries.next_power_of_two() };
        HashIndex { heads: vec![NONE; buckets], entries: Vec::with_capacity(entries) }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn hash_of(&self, id: usize) -> u64 {
        self.entries[id].0
    }

    /// Adds an entry and returns its id.
    pub fn insert(&mut self, hash: u64) -> usize {
        if self.entries.len() == self.heads.len() {
            self.heads = vec![NONE; (self.heads.len() * 2).max(16)];
            for id in 0..self.entries.len() {
                self.link(id);
            }
        }
        let id = self.entries.len();
        assert!(id < NONE as usize, "a hash table holds fewer than 2^32 - 1 entries");
        self.entries.push((hash, NONE));
        self.link(id);
        id
    }

    fn link(&mut self, id: usize) {
        let bucket = self.entries[id].0 as usize & (self.heads.len() - 1);
        self.entries[id].1 = std::mem::replace(&mut self.heads[bucket], id as u32);
    }

    /// Ids of all entries with this hash. The caller compares the keys.
    pub fn candidates(&self, hash: u64) -> impl Iterator<Item = usize> {
        let mut at = match self.heads.len() {
            0 => NONE,
            n => self.heads[hash as usize & (n - 1)],
        };
        std::iter::from_fn(move || {
            while at != NONE {
                let id = at as usize;
                let (entry_hash, next) = self.entries[id];
                at = next;
                if entry_hash == hash {
                    return Some(id);
                }
            }
            None
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_every_entry_with_a_hash_and_no_other() {
        for mut index in [HashIndex::default(), HashIndex::with_capacity(10)] {
            assert_eq!(index.candidates(0).count(), 0);
            // Few hashes, all in one bucket of a small table.
            let hash = |i: usize| (i % 7) as u64 * 1024;
            for i in 0..1000 {
                assert_eq!(index.insert(hash(i)), i);
            }
            for h in 0..8 {
                let mut found: Vec<_> = index.candidates(h * 1024).collect();
                found.sort();
                let expected: Vec<_> = (0..1000).filter(|&i| hash(i) == h * 1024).collect();
                assert_eq!(found, expected);
            }
        }
    }
}
