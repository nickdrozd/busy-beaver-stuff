use std::collections::hash_map::Entry;

use ahash::AHashMap as Dict;

use crate::{
    Prog, Slot, State, Steps,
    config::Config,
    rules::{ApplyRule, Rule, make_rule},
    tape::{
        DynamicTape, EnumTape, GetSig as _, MinSig, Signature, TapeOps,
    },
};

/**************************************/

pub enum ProverResult {
    ConfigLimit,
    InfiniteRule,
    Got(Rule),
}

use ProverResult::*;

pub struct Prover {
    rules: Dict<Slot, Vec<(MinSig, Rule)>>,
    configs: Dict<Signature, PastConfigs>,
}

impl Prover {
    pub fn new() -> Self {
        Self {
            rules: Dict::new(),
            configs: Dict::new(),
        }
    }

    pub fn config_count(&self) -> usize {
        self.configs.len()
    }

    fn get_rule_for<T: ApplyRule + TapeOps>(
        &self,
        state: State,
        tape: &T,
    ) -> Option<&Rule> {
        // set_rule includes every changed index in the guard.
        self.rules
            .get(&(state, tape.scan()))?
            .iter()
            .find(|(min, rule)| {
                tape.matches_min(min)
                    && rule.0.iter().all(|(pos, op)| match op {
                        crate::rules::Op::Plus(d)
                            if d.sign() == num_bigint::Sign::Minus =>
                        {
                            tape.get_count(pos) > d.magnitude()
                        },
                        _ => true,
                    })
            })
            .map(|(_, rule)| rule)
    }

    fn run_simulator<const s: usize, const c: usize, T>(
        &self,
        steps: Steps,
        mut state: State,
        tape: &mut T,
        prog: &Prog<s, c>,
    ) -> Option<State>
    where
        T: ApplyRule + TapeOps,
    {
        for _ in 0..steps {
            if let Some(rule) = self.get_rule_for(state, tape)
                && tape.apply_rule(rule).is_some()
            {
                tape.normalize_after_rule();
                continue;
            }

            let slot = (state, tape.scan());
            let &(color, shift, next_state) = prog.get(&slot)?;

            tape.mstep(shift, color, state == next_state);
            state = next_state;
        }

        Some(state)
    }

    fn set_rule<const s: usize, const c: usize>(
        &mut self,
        rule: &Rule,
        steps: Steps,
        config: &Config<DynamicTape>,
        sig: &Signature,
        prog: &Prog<s, c>,
    ) {
        // Keep dependency replay in the exact block coordinate system in
        // which the candidate signature and rule were observed. Rebalancing
        // here would change block indices while `sig` and `rule` still refer
        // to the live tape's original coordinates.
        let mut enum_tape = EnumTape::from(&config.tape);

        let _ = self.run_simulator(
            steps,
            config.state,
            &mut enum_tape,
            prog,
        );

        let (mut min_sig, exact) = enum_tape.get_min_sig(sig);

        // A rule must never refer to a block outside the signature guarding
        // it, even if conservative dependency tracking missed that count.
        for &(side, pos) in rule.0.keys() {
            let source = if side { &sig.rspan } else { &sig.lspan };
            let target = if side {
                &mut min_sig.rspan
            } else {
                &mut min_sig.lspan
            };
            let needed = (pos + 1).min(source.len());
            if target.len() < needed {
                target.extend_from_slice(&source[target.len()..needed]);
            }
        }

        self.rules
            .entry(config.slot())
            .or_default()
            .push(((min_sig, exact), rule.clone()));
    }

    pub fn try_rule<const s: usize, const c: usize>(
        &mut self,
        cycle: usize,
        config: &Config<DynamicTape>,
        prog: &Prog<s, c>,
    ) -> Option<ProverResult> {
        if let Some(rule) =
            self.get_rule_for(config.state, &config.tape)
        {
            return Some(Got(rule.clone()));
        }

        let sig = config.tape.signature();
        let config_limit =
            self.config_count() > 100_000 || config.tape.blocks() > 350;

        let deltas = if let Some(history) = self.configs.get_mut(&sig) {
            history.next_deltas(config.state, cycle)?
        } else {
            if config_limit {
                return Some(ConfigLimit);
            }
            self.configs
                .insert(sig, PastConfigs::new(config.state, cycle));
            return None;
        };

        let Some(rule) = self.prove_rule(deltas, config, &sig, prog)
        else {
            self.configs
                .get_mut(&sig)?
                .configs
                .get_mut(&config.state)?
                .failed();
            return None;
        };

        if rule.is_infinite() {
            return Some(InfiniteRule);
        }

        if config.tape.length_one_spans()
            && !rule.is_mult()
            && rule.has_two_values_same()
        {
            return None;
        }

        self.configs.get_mut(&sig)?.delete_configs(config.state);

        self.set_rule(&rule, deltas.0, config, &sig, prog);

        Some(Got(rule))
    }

