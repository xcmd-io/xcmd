//! A Fenwick (binary indexed) tree: prefix sums with O(log n) updates.

#[derive(Debug, Clone)]
pub struct Fenwick {
    t: Vec<u64>,
}

impl Fenwick {
    pub fn new(n: usize) -> Self {
        Fenwick { t: vec![0; n + 1] }
    }

    /// Adds `v` to element `i`.
    pub fn add(&mut self, i: usize, v: u64) {
        let mut i = i + 1;
        while i < self.t.len() {
            self.t[i] += v;
            i += i.isolate_lowest_one();
        }
    }

    /// The sum of elements `0..i`.
    pub fn prefix(&self, i: usize) -> u64 {
        let mut i = i.min(self.t.len() - 1);
        let mut s = 0;
        while i > 0 {
            s += self.t[i];
            i -= i.isolate_lowest_one();
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_sums() {
        let mut f = Fenwick::new(10);
        let vals = [3u64, 0, 7, 1, 1, 0, 0, 9, 2, 5];
        for (i, v) in vals.iter().enumerate() {
            f.add(i, *v);
        }
        for i in 0..=10 {
            assert_eq!(f.prefix(i), vals[..i].iter().sum::<u64>());
        }
        assert_eq!(f.prefix(99), vals.iter().sum::<u64>());
    }
}
