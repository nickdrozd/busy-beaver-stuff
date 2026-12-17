use std::collections::BTreeMap as Dict;

use num_bigint::BigInt;
use num_integer::Integer as _;
use num_traits::{One as _, Signed as _, ToPrimitive as _, Zero as _};

use crate::tape::{AlgCount as Count, Index, IndexTape};

/**************************************/

pub type Diff = BigInt;

#[derive(Clone, Debug)]
pub enum Op {
    Plus(Diff),
    Mult((Count, Diff)),
}

/**************************************/

#[derive(Clone, Debug)]
pub struct Rule(pub Dict<Index, Op>);

impl Rule {
    pub const fn new() -> Self {
        Self(Dict::new())
    }

    pub fn is_infinite(&self) -> bool {
        !self.0.values().any(
            |diff| matches!(diff, Plus(plus) if plus.is_negative()),
        )
    }

    pub fn is_mult(&self) -> bool {
        self.0.values().any(|diff| matches!(diff, Mult(_)))
    }

    pub fn has_two_values_same(&self) -> bool {
        let mut values = self.0.values();
        matches!((values.next(), values.next(), values.next()),
            (Some(Plus(a)), Some(Plus(b)), None) if a.magnitude() == b.magnitude())
    }
}

/**************************************/

use Op::*;

fn calculate_diff(
    a: &Count,
    b: &Count,
    c: &Count,
    d: &Count,
) -> Option<Op> {
    let first = Diff::from(b.clone()) - Diff::from(a.clone());
    let second = Diff::from(c.clone()) - Diff::from(b.clone());
    if first == second {
        return (Diff::from(d.clone()) - Diff::from(c.clone())
            == first)
            .then_some(Plus(first));
    }

    // Only increasing affine sequences can be treated as unbounded
    // growth. A decreasing affine sequence needs its own stopping bound.
    if !first.is_positive() || second <= first {
        return None;
    }
    let (mul, rem) = second.div_rem(&first);
    if !rem.is_zero()
        || Diff::from(d.clone()) - Diff::from(c.clone())
            != &mul * second
    {
        return None;
    }
    let add = Diff::from(b.clone()) - &mul * Diff::from(a.clone());
    Some(Mult((mul.to_biguint()?, add)))
}

type Counts = (Vec<Count>, Vec<Count>);

pub fn make_rule(
    (l1, r1): &Counts,
    (l2, r2): &Counts,
    (l3, r3): &Counts,
    (l4, r4): &Counts,
) -> Option<Rule> {
    let mut rule = Rule::new();
    for (side, a, b, c, d) in
        [(false, l1, l2, l3, l4), (true, r1, r2, r3, r4)]
    {
        if a.len() != b.len()
            || a.len() != c.len()
            || a.len() != d.len()
        {
            return None;
        }
        for (i, x) in a.iter().enumerate() {
            if x == &b[i] && x == &c[i] && x == &d[i] {
                continue;
            }
            rule.0.insert(
                (side, i),
                calculate_diff(x, &b[i], &c[i], &d[i])?,
            );
        }
    }
    Some(rule)
}

/**************************************/

pub trait ApplyRule: IndexTape<Count> {
    fn apply_rule(&mut self, rule: &Rule) -> Option<Count> {
        let (times, min_pos, min_res) = self.count_apps(rule)?;

        // Stage fallible affine updates before modifying any counts.
        let mut updates = Vec::new();
        for (pos, op) in &rule.0 {
            if let Mult((mul, add)) = op {
                updates.push((
                    *pos,
                    apply_mult(self.get_count(pos), &times, mul, add)?,
                ));
            }
        }
        for (pos, op) in &rule.0 {
            if let Plus(diff) = op {
                let result = if *pos == min_pos {
                    min_res.clone()
                } else {
                    apply_plus(self.get_count(pos), &times, diff)
                };
                self.set_count(pos, result);
            }
        }
        for (pos, result) in updates {
            self.set_count(&pos, result);
        }

        Some(times)
    }

    fn count_apps(&self, rule: &Rule) -> Option<(Count, Index, Count)> {
        let mut apps = None;

        for (pos, diff) in &rule.0 {
            let Plus(diff) = diff else {
                continue;
            };

            if !diff.is_negative() {
                continue;
            }

            let count = self.get_count(pos);
            let absdiff = diff.magnitude();

            if absdiff >= count {
                return None;
            }

            let (div, rem) = count.div_rem(absdiff);

            let (times, min_res) = if rem.is_zero() {
                (div - Count::one(), absdiff.clone())
            } else {
                assert!(Count::zero() < rem);
                (div, rem)
            };

            if apps.as_ref().is_none_or(|(curr, _, _)| times < *curr) {
                apps = Some((times, *pos, min_res));
            }
        }

        apps
    }
}

impl<T: IndexTape<Count>> ApplyRule for T {}

/**************************************/

fn apply_plus(count: &Count, times: &Count, diff: &Diff) -> Count {
    let mult = diff.magnitude() * times;
    if diff.is_negative() {
        count - mult
    } else {
        count + mult
    }
}

fn apply_mult(
    count: &Count,
    times: &Count,
    mul: &Count,
    add: &Diff,
) -> Option<Count> {
    if mul <= &Count::one() {
        return None;
    }
    let factor = mul - Count::one();
    let mut growth = count * &factor;
    if add.is_negative() {
        if &growth <= add.magnitude() {
            return None;
        }
        growth -= add.magnitude();
    } else {
        growth += add.magnitude();
    }
    let series = (mul.pow(times.to_u32()?) - Count::one()) / factor;
    Some(count + growth * series)
}
