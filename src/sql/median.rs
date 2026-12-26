//! A median that stays cheap to read while values are added.

use std::{cmp::Reverse, collections::BinaryHeap};

/// The values so far in two halves, `lower` holding the middle one of an odd count.
#[derive(Clone, Default)]
pub(super) struct Median {
    lower: BinaryHeap<i64>,
    upper: BinaryHeap<Reverse<i64>>,
}

impl Median {
    pub(super) fn push(&mut self, x: f64) {
        let key = total_order_key(x);

        if self.lower.peek().is_none_or(|&middle| key <= middle) {
            self.lower.push(key);
        } else {
            self.upper.push(Reverse(key));
        }

        if self.lower.len() > self.upper.len() + 1 {
            self.upper.extend(self.lower.pop().map(Reverse));
        } else if self.upper.len() > self.lower.len() {
            self.lower.extend(self.upper.pop().map(|Reverse(key)| key));
        }
    }

    /// The middle value, or the mean of the middle two; `None` without values.
    pub(super) fn value(&self) -> Option<f64> {
        let low = from_total_order_key(*self.lower.peek()?);

        match self.upper.peek() {
            Some(&Reverse(high)) if self.upper.len() == self.lower.len() => {
                Some((low + from_total_order_key(high)) / 2.0)
            }
            _ => Some(low),
        }
    }
}

fn total_order_key(x: f64) -> i64 {
    flip_negative(x.to_bits() as i64)
}

fn from_total_order_key(key: i64) -> f64 {
    f64::from_bits(flip_negative(key) as u64)
}

fn flip_negative(bits: i64) -> i64 {
    if bits < 0 { bits ^ i64::MAX } else { bits }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn sorted_median(values: &[f64]) -> Option<f64> {
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);
        let middle = sorted.len() / 2;

        match sorted.len() {
            0 => None,
            n if n % 2 == 1 => Some(sorted[middle]),
            _ => Some((sorted[middle - 1] + sorted[middle]) / 2.0),
        }
    }

    proptest! {
        #[test]
        fn every_prefix_matches_sorting(
            values in prop::collection::vec(
                prop_oneof![any::<f64>(), (-3i8..3).prop_map(f64::from)],
                0..60,
            )
        ) {
            let mut median = Median::default();
            prop_assert!(median.value().is_none());

            for end in 1..=values.len() {
                median.push(values[end - 1]);
                prop_assert_eq!(
                    median.value().map(f64::to_bits),
                    sorted_median(&values[..end]).map(f64::to_bits)
                );
            }
        }

        #[test]
        fn order_keys_sort_as_total_cmp(a in any::<f64>(), b in any::<f64>()) {
            prop_assert_eq!(total_order_key(a).cmp(&total_order_key(b)), a.total_cmp(&b));
            prop_assert_eq!(from_total_order_key(total_order_key(a)).to_bits(), a.to_bits());
        }
    }
}