    fn prove_rule<const s: usize, const c: usize>(
        &self,
        deltas: (Steps, Steps, Steps),
        config: &Config<DynamicTape>,
        sig: &Signature,
        prog: &Prog<s, c>,
    ) -> Option<Rule> {
        // Replay from the live tape representation without rebalancing.
        // The initial counts, candidate signature, replay counts, and
        // generated rule must all use the same block coordinates.
        let mut tape = config.tape.clone();
        let mut replay = |delta| {
            if self.run_simulator(delta, config.state, &mut tape, prog)
                != Some(config.state)
                || !tape.sig_compatible(sig)
            {
                return None;
            }
            Some(tape.counts())
        };
        let first = replay(deltas.0)?;
        let second = replay(deltas.1)?;
        let third = replay(deltas.2)?;
        make_rule(&config.tape.counts(), &first, &second, &third)
    }
}

/**************************************/

type CycleDiff = i128;

const PAST_CONFIG_LIMIT: usize = 5;

struct PastConfig {
    cycles: [Steps; PAST_CONFIG_LIMIT],
    len: usize,
    failures: u8,
    cooldown: u8,
}

impl PastConfig {
    const fn new(cycle: Steps) -> Self {
        Self {
            cycles: [cycle; PAST_CONFIG_LIMIT],
            len: 1,
            failures: 0,
            cooldown: 0,
        }
    }

    fn failed(&mut self) {
        self.cooldown = 1 << self.failures;
        self.failures = (self.failures + 1).min(4);
    }

    #[expect(clippy::many_single_char_names)]
    fn next_deltas(
        &mut self,
        cycle: Steps,
    ) -> Option<(Steps, Steps, Steps)> {
        if self.len == PAST_CONFIG_LIMIT {
            self.cycles.rotate_left(1);
        } else {
            self.len += 1;
        }
        self.cycles[self.len - 1] = cycle;
        if self.cooldown > 0 {
            self.cooldown -= 1;
            return None;
        }
        if self.len < PAST_CONFIG_LIMIT {
            return None;
        }

        let [e, d, c, b, a] = self.cycles.map(|n| n as CycleDiff);

        for i in 1..=4 {
            let p1 = a - (b * i);
            let p2 = b - (c * i);
            let diff = p1 - p2;

            let p3 = c - (d * i);
            if p2 - p3 != diff {
                continue;
            }

            let p4 = d - (e * i);
            if p3 - p4 != diff {
                continue;
            }

            let nxt1 = a * i + p1 + diff;
            let nxt2 = nxt1 * i + p1 + 2 * diff;
            let nxt3 = nxt2 * i + p1 + 3 * diff;

            if a >= nxt1 || nxt1 >= nxt2 || nxt2 >= nxt3 {
                return None;
            }

            return Some((
                Steps::try_from(nxt1 - a).ok()?,
                Steps::try_from(nxt2 - nxt1).ok()?,
                Steps::try_from(nxt3 - nxt2).ok()?,
            ));
        }

        None
    }
}

pub struct PastConfigs {
    configs: Dict<State, PastConfig>,
}

impl PastConfigs {
    pub fn new(state: State, cycle: Steps) -> Self {
        Self {
            configs: Dict::from([(state, PastConfig::new(cycle))]),
        }
    }

    pub fn next_deltas(
        &mut self,
        state: State,
        cycle: Steps,
    ) -> Option<(Steps, Steps, Steps)> {
        match self.configs.entry(state) {
            Entry::Vacant(entry) => {
                entry.insert(PastConfig::new(cycle));
                None
            },
            Entry::Occupied(mut entry) => {
                entry.get_mut().next_deltas(cycle)
            },
        }
    }

    pub fn delete_configs(&mut self, state: State) {
        self.configs.remove(&state);
    }
}
