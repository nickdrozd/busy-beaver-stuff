use core::{
    cell::OnceCell,
    fmt,
    hash::{Hash, Hasher as _},
    iter::once,
};

use ahash::{AHashMap as Dict, AHashSet as Set, AHasher};

use crate::{
    Color, Instr, Prog, Shift, Slot, State, Steps,
    instrs::Parse as _,
    prog::{Entries, Entrypoints},
};

const MAX_STACK_DEPTH: usize = 64;

/**************************************/

#[derive(Debug)]
pub enum BackwardResult {
    Init,
    StepLimit,
    DepthLimit,
    CountLimit,
    Refuted(Steps),
}

use BackwardResult::*;

impl BackwardResult {
    pub const fn is_refuted(&self) -> bool {
        matches!(self, Refuted(_))
    }
}

/**************************************/

impl<const s: usize, const c: usize> Prog<s, c> {
    pub fn bkw_cant_halt(&self, steps: Steps) -> BackwardResult {
        let (entrypoints, idx) = self.entrypoints_and_indices();

        let slots = self.halt_slots_disp_side(&idx);
        let instrs = BkwInstrs::new(self);
        let (slots, seed) =
            Self::halt_slots_side_excursion(slots, &instrs);

        let result = cant_reach(
            self,
            steps,
            slots,
            Some(entrypoints),
            halt_configs,
            false,
            Some(&instrs),
            seed,
        );
        VisitSweep::finish(&instrs, result, false)
    }

    pub fn bkw_cant_blank(&self, steps: Steps) -> BackwardResult {
        if self.cant_blank_by_color_graph() {
            return Refuted(0);
        }

        let instrs = BkwInstrs::new(self);
        let (slots, seed) = self.blank_slots_side_clean(&instrs);
        let result = cant_reach(
            self,
            steps,
            slots,
            None,
            erase_configs,
            false,
            Some(&instrs),
            seed,
        );
        if !result.is_refuted()
            && CrossingContexts::block_erase_closure(&instrs).is_some()
        {
            return Refuted(0);
        }
        VisitSweep::finish(&instrs, result, true)
    }

    pub fn bkw_cant_spinout(&self, steps: Steps) -> BackwardResult {
        let instrs = BkwInstrs::new(self);
        let (slots, seed) = self.spinout_shifts_side_clean(&instrs);
        let result = cant_reach(
            self,
            steps,
            slots,
            None,
            zr_configs,
            false,
            Some(&instrs),
            seed,
        );
        VisitSweep::finish(&instrs, result, false)
    }

    pub fn bkw_cant_zloop(&self, steps: Steps) -> BackwardResult {
        let instrs = BkwInstrs::new(self);
        let (slots, seed) = self.zloop_shifts_side_clean(&instrs);
        cant_reach(
            self,
            steps,
            slots,
            None,
            zr_configs,
            false,
            Some(&instrs),
            seed,
        )
    }

    pub fn bkw_cant_twostep(&self, steps: Steps) -> BackwardResult {
        cant_reach(
            self,
            steps,
            self.twostep_slots()
                .into_iter()
                .map(|((st, l_co), (_, r_co))| (st, (l_co, r_co)))
                .collect(),
            None,
            twostep_configs,
            true,
            None,
            None,
        )
    }
}

/**************************************/

type Configs = Vec<Config>;
type BlankStates = Set<State>;

/// A single, program-derived instruction index. `instrs` are instructions,
/// not backward target slots: an undefined instruction is represented by None.
/// All expensive forward domains borrow this immutable table instead of
/// rebuilding their own `[[Option<...>; C]; S]` on each fixed-point round.
#[derive(Clone, Copy)]
struct BkwWriter {
    state: usize,
    scan: usize,
    shift: Shift,
    next_state: usize,
}

type Transitions<const S: usize, const C: usize> =
    [[Option<(usize, Shift, usize)>; C]; S];

struct BkwInstrs<const S: usize, const C: usize> {
    instrs: Transitions<S, C>,
    writers: [Vec<BkwWriter>; C],
    forbid_left: [bool; C],
    forbid_right: [bool; C],
    writes_blank_on_r: bool,
    writes_blank_on_l: bool,
}

impl<const S: usize, const C: usize> BkwInstrs<S, C> {
    fn new(prog: &Prog<S, C>) -> Self {
        let mut instrs = [[None; C]; S];
        let mut writers: [Vec<BkwWriter>; C] =
            core::array::from_fn(|_| Vec::new());
        let mut left_writes = [false; C];
        let mut right_writes = [false; C];
        let mut writes_blank_on_r = false;
        let mut writes_blank_on_l = false;
        for ((state, read), &(print, shift, next_state)) in prog.iter()
        {
            let print = usize::from(print);
            instrs[usize::from(state)][usize::from(read)] =
                Some((print, shift, usize::from(next_state)));
            writers[print].push(BkwWriter {
                state: usize::from(state),
                scan: usize::from(read),
                shift,
                next_state: usize::from(next_state),
            });
            if shift {
                right_writes[print] = true;
                writes_blank_on_r |= print == 0;
            } else {
                left_writes[print] = true;
                writes_blank_on_l |= print == 0;
            }
        }
        let mut forbid_left = [false; C];
        let mut forbid_right = [false; C];
        for color in 1..C {
            forbid_left[color] = !right_writes[color];
            forbid_right[color] = !left_writes[color];
        }
        Self {
            instrs,
            writers,
            forbid_left,
            forbid_right,
            writes_blank_on_r,
            writes_blank_on_l,
        }
    }

    const fn get(
        &self,
        state: usize,
        scan: usize,
    ) -> Option<(usize, Shift, usize)> {
        self.instrs[state][scan]
    }
}

/// Compact lookup tables for which 3-cell windows `(L, scan, R)` are
/// possible in some run from the blank tape.
///
/// - `right[st][scan][left]` is a bitmask of possible right colors.
/// - `left[st][scan][right]` is a bitmask of possible left colors.
/// - `any[st][scan]` records whether at least one neighbor pair is possible.
///
/// This makes all four known/unknown-neighbor lookup cases constant-time.
struct WinPossible<const S: usize, const C: usize> {
    right: [[[u64; C]; C]; S],
    left: [[[u64; C]; C]; S],
    any: [[bool; C]; S],

    // Four-bit masks of possible `(left nonblank parity, right nonblank
    // parity)` combinations.  Combination `lp | (rp << 1)` is represented by
    // bit `1 << combination`.  Keeping the two side parities jointly is
    // strictly stronger than total support parity: the latter is recovered as
    // `lp ^ rp ^ (scan != 0)`.
    side_parity: Vec<u8>,
    side_parity_right: [[[u8; C]; C]; S],
    side_parity_left: [[[u8; C]; C]; S],
    side_parity_any: [[u8; C]; S],

    // Nine-bit masks of possible `(left nonblank count mod 3, right nonblank
    // count mod 3)` combinations.  Combination `left + 3 * right` is bit
    // `1 << combination`.  This is kept in addition to side parity so the
    // mod-3 refinement cannot lose any parity pruning power.
    side_mod3: Vec<u16>,
    side_mod3_right: [[[u16; C]; C]; S],
    side_mod3_left: [[[u16; C]; C]; S],
    side_mod3_any: [[u16; C]; S],

    // Bitset of possible global per-color parity vectors, conditioned on the
    // exact local window.  Vector bit `k - 1` is the parity of the number of
    // cells of nonblank color `k`.  The outer u64 bitset therefore supports
    // up to 2^6 vectors, i.e. alphabets with at most 7 colors including 0.
    // Larger alphabets conservatively skip this refinement.
    color_parity: Vec<u64>,
    color_parity_right: [[[u64; C]; C]; S],
    color_parity_left: [[[u64; C]; C]; S],
    color_parity_any: [[u64; C]; S],
}

impl<const S: usize, const C: usize> WinPossible<S, C> {
    fn exact_side_parity_mask(
        &self,
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
    ) -> u8 {
        self.side_parity[bkw_window_index::<C>(st, scan, left, right)]
    }

    fn exact_side_mod3_mask(
        &self,
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
    ) -> u16 {
        self.side_mod3[bkw_window_index::<C>(st, scan, left, right)]
    }

    fn exact_color_parity_mask(
        &self,
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
    ) -> u64 {
        self.color_parity[bkw_window_index::<C>(st, scan, left, right)]
    }

    const fn color_parity_enabled() -> bool {
        C <= 7
    }

    const fn all_color_parity_vectors() -> u64 {
        if !Self::color_parity_enabled() {
            return u64::MAX;
        }

        let states = 1_usize << C.saturating_sub(1);
        if states == 64 {
            u64::MAX
        } else {
            (1_u64 << states) - 1
        }
    }
}

const LEFT_SIDE: usize = 0;
const RIGHT_SIDE: usize = 1;

/// Single flattened key shared by all forward exact-window projections.
const fn bkw_window_index<const C: usize>(
    state: usize,
    scan: usize,
    left: usize,
    right: usize,
) -> usize {
    (((state * C) + scan) * C + left) * C + right
}

/// Whole-side color/pair summaries conditioned on an exact reachable local
/// window `(left, scan, right)` as well as the control state.
///
/// Pairs are oriented from the head toward the tape end.  A summary therefore
/// retains correlations that the state-and-scan-only version joined away:
/// two configurations with the same `(state, scan)` but different immediate
/// neighbors no longer automatically share all whole-side colors and pairs.
///
/// Storage is flattened onto the heap because the full `S * C^3` family of
/// summaries can otherwise become a large stack value for bigger alphabets.
#[derive(Clone, Copy)]
struct WindowSideSummary<const C: usize> {
    reachable: bool,
    colors: [u64; 2],
    pairs: [[u64; C]; 2],
}

impl<const C: usize> WindowSideSummary<C> {
    const fn empty() -> Self {
        Self {
            reachable: false,
            colors: [0; 2],
            pairs: [[0; C]; 2],
        }
    }
}

struct SidePossible<const S: usize, const C: usize> {
    // Dense exact-window index -> compact summary index. `usize::MAX` means
    // the window has never been reached. This avoids eagerly zero-filling a
    // full `S * C^3` array of large `WindowSideSummary<C>` values.
    lookup: Vec<usize>,
    windows: Vec<WindowSideSummary<C>>,
    empty: WindowSideSummary<C>,
}

impl<const S: usize, const C: usize> SidePossible<S, C> {
    fn new() -> Self {
        let len = S * C * C * C;
        Self {
            lookup: vec![usize::MAX; len],
            // Reserve address space for the worst case without initializing
            // any summaries. Reached windows are constructed on demand.
            windows: Vec::with_capacity(len),
            empty: WindowSideSummary::empty(),
        }
    }

    const fn slot_count(&self) -> usize {
        self.lookup.len()
    }

    fn window_by_index(&self, index: usize) -> &WindowSideSummary<C> {
        let compact = self.lookup[index];
        if compact == usize::MAX {
            &self.empty
        } else {
            &self.windows[compact]
        }
    }

    fn window(
        &self,
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
    ) -> &WindowSideSummary<C> {
        self.window_by_index(bkw_window_index::<C>(
            st, scan, left, right,
        ))
    }

    /// Intersect whole-side color/pair summaries with the independently
    /// computed per-color tail-count domain.
    ///
    /// `ColorTailCountPossible` describes cells strictly beyond the immediate
    /// neighbors.  If, for one exact local window, a color can only have tail
    /// count zero on a side, that color cannot occur as the *far* endpoint of
    /// any oriented pair on that side.  If it is not the immediate neighbor
    /// either, it cannot occur anywhere on that side at all.
    ///
    /// This is a sound reduced-product refinement: both component domains are
    /// forward over-approximations of the same blank-start executions.  It is
    /// useful before ordered-prefix propagation because `pairs[side][near]` is
    /// exactly what exposes the next cell when the head moves into that side.
    #[expect(clippy::excessive_nesting)]
    fn refine_zero_tail_pairs(
        &mut self,
        counts: &ColorTailCountPossible<S, C>,
    ) -> bool {
        // Status is left_count + 3 * right_count with each count in 0..=2.
        // These masks select statuses where the corresponding side count is 0.
        const LEFT_ZERO: u16 = (1 << 0) | (1 << 3) | (1 << 6);
        const RIGHT_ZERO: u16 = (1 << 0) | (1 << 1) | (1 << 2);
        const ALL_STATUSES: u16 = (1 << 9) - 1;

        let mut changed = false;

        for st in 0..S {
            for scan in 0..C {
                for left in 0..C {
                    for right in 0..C {
                        let index = bkw_window_index::<C>(
                            st, scan, left, right,
                        );
                        let compact = self.lookup[index];
                        if compact == usize::MAX {
                            continue;
                        }

                        let summary = &mut self.windows[compact];

                        for color in 1..C {
                            let count_mask =
                                counts.exact[ColorTailCountPossible::<
                                    S,
                                    C,
                                >::exact_index(
                                    st, scan, left, right, color,
                                )];

                            // A zero mask means the count abstraction itself has
                            // no witness for this exact window/color.  Do not use
                            // absence of information as a pruning fact here.
                            if count_mask == 0 {
                                continue;
                            }

                            let bit = 1_u64 << color;
                            let left_tail_zero = count_mask
                                & (ALL_STATUSES ^ LEFT_ZERO)
                                == 0;
                            let right_tail_zero = count_mask
                                & (ALL_STATUSES ^ RIGHT_ZERO)
                                == 0;

                            if left_tail_zero {
                                // The far endpoint of every oriented pair lies
                                // strictly beyond the immediate neighbor.
                                for near in 0..C {
                                    let old =
                                        summary.pairs[LEFT_SIDE][near];
                                    summary.pairs[LEFT_SIDE][near] &=
                                        !bit;
                                    changed |= summary.pairs[LEFT_SIDE]
                                        [near]
                                        != old;
                                }

                                // If the exact immediate neighbor is not this
                                // color either, then the color is absent from the
                                // complete left side, including as a pair-near.
                                if left != color {
                                    let old = summary.colors[LEFT_SIDE];
                                    summary.colors[LEFT_SIDE] &= !bit;
                                    changed |= summary.colors
                                        [LEFT_SIDE]
                                        != old;

                                    let old =
                                        summary.pairs[LEFT_SIDE][color];
                                    summary.pairs[LEFT_SIDE][color] = 0;
                                    changed |= summary.pairs[LEFT_SIDE]
                                        [color]
                                        != old;
                                }
                            }

                            if right_tail_zero {
                                for near in 0..C {
                                    let old =
                                        summary.pairs[RIGHT_SIDE][near];
                                    summary.pairs[RIGHT_SIDE][near] &=
                                        !bit;
                                    changed |= summary.pairs
                                        [RIGHT_SIDE][near]
                                        != old;
                                }

                                if right != color {
                                    let old =
                                        summary.colors[RIGHT_SIDE];
                                    summary.colors[RIGHT_SIDE] &= !bit;
                                    changed |= summary.colors
                                        [RIGHT_SIDE]
                                        != old;

                                    let old = summary.pairs[RIGHT_SIDE]
                                        [color];
                                    summary.pairs[RIGHT_SIDE][color] =
                                        0;
                                    changed |= summary.pairs
                                        [RIGHT_SIDE][color]
                                        != old;
                                }
                            }
                        }
                    }
                }
            }
        }

        changed
    }

    fn insert_window_by_index(
        &mut self,
        index: usize,
        summary: WindowSideSummary<C>,
    ) {
        debug_assert_eq!(self.lookup[index], usize::MAX);
        let compact = self.windows.len();
        self.windows.push(summary);
        self.lookup[index] = compact;
    }
}

/// Ordered three-cell whole-side summaries, conditioned on the same exact
/// local window as `SidePossible`.
///
/// `mask(..., side, a, b)` is a bitmask of colors `c` for which the oriented
/// near-to-far triple `(a, b, c)` occurs somewhere on that side in at least one
/// forward execution represented by the exact window.  This is deliberately a
/// separate sparse-ish product from `WindowSideSummary`: for large alphabets
/// the C^2 table per window would dominate the cheap color/pair domain.  The
/// refinement is therefore enabled only for modest alphabets; when disabled,
/// backward queries conservatively accept everything.
const SIDE_TRIPLE_MAX_COLORS: usize = 8;

struct SideTriplePossible<const S: usize, const C: usize> {
    enabled: bool,
    masks: Vec<u64>,
}

impl<const S: usize, const C: usize> SideTriplePossible<S, C> {
    const fn index(
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
        side: usize,
        near: usize,
        middle: usize,
    ) -> usize {
        (((bkw_window_index::<C>(st, scan, left, right) * 2 + side)
            * C
            + near)
            * C)
            + middle
    }

    fn new() -> Self {
        let enabled = C <= SIDE_TRIPLE_MAX_COLORS;
        let len = if enabled {
            S * C * C * C * 2 * C * C
        } else {
            0
        };
        Self {
            enabled,
            masks: vec![0; len],
        }
    }

    fn mask(
        &self,
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
        side: usize,
        near: usize,
        middle: usize,
    ) -> u64 {
        if !self.enabled {
            return u64::MAX;
        }
        self.masks
            [Self::index(st, scan, left, right, side, near, middle)]
    }
}

/// Cross-side co-occurrence relation for ordered whole-side triples.
///
/// For one exact local window, bit `(l, r)` means that left-side triple `l`
/// and right-side triple `r` can occur together in the same forward abstract
/// execution.  This is strictly stronger than checking the two projected
/// `SideTriplePossible` masks independently.  The domain is intentionally
/// limited to three-color machines: 27 triples per side give 729 pair bits,
/// i.e. only 12 u64 words per exact window.
const JOINT_SIDE_TRIPLE_MAX_COLORS: usize = 3;

struct JointSideTriplePossible<const S: usize, const C: usize> {
    enabled: bool,
    words_per_window: usize,
    bits: Vec<u64>,
}

impl<const S: usize, const C: usize> JointSideTriplePossible<S, C> {
    const fn triple_id(a: usize, b: usize, c: usize) -> usize {
        (a * C + b) * C + c
    }

    const fn triple_count() -> usize {
        C * C * C
    }

    fn new() -> Self {
        let enabled = C <= JOINT_SIDE_TRIPLE_MAX_COLORS;
        let triple_count = Self::triple_count();
        let pair_bits = triple_count * triple_count;
        let words_per_window =
            if enabled { pair_bits.div_ceil(64) } else { 0 };
        let windows = S * C * C * C;
        Self {
            enabled,
            words_per_window,
            bits: vec![0; windows * words_per_window],
        }
    }

    const fn word_base(
        &self,
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
    ) -> usize {
        bkw_window_index::<C>(st, scan, left, right)
            * self.words_per_window
    }

    fn contains_ids(
        &self,
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
        left_id: usize,
        right_id: usize,
    ) -> bool {
        if !self.enabled {
            return true;
        }
        let triple_count = Self::triple_count();
        let pair = left_id * triple_count + right_id;
        let base = self.word_base(st, scan, left, right);
        self.bits[base + pair / 64] & (1_u64 << (pair % 64)) != 0
    }

    fn insert_ids(
        &mut self,
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
        left_id: usize,
        right_id: usize,
    ) -> bool {
        if !self.enabled {
            return false;
        }
        let triple_count = Self::triple_count();
        let pair = left_id * triple_count + right_id;
        let base = self.word_base(st, scan, left, right);
        let word = &mut self.bits[base + pair / 64];
        let bit = 1_u64 << (pair % 64);
        let old = *word;
        *word |= bit;
        *word != old
    }

    #[expect(clippy::too_many_arguments)]
    fn copy_window(
        &mut self,
        src_st: usize,
        src_scan: usize,
        src_left: usize,
        src_right: usize,
        dst_st: usize,
        dst_scan: usize,
        dst_left: usize,
        dst_right: usize,
    ) -> bool {
        if !self.enabled {
            return false;
        }
        let src = self.word_base(src_st, src_scan, src_left, src_right);
        let dst = self.word_base(dst_st, dst_scan, dst_left, dst_right);
        let mut changed = false;
        for offset in 0..self.words_per_window {
            let value = self.bits[src + offset];
            let old = self.bits[dst + offset];
            self.bits[dst + offset] |= value;
            changed |= self.bits[dst + offset] != old;
        }
        changed
    }

    /// Project one exact-window relation to the individual triples currently
    /// known possible on each side.  Because every concrete blank-start tape
    /// has a far-away 000 triple on both sides, the relation has a natural
    /// anchor and these projections safely cover every concrete side triple.
    fn projections(
        &self,
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
    ) -> (u64, u64) {
        if !self.enabled {
            return (u64::MAX, u64::MAX);
        }
        let triple_count = Self::triple_count();
        debug_assert!(triple_count <= 64);
        let mut left_mask = 0_u64;
        let mut right_mask = 0_u64;
        for left_id in 0..triple_count {
            for right_id in 0..triple_count {
                if self.contains_ids(
                    st, scan, left, right, left_id, right_id,
                ) {
                    left_mask |= 1_u64 << left_id;
                    right_mask |= 1_u64 << right_id;
                }
            }
        }
        (left_mask, right_mask)
    }
}

#[expect(clippy::multiple_inherent_impl)]
impl<const S: usize, const C: usize> WinPossible<S, C> {
    /// Replace the coarse exact-window reachability relation with the stronger
    /// fixed point already established by `SidePossible`, then rebuild every
    /// aggregate lookup from the surviving exact windows.
    ///
    /// Exact parity/residue masks are retained only for reachable windows.
    /// Their one-neighbor/unknown-neighbor aggregates must be rebuilt as well;
    /// otherwise a removed exact window could still witness a later query via
    /// `side_parity_right`, `side_mod3_any`, etc.
    fn refine_reachability(&mut self, sides: &SidePossible<S, C>) {
        self.right = [[[0; C]; C]; S];
        self.left = [[[0; C]; C]; S];
        self.any = [[false; C]; S];

        self.side_parity_right = [[[0; C]; C]; S];
        self.side_parity_left = [[[0; C]; C]; S];
        self.side_parity_any = [[0; C]; S];

        self.side_mod3_right = [[[0; C]; C]; S];
        self.side_mod3_left = [[[0; C]; C]; S];
        self.side_mod3_any = [[0; C]; S];

        self.color_parity_right = [[[0; C]; C]; S];
        self.color_parity_left = [[[0; C]; C]; S];
        self.color_parity_any = [[0; C]; S];

        for st in 0..S {
            for scan in 0..C {
                for left in 0..C {
                    for right in 0..C {
                        let index = bkw_window_index::<C>(
                            st, scan, left, right,
                        );

                        if !sides
                            .window(st, scan, left, right)
                            .reachable
                        {
                            self.side_parity[index] = 0;
                            self.side_mod3[index] = 0;
                            self.color_parity[index] = 0;
                            continue;
                        }

                        self.right[st][scan][left] |= 1_u64 << right;
                        self.left[st][scan][right] |= 1_u64 << left;
                        self.any[st][scan] = true;

                        let side_parity = self.side_parity[index];
                        self.side_parity_right[st][scan][left] |=
                            side_parity;
                        self.side_parity_left[st][scan][right] |=
                            side_parity;
                        self.side_parity_any[st][scan] |= side_parity;

                        let side_mod3 = self.side_mod3[index];
                        self.side_mod3_right[st][scan][left] |=
                            side_mod3;
                        self.side_mod3_left[st][scan][right] |=
                            side_mod3;
                        self.side_mod3_any[st][scan] |= side_mod3;

                        let color_parity = self.color_parity[index];
                        self.color_parity_right[st][scan][left] |=
                            color_parity;
                        self.color_parity_left[st][scan][right] |=
                            color_parity;
                        self.color_parity_any[st][scan] |= color_parity;
                    }
                }
            }
        }
    }

    /// Rebuild the cheap transposed/aggregate window relation from `right`.
    ///
    /// Intermediate ordered-prefix refinement only needs exact local-window
    /// reachability.  Parity/count aggregates are deliberately left untouched
    /// until the refinement fixed point is complete.
    fn rebuild_window_relation(&mut self) {
        self.left = [[[0; C]; C]; S];
        self.any = [[false; C]; S];

        for st in 0..S {
            for scan in 0..C {
                for left in 0..C {
                    let rights = self.right[st][scan][left];
                    if rights != 0 {
                        self.any[st][scan] = true;
                    }
                    for right in set_bits(rights) {
                        self.left[st][scan][right] |= 1_u64 << left;
                    }
                }
            }
        }
    }

    /// Restrict the one authoritative exact-window relation. All forward
    /// analyses supply a *necessary* witness predicate for each already-live
    /// window; no pruning domain needs its own copy of the four nested scans.
    fn retain_exact_windows(
        &mut self,
        mut keep: impl FnMut(usize, usize, usize, usize) -> bool,
    ) -> bool {
        let mut changed = false;
        for st in 0..S {
            for scan in 0..C {
                for left in 0..C {
                    let old = self.right[st][scan][left];
                    let mut remaining = old;
                    for right in set_bits(old) {
                        if !keep(st, scan, left, right) {
                            remaining &= !(1_u64 << right);
                        }
                    }
                    changed |= remaining != old;
                    self.right[st][scan][left] = remaining;
                }
            }
        }
        if changed {
            self.rebuild_window_relation();
        }
        changed
    }

    /// Intersect the exact local-window relation with the stronger same-cell
    /// crossing closure.  The crossing relation contains every frontier
    /// checkpoint and is closed under complete one-sided excursions, so every
    /// concrete visit to a tape cell is represented: its first visit is a
    /// frontier visit, and between consecutive visits the head remains wholly
    /// on one side of that cell.
    fn refine_crossing_reachability_relation(
        &mut self,
        crossing: &[[[u64; C]; C]; S],
    ) -> bool {
        self.retain_exact_windows(|st, scan, left, right| {
            crossing[st][scan][left] & (1_u64 << right) != 0
        })
    }

    /// Shrink only the exact local-window relation to windows reachable in the
    /// supplied `SidePossible` fixed point.  This is the fast intermediate
    /// counterpart of `refine_reachability`: it does not rebuild parity,
    /// residue, or color-count aggregates.
    fn refine_side_reachability_relation(
        &mut self,
        sides: &SidePossible<S, C>,
    ) -> bool {
        self.retain_exact_windows(|st, scan, left, right| {
            sides.window(st, scan, left, right).reachable
        })
    }

    /// A widened alternative still witnesses a reachable window.
    fn refine_joint_windows<P>(&mut self, windows: &[Vec<P>]) -> bool {
        self.retain_exact_windows(|st, scan, left, right| {
            !windows[bkw_window_index::<C>(st, scan, left, right)]
                .is_empty()
        })
    }

    /// Remove exact local windows for which the cheap ordered run-prefix
    /// projection has no witness on at least one side.  This runs before the
    /// richer word-prefix projection so windows eliminated here never pay for
    /// the word fixed point.
    fn refine_run_prefix_reachability_relation(
        &mut self,
        prefixes: &SidePrefixPossible<S, C>,
    ) -> bool {
        self.retain_exact_windows(|st, scan, left, right| {
            !prefixes
                .prefixes(st, scan, left, right, LEFT_SIDE)
                .is_empty()
                && !prefixes
                    .prefixes(st, scan, left, right, RIGHT_SIDE)
                    .is_empty()
        })
    }

    /// Once the run-prefix relation is stable, remove exact local windows for
    /// which the richer ordered cell/word-prefix projection has no witness.
    fn refine_word_prefix_reachability_relation(
        &mut self,
        prefixes: &SidePrefixPossible<S, C>,
    ) -> bool {
        self.retain_exact_windows(|st, scan, left, right| {
            !prefixes
                .word_prefixes(st, scan, left, right, LEFT_SIDE)
                .is_empty()
                && !prefixes
                    .word_prefixes(st, scan, left, right, RIGHT_SIDE)
                    .is_empty()
        })
    }
}

/// Near-to-far run prefix of the tape strictly beyond one immediate neighbor.
///
/// Two complete runs keep exact lengths 1/2/3 and, beyond that, retain
/// run-length parity as `even >= 4` or `odd >= 5`.  The extra spill run uses
/// the same count lattice instead of collapsing to 1/2+, so the third retained
/// run can use the full `ReqRun` min/max/parity test too.
///
/// Beyond the spill, retain the color of one additional run when it is known.
/// This fourth-run color has no count component; when it moves inward, its
/// possible count is split across the existing five count classes.  Under
/// joint-bucket pressure this color is the first precision discarded, falling
/// back exactly to the old blank-vs-dirty far-tail summary.
// Full-run count codes. 1/2/3 are exact; the two larger codes are infinite
// parity classes rather than ordinary lower bounds.
const SIDE_PREFIX_EVEN_MANY: u8 = 4; // even lengths >= 4
const SIDE_PREFIX_ODD_MANY: u8 = 5; // odd lengths >= 5
// Pressure-only widening for the spill run. Unlike exact count 2, this means
// any length >= 2. Ordinary independent prefixes never construct it; the
// joint domain uses it before falling all the way to shape-unknown.
const SIDE_PREFIX_SPILL_MANY: u8 = 6;

fn side_prefix_color_bit(color: Color) -> u64 {
    let color = usize::from(color);
    if color < 64 { 1_u64 << color } else { u64::MAX }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct SidePrefixRun {
    color: Color,
    count: u8,
}

impl SidePrefixRun {
    const EMPTY: Self = Self { color: 0, count: 0 };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SidePrefixFar {
    Blank,
    // Exact color of the next run, but not its length. `farther_dirty` says
    // whether some nonblank cell is known strictly beyond that run.
    Run { color: Color, farther_dirty: bool },
    // Some nonblank cell exists farther out, but the next run color is lost.
    DirtyUnknown,
}

impl SidePrefixFar {
    const fn definitely_dirty(self) -> bool {
        match self {
            Self::Blank => false,
            Self::Run {
                color,
                farther_dirty,
            } => color != 0 || farther_dirty,
            Self::DirtyUnknown => true,
        }
    }

    const fn from_spill(spill: SidePrefixSpill) -> Self {
        match spill {
            SidePrefixSpill::Blank => Self::Blank,
            SidePrefixSpill::Run { color, far, .. } => Self::Run {
                color,
                farther_dirty: far.definitely_dirty(),
            },
            SidePrefixSpill::DirtyUnknown => Self::DirtyUnknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SidePrefixSpill {
    Blank,
    Run {
        color: Color,
        // Normally the same 1/2/3/even-many/odd-many lattice as
        // `SidePrefixRun`. `SIDE_PREFIX_SPILL_MANY` is a pressure-only 2+
        // widening used by the capped joint domain.
        count: u8,
        // One more run of ordered structure beyond the spill.
        far: SidePrefixFar,
    },
    // The forgotten remainder is definitely dirty, but its next run is lost.
    DirtyUnknown,
}

impl SidePrefixSpill {
    const fn definitely_dirty(self) -> bool {
        match self {
            Self::Blank => false,
            Self::Run { color, far, .. } => {
                color != 0 || far.definitely_dirty()
            },
            Self::DirtyUnknown => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct SidePrefix {
    runs: [SidePrefixRun; 2],
    len: u8,
    spill: SidePrefixSpill,
}

impl SidePrefix {
    const fn blank() -> Self {
        Self {
            runs: [SidePrefixRun::EMPTY; 2],
            len: 0,
            spill: SidePrefixSpill::Blank,
        }
    }

    const fn dirty_unknown() -> Self {
        Self {
            runs: [SidePrefixRun::EMPTY; 2],
            len: 0,
            spill: SidePrefixSpill::DirtyUnknown,
        }
    }

    fn definitely_dirty(self) -> bool {
        let mut index = 0;
        while index < usize::from(self.len) {
            if self.runs[index].color != 0 {
                return true;
            }
            index += 1;
        }
        self.spill.definitely_dirty()
    }

    const fn fourth_run_color(self) -> Option<Color> {
        match self.spill {
            SidePrefixSpill::Run {
                far: SidePrefixFar::Run { color, .. },
                ..
            } => Some(color),
            _ => None,
        }
    }

    fn far_colors_after_prepend(
        self,
        color: Color,
        next: Self,
        mut far_colors: u64,
    ) -> u64 {
        // Prepending a new run to two retained runs shifts the old fourth run
        // beyond the retained horizon. Preserve its color in the merged far
        // summary rather than losing it when the new spill/fourth pair forms.
        if self.len == 2
            && self.runs[0].color != color
            && let Some(fourth) = self.fourth_run_color()
        {
            far_colors |= side_prefix_color_bit(fourth);
        }

        // DirtyUnknown branches can split into the case where the prepended
        // nonblank accounts for all forgotten dirt. That successor has no
        // forgotten nonblank remainder, so only the infinite blank tail remains.
        if matches!(self.spill, SidePrefixSpill::DirtyUnknown)
            && matches!(next.spill, SidePrefixSpill::Blank)
        {
            return 1;
        }

        far_colors
    }

    const fn far_colors_after_pull(
        self,
        next: Self,
        far_colors: u64,
    ) -> u64 {
        // Pulling from DirtyUnknown may consume its last nonblank cell. The
        // explicit blank successor is the only case where the forgotten
        // remainder is known to have disappeared completely.
        if matches!(self.spill, SidePrefixSpill::DirtyUnknown)
            && matches!(next.spill, SidePrefixSpill::Blank)
        {
            1
        } else {
            far_colors
        }
    }

    fn unknown_pull_color_possible(
        self,
        far_colors: u64,
        color: Color,
    ) -> bool {
        if self.len != 0
            || !matches!(self.spill, SidePrefixSpill::DirtyUnknown)
        {
            return true;
        }

        far_colors & side_prefix_color_bit(color) != 0
    }

    /// Denotational subsumption used by the regression tests for the broad
    /// antichain state. No structural-prefix heuristic is used.
    fn subsumes(self, other: Self) -> bool {
        self == other
            || (matches!(self.spill, SidePrefixSpill::DirtyUnknown)
                && self.len == 0
                && other.definitely_dirty())
    }

    fn canonicalize(&mut self) {
        // A zero spill followed by an all-blank remainder is itself just blank
        // remainder.  Retain a zero spill only when it separates the retained
        // runs from known farther dirt.
        if matches!(
            self.spill,
            SidePrefixSpill::Run {
                color: 0,
                far: SidePrefixFar::Blank,
                ..
            }
        ) {
            self.spill = SidePrefixSpill::Blank;
        }

        // Finite zero runs immediately followed by an all-blank remainder are
        // likewise redundant.  This keeps the exact blank alternative unique.
        while matches!(self.spill, SidePrefixSpill::Blank)
            && self.len != 0
        {
            let far = usize::from(self.len) - 1;
            if self.runs[far].color != 0 {
                break;
            }
            self.runs[far] = SidePrefixRun::EMPTY;
            self.len -= 1;
        }
    }

    const fn spill_after_dropped(
        dropped: SidePrefixRun,
        old: SidePrefixSpill,
    ) -> SidePrefixSpill {
        SidePrefixSpill::Run {
            color: dropped.color,
            count: dropped.count,
            far: SidePrefixFar::from_spill(old),
        }
    }

    /// Once the spill is consumed, an exact fourth-run color becomes the new
    /// spill color but its length was deliberately not tracked. Split that
    /// unknown positive length across the existing finite count partition.
    fn for_each_suffix_after_spill(
        far: SidePrefixFar,
        mut emit: impl FnMut(SidePrefixSpill),
    ) {
        match far {
            SidePrefixFar::Blank => emit(SidePrefixSpill::Blank),
            SidePrefixFar::DirtyUnknown => {
                emit(SidePrefixSpill::DirtyUnknown);
            },
            SidePrefixFar::Run {
                color,
                farther_dirty,
            } => {
                let next_far = if farther_dirty {
                    SidePrefixFar::DirtyUnknown
                } else {
                    SidePrefixFar::Blank
                };
                for count in [
                    1,
                    2,
                    3,
                    SIDE_PREFIX_EVEN_MANY,
                    SIDE_PREFIX_ODD_MANY,
                ] {
                    emit(SidePrefixSpill::Run {
                        color,
                        count,
                        far: next_far,
                    });
                }
            },
        }
    }

    /// First pressure widening for the capped joint run product. Forget only
    /// the fourth-run color, retaining the old exact blank-vs-dirty fact.
    const fn widen_far_color(mut self) -> Self {
        if let SidePrefixSpill::Run { far, .. } = &mut self.spill
            && matches!(*far, SidePrefixFar::Run { .. })
        {
            *far = SidePrefixFar::DirtyUnknown;
        }
        self
    }

    /// Pressure widening used only by the capped joint run product. Preserve
    /// the spill color/far-tail fact but join every count >= 2 back to the
    /// original coarse 2+ state. The independent run domain remains precise.
    const fn widen_spill_count(mut self) -> Self {
        if let SidePrefixSpill::Run { count, .. } = &mut self.spill
            && *count != 1
        {
            *count = SIDE_PREFIX_SPILL_MANY;
        }
        self
    }

    /// Prepend one exact cell at the near end of the represented tail.
    /// Successors are emitted directly to avoid allocating a temporary `Vec`
    /// for every abstract edge in the fixed point.
    #[expect(clippy::excessive_nesting)]
    fn for_each_prepend(
        self,
        color: Color,
        mut emit: impl FnMut(Self),
    ) {
        if self.len == 0 {
            match self.spill {
                SidePrefixSpill::Blank => {
                    if color == 0 {
                        emit(self);
                        return;
                    }

                    emit(Self {
                        runs: [
                            SidePrefixRun { color, count: 1 },
                            SidePrefixRun::EMPTY,
                        ],
                        len: 1,
                        spill: SidePrefixSpill::Blank,
                    });
                    return;
                },
                SidePrefixSpill::Run {
                    color: spill_color,
                    count,
                    far,
                } => {
                    if color == spill_color {
                        // The exact prepended cell merges into the known spill
                        // run. Precise spill counts promote deterministically.
                        // A pressure-widened 2+ spill has the old three-way
                        // image: after adding one cell its length is any >= 3.
                        Self::for_each_suffix_after_spill(
                            far,
                            |suffix| {
                                if count == SIDE_PREFIX_SPILL_MANY {
                                    for next_count in [
                                        3,
                                        SIDE_PREFIX_EVEN_MANY,
                                        SIDE_PREFIX_ODD_MANY,
                                    ] {
                                        emit(Self {
                                            runs: [
                                                SidePrefixRun {
                                                    color,
                                                    count: next_count,
                                                },
                                                SidePrefixRun::EMPTY,
                                            ],
                                            len: 1,
                                            spill: suffix,
                                        });
                                    }
                                } else {
                                    let next_count = match count {
                                        1 => 2,
                                        2 => 3,
                                        3 => SIDE_PREFIX_EVEN_MANY,
                                        SIDE_PREFIX_EVEN_MANY => {
                                            SIDE_PREFIX_ODD_MANY
                                        },
                                        SIDE_PREFIX_ODD_MANY => {
                                            SIDE_PREFIX_EVEN_MANY
                                        },
                                        _ => unreachable!(),
                                    };
                                    emit(Self {
                                        runs: [
                                            SidePrefixRun {
                                                color,
                                                count: next_count,
                                            },
                                            SidePrefixRun::EMPTY,
                                        ],
                                        len: 1,
                                        spill: suffix,
                                    });
                                }
                            },
                        );
                        return;
                    }

                    // The prepended cell starts a new exact run.  Keep the old
                    // spill as the next known run instead of forgetting it.
                    emit(Self {
                        runs: [
                            SidePrefixRun { color, count: 1 },
                            SidePrefixRun::EMPTY,
                        ],
                        len: 1,
                        spill: self.spill,
                    });
                    return;
                },
                SidePrefixSpill::DirtyUnknown => {
                    // The old remainder is known dirty but its near run is
                    // forgotten. Conservatively enumerate every capped length
                    // of the new run. A nonzero new run may consume the last
                    // dirty cells, so both blank and dirty residuals are
                    // possible. A zero run cannot account for the old dirt.
                    for count in [
                        1,
                        2,
                        3,
                        SIDE_PREFIX_EVEN_MANY,
                        SIDE_PREFIX_ODD_MANY,
                    ] {
                        let mut dirty = Self {
                            runs: [
                                SidePrefixRun { color, count },
                                SidePrefixRun::EMPTY,
                            ],
                            len: 1,
                            spill: SidePrefixSpill::DirtyUnknown,
                        };
                        dirty.canonicalize();
                        emit(dirty);

                        if color != 0 {
                            let mut blank = dirty;
                            blank.spill = SidePrefixSpill::Blank;
                            blank.canonicalize();
                            emit(blank);
                        }
                    }
                    return;
                },
            }
        }

        let mut out = self;
        #[expect(clippy::match_same_arms)]
        if out.runs[0].color == color {
            out.runs[0].count = match out.runs[0].count {
                1 => 2,
                2 => 3,
                3 => SIDE_PREFIX_EVEN_MANY,
                SIDE_PREFIX_EVEN_MANY => SIDE_PREFIX_ODD_MANY,
                SIDE_PREFIX_ODD_MANY => SIDE_PREFIX_EVEN_MANY,
                _ => unreachable!(),
            };
            emit(out);
            return;
        }

        let new_near = SidePrefixRun { color, count: 1 };
        if out.len == 1 {
            out.runs[1] = out.runs[0];
            out.runs[0] = new_near;
            out.len = 2;
            out.canonicalize();
            emit(out);
            return;
        }

        debug_assert_eq!(out.len, 2);
        let dropped = out.runs[1];
        out.runs[1] = out.runs[0];
        out.runs[0] = new_near;

        // Keep one more run boundary instead of immediately degrading to a
        // blank/dirty bit. Only structure strictly beyond this spill is joined.
        out.spill = Self::spill_after_dropped(dropped, out.spill);
        out.canonicalize();
        emit(out);
    }

    /// Consume the nearest represented tail cell, emitting the exposed color
    /// and residual prefix directly without a temporary allocation.
    fn for_each_pull<const C: usize>(
        self,
        mut emit: impl FnMut(Color, Self),
    ) {
        if self.len == 0 {
            match self.spill {
                SidePrefixSpill::Blank => {
                    emit(0, self);
                },
                SidePrefixSpill::Run { color, count, far } => {
                    let residual = |next_count| {
                        let mut next = Self {
                            runs: [SidePrefixRun::EMPTY; 2],
                            len: 0,
                            spill: SidePrefixSpill::Run {
                                color,
                                count: next_count,
                                far,
                            },
                        };
                        next.canonicalize();
                        next
                    };

                    match count {
                        1 => Self::for_each_suffix_after_spill(
                            far,
                            |spill| {
                                let mut next = Self {
                                    runs: [SidePrefixRun::EMPTY; 2],
                                    len: 0,
                                    spill,
                                };
                                next.canonicalize();
                                emit(color, next);
                            },
                        ),
                        2 => emit(color, residual(1)),
                        3 => emit(color, residual(2)),
                        SIDE_PREFIX_EVEN_MANY => {
                            // even >= 4 minus one is either exact 3 (source 4)
                            // or odd >= 5.
                            emit(color, residual(3));
                            emit(color, residual(SIDE_PREFIX_ODD_MANY));
                        },
                        SIDE_PREFIX_ODD_MANY => {
                            emit(
                                color,
                                residual(SIDE_PREFIX_EVEN_MANY),
                            );
                        },
                        SIDE_PREFIX_SPILL_MANY => {
                            // 2+ minus one is either exactly one or still 2+.
                            emit(color, residual(1));
                            emit(
                                color,
                                residual(SIDE_PREFIX_SPILL_MANY),
                            );
                        },
                        _ => unreachable!(),
                    }
                },
                SidePrefixSpill::DirtyUnknown => {
                    // The forgotten remainder is dirty. Consuming a zero cannot
                    // remove that dirt. Consuming a nonzero may remove the last
                    // nonblank or may leave more dirt farther out.
                    for color in 0..C {
                        #[expect(clippy::cast_possible_truncation)]
                        let color = color as Color;
                        if color != 0 {
                            emit(color, Self::blank());
                        }
                        emit(color, Self::dirty_unknown());
                    }
                },
            }
            return;
        }

        let color = self.runs[0].color;
        let count = self.runs[0].count;

        let residual = |new_count: Option<u8>| {
            let mut next = self;
            if let Some(count) = new_count {
                next.runs[0].count = count;
            } else {
                next.runs[0] = next.runs[1];
                next.runs[1] = SidePrefixRun::EMPTY;
                next.len -= 1;
            }
            next.canonicalize();
            next
        };

        match count {
            1 => emit(color, residual(None)),
            2 | 3 => emit(color, residual(Some(count - 1))),
            // even >= 4 minus one is either exact 3 (when the source was 4)
            // or odd >= 5. Keep both cases explicitly.
            SIDE_PREFIX_EVEN_MANY => {
                emit(color, residual(Some(3)));
                emit(color, residual(Some(SIDE_PREFIX_ODD_MANY)));
            },
            // odd >= 5 minus one is always even >= 4.
            SIDE_PREFIX_ODD_MANY => {
                emit(color, residual(Some(SIDE_PREFIX_EVEN_MANY)));
            },
            _ => unreachable!(),
        }
    }
}

/// Ordered cell-prefix companion to `SidePrefix`. The ordinary run abstraction
/// remains useful for long homogeneous runs; this second domain retains short
/// periodic words such as `(1 2)+` instead of degrading them to a dirty spill
/// after only a few run boundaries.
///
/// `Periodic` is deliberately a widening. `min_cells` cells are guaranteed to
/// follow the stored primitive cycle from `phase`; any additional full cycles
/// may occur before `tail`. Widening an exact observed prefix to that family is
/// a sound over-approximation, and bounding/canonicalizing `min_cells` keeps the
/// forward fixed point finite.
const SIDE_WORD_LITERAL_CELLS: usize = 24;
const SIDE_WORD_MAX_PATTERN: usize = 8;
const SIDE_WORD_MIN_REPEATS: usize = 3;
// Bound the exact alternative antichain at each exact window/side. When it
// overflows, join the alternatives to their longest common guaranteed cell
// prefix instead of enumerating an exponential family of 24-cell literals.
// The joined unknown suffix is an over-approximation, so this can only weaken
// the extra word-prefix proof domain, never make it unsound.
const SIDE_WORD_MAX_ALTS_PER_WINDOW: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SideWordTail {
    Blank,
    DirtyUnknown,
    Unknown,
}

impl SideWordTail {
    const fn definitely_dirty(self) -> bool {
        matches!(self, Self::DirtyUnknown)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SideWordPrefix {
    Literal {
        cells: [Color; SIDE_WORD_LITERAL_CELLS],
        len: u8,
        tail: SideWordTail,
    },
    Periodic {
        word: [Color; SIDE_WORD_MAX_PATTERN],
        word_len: u8,
        phase: u8,
        min_cells: u16,
        tail: SideWordTail,
    },
}

impl SideWordPrefix {
    const fn blank() -> Self {
        Self::Literal {
            cells: [0; SIDE_WORD_LITERAL_CELLS],
            len: 0,
            tail: SideWordTail::Blank,
        }
    }

    const fn dirty_unknown() -> Self {
        Self::Literal {
            cells: [0; SIDE_WORD_LITERAL_CELLS],
            len: 0,
            tail: SideWordTail::DirtyUnknown,
        }
    }

    const fn unknown() -> Self {
        Self::Literal {
            cells: [0; SIDE_WORD_LITERAL_CELLS],
            len: 0,
            tail: SideWordTail::Unknown,
        }
    }

    const fn is_blank(self) -> bool {
        matches!(
            self,
            Self::Literal {
                len: 0,
                tail: SideWordTail::Blank,
                ..
            }
        )
    }

    const fn is_dirty_unknown(self) -> bool {
        matches!(
            self,
            Self::Literal {
                len: 0,
                tail: SideWordTail::DirtyUnknown,
                ..
            }
        )
    }

    const fn is_unconstrained(self) -> bool {
        matches!(
            self,
            Self::Literal {
                len: 0,
                tail: SideWordTail::Unknown,
                ..
            }
        )
    }

    fn definitely_dirty(self) -> bool {
        match self {
            Self::Literal { cells, len, tail } => {
                cells[..usize::from(len)]
                    .iter()
                    .any(|&color| color != 0)
                    || tail.definitely_dirty()
            },
            Self::Periodic {
                word,
                word_len,
                min_cells,
                tail,
                ..
            } => {
                min_cells != 0
                    && word[..usize::from(word_len)]
                        .iter()
                        .any(|&color| color != 0)
                    || tail.definitely_dirty()
            },
        }
    }

    fn guaranteed_len(self) -> usize {
        match self {
            Self::Literal { len, .. } => usize::from(len),
            Self::Periodic { min_cells, .. } => usize::from(min_cells),
        }
    }

    fn guaranteed_cell(self, index: usize) -> Option<Color> {
        match self {
            Self::Literal { cells, len, .. } => {
                (index < usize::from(len)).then_some(cells[index])
            },
            Self::Periodic {
                word,
                word_len,
                phase,
                min_cells,
                ..
            } => {
                if index >= usize::from(min_cells) {
                    return None;
                }
                let width = usize::from(word_len);
                Some(word[(usize::from(phase) + index) % width])
            },
        }
    }

    /// Compare the first `count` cells guaranteed by two prefixes.
    ///
    /// Hot antichain checks call this many times.  Specializing the four
    /// representation pairs avoids repeated enum dispatch through
    /// `guaranteed_cell` and avoids `% word_len` for every periodic cell.
    fn same_guaranteed_prefix(self, other: Self, count: usize) -> bool {
        debug_assert!(count <= self.guaranteed_len());
        debug_assert!(count <= other.guaranteed_len());

        match (self, other) {
            (
                Self::Literal { cells: a, .. },
                Self::Literal { cells: b, .. },
            ) => a[..count] == b[..count],
            (
                Self::Literal { cells, .. },
                Self::Periodic {
                    word,
                    word_len,
                    phase,
                    ..
                },
            ) => {
                let width = usize::from(word_len);
                let mut wi = usize::from(phase);
                debug_assert!(wi < width);

                for &cell in &cells[..count] {
                    if cell != word[wi] {
                        return false;
                    }
                    wi += 1;
                    if wi == width {
                        wi = 0;
                    }
                }
                true
            },
            (
                Self::Periodic {
                    word,
                    word_len,
                    phase,
                    ..
                },
                Self::Literal { cells, .. },
            ) => {
                let width = usize::from(word_len);
                let mut wi = usize::from(phase);
                debug_assert!(wi < width);

                for &cell in &cells[..count] {
                    if word[wi] != cell {
                        return false;
                    }
                    wi += 1;
                    if wi == width {
                        wi = 0;
                    }
                }
                true
            },
            (
                Self::Periodic {
                    word: a_word,
                    word_len: a_len,
                    phase: a_phase,
                    ..
                },
                Self::Periodic {
                    word: b_word,
                    word_len: b_len,
                    phase: b_phase,
                    ..
                },
            ) => {
                let a_width = usize::from(a_len);
                let b_width = usize::from(b_len);
                let mut ai = usize::from(a_phase);
                let mut bi = usize::from(b_phase);
                debug_assert!(ai < a_width);
                debug_assert!(bi < b_width);

                // Identical primitive cycle and phase is a common antichain
                // case; avoid walking the guaranteed cells at all.
                if a_width == b_width
                    && ai == bi
                    && a_word[..a_width] == b_word[..a_width]
                {
                    return true;
                }

                for _ in 0..count {
                    if a_word[ai] != b_word[bi] {
                        return false;
                    }
                    ai += 1;
                    if ai == a_width {
                        ai = 0;
                    }
                    bi += 1;
                    if bi == b_width {
                        bi = 0;
                    }
                }
                true
            },
        }
    }

    /// Equality of the represented prefix state, ignoring unused array cells.
    /// This replaces derived `self == other` in the hot subsumption path, where
    /// comparing all 24 literal cells is unnecessary for short literals.
    fn same_representation(self, other: Self) -> bool {
        match (self, other) {
            (
                Self::Literal {
                    cells: a,
                    len: a_len,
                    tail: a_tail,
                },
                Self::Literal {
                    cells: b,
                    len: b_len,
                    tail: b_tail,
                },
            ) => {
                a_len == b_len
                    && a_tail == b_tail
                    && a[..usize::from(a_len)]
                        == b[..usize::from(a_len)]
            },
            (
                Self::Periodic {
                    word: a_word,
                    word_len: a_len,
                    phase: a_phase,
                    min_cells: a_min,
                    tail: a_tail,
                },
                Self::Periodic {
                    word: b_word,
                    word_len: b_len,
                    phase: b_phase,
                    min_cells: b_min,
                    tail: b_tail,
                },
            ) => {
                a_len == b_len
                    && a_phase == b_phase
                    && a_min == b_min
                    && a_tail == b_tail
                    && a_word[..usize::from(a_len)]
                        == b_word[..usize::from(a_len)]
            },
            _ => false,
        }
    }

    fn periodic_min(width: usize, len: usize) -> u16 {
        let threshold = SIDE_WORD_MIN_REPEATS * width;
        let residue = len % width;
        let minimum = threshold + residue;
        debug_assert!(minimum <= len);
        u16::try_from(minimum).unwrap_or(u16::MAX)
    }

    fn canonical_at_least_min(width: usize, min_cells: usize) -> u16 {
        let threshold = SIDE_WORD_MIN_REPEATS * width;
        #[expect(clippy::int_plus_one)]
        if min_cells <= threshold + width - 1 {
            return u16::try_from(min_cells).unwrap_or(u16::MAX);
        }

        let residue = min_cells % width;
        u16::try_from(threshold + residue).unwrap_or(u16::MAX)
    }

    fn from_literal(
        cells: [Color; SIDE_WORD_LITERAL_CELLS],
        len: usize,
        tail: SideWordTail,
    ) -> Self {
        debug_assert!(len <= SIDE_WORD_LITERAL_CELLS);

        // Width one is intentionally left to the original run-prefix domain.
        // Search the smallest nontrivial period so the stored cycle is
        // primitive automatically. Comparing the shifted slices is equivalent
        // to `cells[index] == cells[index % width]`, but avoids a remainder
        // operation for every cell of every candidate width.
        for width in
            2..=SIDE_WORD_MAX_PATTERN.min(len / SIDE_WORD_MIN_REPEATS)
        {
            if cells[width..len] == cells[..len - width] {
                // Reject a homogeneous pseudo-word. A smaller width-one period
                // would only duplicate the existing run abstraction.
                if cells[..width].iter().all(|&color| color == cells[0])
                {
                    continue;
                }

                let mut word = [0; SIDE_WORD_MAX_PATTERN];
                word[..width].copy_from_slice(&cells[..width]);
                return Self::Periodic {
                    word,
                    word_len: u8::try_from(width)
                        .expect("side word width fits in u8"),
                    phase: 0,
                    min_cells: Self::periodic_min(width, len),
                    tail,
                };
            }
        }

        Self::Literal {
            cells,
            len: u8::try_from(len)
                .expect("side word literal length fits in u8"),
            tail,
        }
    }

    /// Fast path for prepending to a retained, non-full literal.
    ///
    /// The old literal has already failed every period width eligible at its
    /// old length. If prepending one cell makes the new sequence periodic with
    /// width `w`, removing that first cell leaves a suffix with the same period.
    /// Therefore the only width worth testing is one that becomes eligible at
    /// this exact length. With the three-repeat promotion threshold, that is
    /// `len / 3` exactly when `len` is divisible by three.
    fn from_literal_after_prepend(
        cells: [Color; SIDE_WORD_LITERAL_CELLS],
        len: usize,
        tail: SideWordTail,
    ) -> Self {
        debug_assert!(0 < len && len <= SIDE_WORD_LITERAL_CELLS);

        if len.is_multiple_of(SIDE_WORD_MIN_REPEATS) {
            let width = len / SIDE_WORD_MIN_REPEATS;
            if (2..=SIDE_WORD_MAX_PATTERN).contains(&width)
                && cells[width..len] == cells[..len - width]
                && !cells[..width]
                    .iter()
                    .all(|&color| color == cells[0])
            {
                let mut word = [0; SIDE_WORD_MAX_PATTERN];
                word[..width].copy_from_slice(&cells[..width]);
                return Self::Periodic {
                    word,
                    word_len: u8::try_from(width)
                        .expect("side word width fits in u8"),
                    phase: 0,
                    min_cells: u16::try_from(len)
                        .expect("side word literal length fits in u16"),
                    tail,
                };
            }
        }

        Self::Literal {
            cells,
            len: u8::try_from(len)
                .expect("side word literal length fits in u8"),
            tail,
        }
    }

    #[expect(clippy::match_same_arms)]
    const fn tail_after_dropped(
        color: Color,
        tail: SideWordTail,
    ) -> SideWordTail {
        match tail {
            SideWordTail::Unknown => SideWordTail::Unknown,
            SideWordTail::DirtyUnknown => SideWordTail::DirtyUnknown,
            SideWordTail::Blank if color == 0 => SideWordTail::Blank,
            SideWordTail::Blank => SideWordTail::DirtyUnknown,
        }
    }

    fn periodic_to_literal_with_prepend(
        word: [Color; SIDE_WORD_MAX_PATTERN],
        word_len: u8,
        phase: u8,
        min_cells: u16,
        color: Color,
    ) -> Self {
        let width = usize::from(word_len);
        let mut cells = [0; SIDE_WORD_LITERAL_CELLS];
        cells[0] = color;
        let take =
            (SIDE_WORD_LITERAL_CELLS - 1).min(usize::from(min_cells));
        for index in 0..take {
            cells[index + 1] =
                word[(usize::from(phase) + index) % width];
        }

        // A broken periodic boundary can have the variable repetition stop at
        // several farther positions. Retain its exact near cells but join the
        // remainder conservatively.
        Self::from_literal(cells, take + 1, SideWordTail::Unknown)
    }

    /// Prepend one exact cell. Unlike pulling, prepending never branches, so
    /// return the unique successor directly instead of routing it through a
    /// callback (and, at joint call sites, a temporary one-element `Vec`).
    fn prepend(self, color: Color) -> Self {
        match self {
            Self::Literal { cells, len, tail } => {
                let len = usize::from(len);
                if len == 0 && tail == SideWordTail::Blank && color == 0
                {
                    return self;
                }

                if len < SIDE_WORD_LITERAL_CELLS {
                    let mut next = [0; SIDE_WORD_LITERAL_CELLS];
                    next[0] = color;
                    next[1..=len].copy_from_slice(&cells[..len]);
                    return Self::from_literal_after_prepend(
                        next,
                        len + 1,
                        tail,
                    );
                }

                let dropped = cells[SIDE_WORD_LITERAL_CELLS - 1];
                let mut next = [0; SIDE_WORD_LITERAL_CELLS];
                next[0] = color;
                next[1..].copy_from_slice(
                    &cells[..SIDE_WORD_LITERAL_CELLS - 1],
                );
                let next_tail = Self::tail_after_dropped(dropped, tail);
                Self::from_literal(
                    next,
                    SIDE_WORD_LITERAL_CELLS,
                    next_tail,
                )
            },
            Self::Periodic {
                word,
                word_len,
                phase,
                min_cells,
                tail,
            } => {
                let width = usize::from(word_len);
                let previous = (usize::from(phase) + width - 1) % width;
                if color == word[previous] {
                    let next_min =
                        usize::from(min_cells).saturating_add(1);
                    Self::Periodic {
                        word,
                        word_len,
                        phase: u8::try_from(previous)
                            .expect("side word phase fits in u8"),
                        min_cells: Self::canonical_at_least_min(
                            width, next_min,
                        ),
                        tail,
                    }
                } else {
                    Self::periodic_to_literal_with_prepend(
                        word, word_len, phase, min_cells, color,
                    )
                }
            },
        }
    }

    fn emit_tail<const C: usize>(
        tail: SideWordTail,
        mut emit: impl FnMut(Color, Self),
    ) {
        match tail {
            SideWordTail::Blank => emit(0, Self::blank()),
            SideWordTail::DirtyUnknown => {
                for color in 0..C {
                    #[expect(clippy::cast_possible_truncation)]
                    let color = color as Color;
                    if color != 0 {
                        emit(color, Self::blank());
                    }
                    emit(color, Self::dirty_unknown());
                }
            },
            SideWordTail::Unknown => {
                for color in 0..C {
                    #[expect(clippy::cast_possible_truncation)]
                    emit(color as Color, Self::unknown());
                }
            },
        }
    }

    fn for_each_pull<const C: usize>(
        self,
        mut emit: impl FnMut(Color, Self),
    ) {
        match self {
            Self::Literal { cells, len, tail } => {
                let len = usize::from(len);
                if len == 0 {
                    Self::emit_tail::<C>(tail, emit);
                    return;
                }

                let color = cells[0];
                if len == 1 {
                    let residual = match tail {
                        SideWordTail::Blank => Self::blank(),
                        SideWordTail::DirtyUnknown => {
                            Self::dirty_unknown()
                        },
                        SideWordTail::Unknown => Self::unknown(),
                    };
                    emit(color, residual);
                    return;
                }

                let mut next = [0; SIDE_WORD_LITERAL_CELLS];
                next[..len - 1].copy_from_slice(&cells[1..len]);
                emit(color, Self::from_literal(next, len - 1, tail));
            },
            Self::Periodic {
                word,
                word_len,
                phase,
                min_cells,
                tail,
            } => {
                let width = usize::from(word_len);
                let color = word[usize::from(phase)];
                let next_phase = (usize::from(phase) + 1) % width;
                let minimum = usize::from(min_cells);

                if minimum > 1 {
                    emit(
                        color,
                        Self::Periodic {
                            word,
                            word_len,
                            phase: u8::try_from(next_phase)
                                .expect("side word phase fits in u8"),
                            min_cells: Self::canonical_at_least_min(
                                width,
                                minimum - 1,
                            ),
                            tail,
                        },
                    );
                    return;
                }

                // `AtLeast(1 + k*width)` splits after one pull into the case
                // k=0 (the periodic segment ended) and k>=1 (at least one
                // whole cycle remains). This is the word-level counterpart of
                // pulling from a `1..` monochromatic run.
                let residual = match tail {
                    SideWordTail::Blank => Self::blank(),
                    SideWordTail::DirtyUnknown => Self::dirty_unknown(),
                    SideWordTail::Unknown => Self::unknown(),
                };
                emit(color, residual);
                emit(
                    color,
                    Self::Periodic {
                        word,
                        word_len,
                        phase: u8::try_from(next_phase)
                            .expect("side word phase fits in u8"),
                        min_cells: u16::try_from(width)
                            .expect("side word width fits in u16"),
                        tail,
                    },
                );
            },
        }
    }

    /// Denotational subsumption used to keep each exact window/side as a
    /// small antichain. In particular, a retained exact prefix followed by an
    /// unknown tail covers every more-specific continuation with that prefix.
    fn subsumes(self, other: Self) -> bool {
        if self.is_unconstrained() || self.same_representation(other) {
            return true;
        }

        if self.is_dirty_unknown() {
            return other.definitely_dirty();
        }

        #[expect(clippy::match_like_matches_macro)]
        let unknown_after_guarantee = match self {
            Self::Literal {
                tail: SideWordTail::Unknown,
                ..
            }
            | Self::Periodic {
                tail: SideWordTail::Unknown,
                ..
            } => true,
            _ => false,
        };
        if !unknown_after_guarantee {
            return false;
        }

        let required = self.guaranteed_len();
        if other.guaranteed_len() < required {
            return false;
        }

        self.same_guaranteed_prefix(other, required)
    }

    fn prefix_compatible(self, other: Self) -> bool {
        if self.is_unconstrained() || other.is_unconstrained() {
            return true;
        }

        let common = self.guaranteed_len().min(other.guaranteed_len());
        if !self.same_guaranteed_prefix(other, common) {
            return false;
        }

        // This deliberately checks only jointly guaranteed cells. Optional
        // cycles and unknown tails are existential, so comparing farther would
        // require a full regular-language intersection. The guaranteed prefix
        // alone is already much stronger than the old two-run horizon and is
        // sufficient to reject incompatible repeated words safely.
        true
    }
}

fn side_word_requirement(span: &Span) -> SideWordPrefix {
    let mut cells = [0; SIDE_WORD_LITERAL_CELLS];
    let mut len = 0_usize;
    let mut skip = 1_usize;

    let append = |cells: &mut [Color; SIDE_WORD_LITERAL_CELLS],
                  len: &mut usize,
                  color: Color|
     -> bool {
        if *len == SIDE_WORD_LITERAL_CELLS {
            return false;
        }
        cells[*len] = color;
        *len += 1;
        true
    };

    for Block { color, count } in span.span.iter() {
        let minimum = usize::from(count.minimum());
        let start = skip.min(minimum);
        skip -= start;
        for _ in start..minimum {
            if !append(&mut cells, &mut len, *color) {
                return SideWordPrefix::from_literal(
                    cells,
                    len,
                    SideWordTail::Unknown,
                );
            }
        }
        if count.is_indef() {
            return SideWordPrefix::from_literal(
                cells,
                len,
                SideWordTail::Unknown,
            );
        }
    }

    if skip != 0 {
        return match span.end {
            TapeEnd::Blanks => SideWordPrefix::blank(),
            TapeEnd::Unknown => SideWordPrefix::unknown(),
        };
    }

    let tail = match span.end {
        TapeEnd::Blanks => SideWordTail::Blank,
        TapeEnd::Unknown => SideWordTail::Unknown,
    };
    SideWordPrefix::from_literal(cells, len, tail)
}

// Shared by independent and same-witness joint run-prefix checks.
#[derive(Clone, Copy)]
struct ReqRun {
    color: Color,
    min: u16,
    max: Option<u16>,
    // Exact run-count parity when the backward description proves it.
    parity: Option<u8>,
}

impl ReqRun {
    const EMPTY: Self = Self {
        color: 0,
        min: 0,
        max: Some(0),
        parity: Some(0),
    };
}

#[derive(Clone, Copy)]
struct Requirement {
    // The two full runs plus the spill run retain full count information.
    runs: [ReqRun; 3],

    // The forward domain keeps only the color of one additional run, so the
    // backward requirement needs no fourth count/parity descriptor either.
    fourth_color: Option<Color>,

    // Number of explicit residual runs, capped at four.
    run_count: u8,

    // Bit i says some explicit nonblank residual run occurs at position i or
    // farther, for i in 0..=4. Position 4 summarizes everything strictly
    // beyond the fourth retained run.
    suffix_nonblank: u8,

    // `suffix_colors[i]` is the union of explicit residual-run colors at
    // position i or farther. The joint forward domain compares this against
    // its merged forgotten-tail color mask; independent matching ignores it.
    suffix_colors: [u64; 5],
    end_unknown: bool,
}

impl Requirement {
    const EMPTY: Self = Self {
        runs: [ReqRun::EMPTY; 3],
        fourth_color: None,
        run_count: 0,
        suffix_nonblank: 0,
        suffix_colors: [0; 5],
        end_unknown: false,
    };

    const fn unconstrained(self) -> bool {
        self.run_count == 0 && self.end_unknown
    }
}

#[derive(Clone, Copy)]
struct RequirementSet {
    reqs: [Requirement; 2],
    len: u8,
    unconstrained: bool,
}

// Both triple analyses consume exactly the same mandatory span triples.
// Keep their distinct forward facts, but compile the backward requirements
// once per configuration. Packed triples are a projection of the same rows.
struct TripleRequirements<const C: usize> {
    masks: [[u64; C]; C],
    packed: u64,
}

impl<const C: usize> TripleRequirements<C> {
    const fn add(&mut self, a: usize, b: usize, c: usize) {
        self.masks[a][b] |= 1_u64 << c;
        if C <= JOINT_SIDE_TRIPLE_MAX_COLORS {
            self.packed |= 1_u64 << ((a * C + b) * C + c);
        }
    }

    fn compile(span: &Span) -> Self {
        let mut req = Self {
            masks: [[0; C]; C],
            packed: 0,
        };
        let mut previous_last: Option<usize> = None;
        let mut previous_suffix2: Option<(usize, usize)> = None;

        for block in span.span.iter() {
            let color = block.color as usize;
            let minimum = block.count.minimum();
            if let Some((a, b)) = previous_suffix2 {
                req.add(a, b, color);
            }
            if minimum >= 2 {
                if let Some(a) = previous_last {
                    req.add(a, color, color);
                }
                if minimum >= 3 {
                    req.add(color, color, color);
                }
                previous_suffix2 = Some((color, color));
            } else if block.count.is_single() {
                previous_suffix2 = previous_last.map(|a| (a, color));
            } else {
                previous_suffix2 = None;
            }
            previous_last = Some(color);
        }

        if matches!(&span.end, &TapeEnd::Blanks) {
            // The infinite blank suffix guarantees every boundary triple
            // that can be formed from the fixed explicit suffix, plus 000.
            if let Some((a, b)) = previous_suffix2 {
                req.add(a, b, 0);
            }
            if let Some(a) = previous_last {
                req.add(a, 0, 0);
            }
            req.add(0, 0, 0);
        }

        req
    }
}

/// Cached backward requirements belong to a single immutable tape.
/// Preparation can run one matcher at a time. Backstepping shares all six.
struct TapeFacts<'tape, const C: usize> {
    tape: &'tape Tape,
    slot: (usize, usize),
    neighbors: [Option<usize>; 2],
    triples: OnceCell<[TripleRequirements<C>; 2]>,
    runs: OnceCell<[RequirementSet; 2]>,
    words: OnceCell<[SideWordPrefix; 2]>,
}

fn req_run(color: Color, count: BlockCount) -> ReqRun {
    match count {
        BlockCount::Exact(count) => ReqRun {
            color,
            min: u16::from(count),
            max: Some(u16::from(count)),
            parity: Some(count & 1),
        },
        BlockCount::AtLeast(count) => ReqRun {
            color,
            min: u16::from(count),
            max: None,
            parity: None,
        },
    }
}

#[expect(clippy::cast_possible_truncation)]
fn side_run_requirements(span: &Span) -> RequirementSet {
    // Adjacent runs always have distinct colors. Consuming the near
    // cell either removes the first run or leaves a shorter one.
    let mut reqs = [Requirement::EMPTY; 2];
    let split = span.span.first().is_some_and(|b| b.count.can_be_one());
    let len = if split { 2 } else { 1 };
    for (alt, req) in reqs.iter_mut().take(len).enumerate() {
        req.end_unknown = span.end == TapeEnd::Unknown;
        let mut runs = 0_usize;
        for (i, block) in span.span.iter().enumerate() {
            if !req.end_unknown
                && i + 1 == span.span.len()
                && block.blank()
            {
                continue;
            }
            let mut count = block.count;
            if i == 0 {
                if count.is_single() || (split && alt == 0) {
                    continue;
                }
                count.decrement_after_pull();
            }
            let color = block.color;
            if runs < 3 {
                req.runs[runs] = req_run(color, count);
            } else if runs == 3 {
                req.fourth_color = Some(color);
            }
            let depth = runs.min(4) + 1;
            if color != 0 {
                req.suffix_nonblank |= (1_u8 << depth) - 1;
            }
            let bit = side_prefix_color_bit(color);
            for mask in req.suffix_colors.iter_mut().take(depth) {
                *mask |= bit;
            }
            runs += 1;
            if runs > 4 && req.suffix_nonblank & (1 << 4) != 0 {
                break;
            }
        }
        req.run_count = runs.min(4) as u8;
        if req.end_unknown && (1..=3).contains(&runs) {
            let last = &mut req.runs[runs - 1];
            last.max = None;
            last.parity = None;
        }
    }
    RequirementSet {
        reqs,
        len: len as u8,
        unconstrained: (0..len).any(|alt| reqs[alt].unconstrained()),
    }
}

fn precise_count_matches(count: u8, req: ReqRun) -> bool {
    match count {
        1..=3 => {
            let value = u16::from(count);
            value >= req.min
                && req.max.is_none_or(|max| value <= max)
                && req.parity.is_none_or(|parity| parity == count & 1)
        },
        SIDE_PREFIX_EVEN_MANY | SIDE_PREFIX_ODD_MANY => {
            let (minimum, odd) = if count == SIDE_PREFIX_EVEN_MANY {
                (4_u16, false)
            } else {
                (5_u16, true)
            };
            if req.parity.is_some_and(|parity| (parity != 0) != odd) {
                return false;
            }
            let mut first =
                if req.min > minimum { req.min } else { minimum };
            if (first & 1 != 0) != odd {
                first = first.saturating_add(1);
            }
            req.max.is_none_or(|max| first <= max)
        },
        _ => unreachable!(),
    }
}

fn widened_spill_count_matches(req: ReqRun) -> bool {
    // Intersect the widened spill language [2, +inf) with the backward
    // requirement's interval/parity.
    let mut first = req.min.max(2);
    if let Some(parity) = req.parity
        && (first & 1) != u16::from(parity)
    {
        first = first.saturating_add(1);
    }
    req.max.is_none_or(|max| first <= max)
}

#[expect(clippy::comparison_chain)]
fn side_run_colors_compatible(
    prefix: SidePrefix,
    req: Requirement,
) -> bool {
    let prefix_len = usize::from(prefix.len);
    let req_len = req.run_count as usize;
    let common = prefix_len.min(req_len);

    // Check every retained color before doing any interval/parity arithmetic.
    // Later-run color mismatches are common and can reject a candidate without
    // paying for precise count intersection on the earlier runs.
    for index in 0..common {
        if prefix.runs[index].color != req.runs[index].color {
            return false;
        }
    }

    let mut known_len = prefix_len;
    let SidePrefixSpill::Run { color, far, .. } = prefix.spill else {
        return true;
    };

    if req_len > known_len {
        if color != req.runs[known_len].color {
            return false;
        }
        known_len += 1;
    } else {
        return true;
    }

    let SidePrefixFar::Run { color, .. } = far else {
        return true;
    };
    if req_len <= known_len {
        return true;
    }

    let required_color = if known_len < 3 {
        Some(req.runs[known_len].color)
    } else if known_len == 3 {
        req.fourth_color
    } else {
        None
    };
    required_color == Some(color)
}

fn side_run_matches_with_far_colors(
    prefix: SidePrefix,
    req: Requirement,
    far_colors: Option<u64>,
) -> bool {
    if !side_run_colors_compatible(prefix, req) {
        return false;
    }

    let prefix_len = usize::from(prefix.len);
    let req_len = req.run_count as usize;
    let common = prefix_len.min(req_len);

    for index in 0..common {
        if !precise_count_matches(
            prefix.runs[index].count,
            req.runs[index],
        ) {
            return false;
        }
    }

    if prefix_len > req_len {
        // The backward description can supply additional run
        // structure only when its explicit prefix ends in `?`.
        return req.end_unknown;
    }

    let mut known_len = prefix_len;
    let tail_dirty;

    match prefix.spill {
        SidePrefixSpill::Blank => {
            tail_dirty = false;
        },
        SidePrefixSpill::DirtyUnknown => {
            tail_dirty = true;
        },
        SidePrefixSpill::Run { count, far, .. } => {
            // The color prepass above has already checked this run. Only the
            // expensive count-language intersection remains here.
            if req_len <= known_len {
                return req.end_unknown;
            }
            let required = req.runs[known_len];
            let count_matches = if count == SIDE_PREFIX_SPILL_MANY {
                widened_spill_count_matches(required)
            } else {
                precise_count_matches(count, required)
            };
            if !count_matches {
                return false;
            }
            known_len += 1;

            match far {
                SidePrefixFar::Blank => {
                    tail_dirty = false;
                },
                SidePrefixFar::DirtyUnknown => {
                    tail_dirty = true;
                },
                SidePrefixFar::Run { farther_dirty, .. } => {
                    if req_len <= known_len {
                        return req.end_unknown;
                    }

                    // Fourth-run color compatibility was handled by the cheap
                    // prepass; the forward abstraction deliberately has no
                    // fourth-run count to check.
                    known_len += 1;
                    tail_dirty = farther_dirty;
                },
            }
        },
    }

    if known_len > req_len {
        return req.end_unknown;
    }

    if tail_dirty {
        if let Some(possible_colors) = far_colors {
            let required_colors = req.suffix_colors[known_len.min(4)];
            if required_colors & !possible_colors != 0 {
                return false;
            }
        }

        req.end_unknown
            || req.suffix_nonblank & (1_u8 << known_len) != 0
    } else {
        req.suffix_nonblank & (1_u8 << known_len) == 0
    }
}

fn side_run_matches(prefix: SidePrefix, req: Requirement) -> bool {
    side_run_matches_with_far_colors(prefix, req, None)
}

/// Same exact-window conditioning as `SidePossible`, but keeps alternatives
/// instead of unioning their ordered near-tail run structure.
const SIDE_PREFIX_HAS_BLANK: u8 = 1;
const SIDE_PREFIX_HAS_DIRTY_UNKNOWN: u8 = 2;
const SIDE_PREFIX_UNCONSTRAINED: u8 =
    SIDE_PREFIX_HAS_BLANK | SIDE_PREFIX_HAS_DIRTY_UNKNOWN;

struct SidePrefixPossible<const S: usize, const C: usize> {
    // Flattened [window][side] -> reachable run-prefix alternatives.
    windows: Vec<Vec<SidePrefix>>,

    // Parallel ordered cell/word-prefix alternatives. This is a second sound
    // projection of the same forward executions, so backward configurations
    // must be compatible with both domains.
    word_windows: Vec<Vec<SideWordPrefix>>,

    // Cached membership of the broad alternatives for the original run
    // abstraction.
    flags: Vec<u8>,

    // Broad-state flags for the word abstraction. Bit 0 = exact blank,
    // bit 1 = dirty unknown, bit 2 = fully unknown/unconstrained.
    word_flags: Vec<u8>,
}

impl<const S: usize, const C: usize> SidePrefixPossible<S, C> {
    const fn index(
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
        side: usize,
    ) -> usize {
        bkw_window_index::<C>(st, scan, left, right) * 2 + side
    }

    fn new_run_only() -> Self {
        let len = S * C * C * C * 2;
        Self {
            windows: (0..len).map(|_| Vec::new()).collect(),
            word_windows: Vec::new(),
            flags: vec![0; len],
            word_flags: Vec::new(),
        }
    }

    fn init_word_storage(&mut self) {
        debug_assert_eq!(self.word_windows.len(), 0);
        debug_assert_eq!(self.word_flags.len(), 0);
        let len = self.windows.len();
        self.word_windows = (0..len).map(|_| Vec::new()).collect();
        self.word_flags = vec![0; len];
    }

    fn prefixes(
        &self,
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
        side: usize,
    ) -> &[SidePrefix] {
        &self.windows[Self::index(st, scan, left, right, side)]
    }

    fn word_prefixes(
        &self,
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
        side: usize,
    ) -> &[SideWordPrefix] {
        &self.word_windows[Self::index(st, scan, left, right, side)]
    }

    fn word_side_unconstrained(
        &self,
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
        side: usize,
    ) -> bool {
        let flags =
            self.word_flags[Self::index(st, scan, left, right, side)];
        flags & 0b100 != 0 || flags & 0b011 == 0b011
    }

    fn word_has_unknown_index(&self, index: usize) -> bool {
        self.word_flags[index] & 0b100 != 0
    }

    fn side_unconstrained(
        &self,
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
        side: usize,
    ) -> bool {
        self.flags[Self::index(st, scan, left, right, side)]
            == SIDE_PREFIX_UNCONSTRAINED
    }

    fn has_dirty_unknown_index(&self, index: usize) -> bool {
        self.flags[index] & SIDE_PREFIX_HAS_DIRTY_UNKNOWN != 0
    }
}

/// Normalize a physical left/right pair to push/pull order. The same
/// permutation converts the updated pair back to physical order.
#[derive(Clone, Copy)]
struct WindowMove {
    right: bool,
    buried: usize,
    scan: usize,
    print: usize,
}

impl WindowMove {
    const fn new(
        right: bool,
        left_cell: usize,
        right_cell: usize,
        print: usize,
    ) -> Self {
        let (buried, scan) = if right {
            (left_cell, right_cell)
        } else {
            (right_cell, left_cell)
        };
        Self {
            right,
            buried,
            scan,
            print,
        }
    }

    const fn orient<T>(&self, first: T, second: T) -> [T; 2] {
        if self.right {
            [first, second]
        } else {
            [second, first]
        }
    }

    const fn neighbors(&self, exposed: usize) -> [usize; 2] {
        self.orient(self.print, exposed)
    }

    const fn allowed<const S: usize, const C: usize>(
        &self,
        windows: &WinPossible<S, C>,
        next: usize,
    ) -> u64 {
        window_child_mask(
            next, self.scan, self.right, self.print, windows,
        )
    }

    const fn exposed<const S: usize, const C: usize>(
        &self,
        windows: &WinPossible<S, C>,
        next: usize,
        source: &WindowSideSummary<C>,
    ) -> u64 {
        let pull = if self.right { RIGHT_SIDE } else { LEFT_SIDE };
        source.pairs[pull][self.scan] & self.allowed(windows, next)
    }
}

fn set_bits(mut mask: u64) -> impl Iterator<Item = usize> {
    core::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let bit = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        Some(bit)
    })
}

#[derive(Clone, Copy)]
struct SidePrefixNode<P> {
    side: usize,
    st: usize,
    scan: usize,
    left: usize,
    right: usize,
    prefix: P,
}

trait PrefixTransfer: Copy {
    fn prepend_each(self, color: Color, visit: impl FnMut(Self));
    fn pull_each<const C: usize>(self, visit: impl FnMut(Color, Self));
}

impl PrefixTransfer for SidePrefix {
    fn prepend_each(self, color: Color, visit: impl FnMut(Self)) {
        self.for_each_prepend(color, visit);
    }
    fn pull_each<const C: usize>(self, visit: impl FnMut(Color, Self)) {
        self.for_each_pull::<C>(visit);
    }
}

impl PrefixTransfer for SideWordPrefix {
    fn prepend_each(self, color: Color, mut visit: impl FnMut(Self)) {
        visit(self.prepend(color));
    }
    fn pull_each<const C: usize>(self, visit: impl FnMut(Color, Self)) {
        self.for_each_pull::<C>(visit);
    }
}

impl<P: PrefixTransfer> SidePrefixNode<P> {
    #[expect(clippy::cast_possible_truncation)]
    fn successors<const S: usize, const C: usize>(
        &self,
        trans: &Transitions<S, C>,
        exposed: &[u64],
        mut visit: impl FnMut(usize, usize, usize, usize, P),
    ) {
        let Some((print, shift, next)) = trans[self.st][self.scan]
        else {
            return;
        };
        let step = WindowMove::new(shift, self.left, self.right, print);
        let mut emit = |color, prefix| {
            let [left, right] = step.neighbors(color);
            visit(next, step.scan, left, right, prefix);
        };
        if self.side == usize::from(!shift) {
            let index = bkw_window_index::<C>(
                self.st, self.scan, self.left, self.right,
            );
            self.prefix.prepend_each(step.buried as Color, |prefix| {
                for color in set_bits(exposed[index]) {
                    emit(color, prefix);
                }
            });
        } else {
            self.prefix.pull_each::<C>(|color, prefix| {
                emit(usize::from(color), prefix);
            });
        }
    }
}

const JOINT_SHORT_DEPTH: usize = 3;

/// Tiny left/right reduced product retaining the first two cells strictly
/// beyond each immediate neighbor in the *same* forward execution.  Each side
/// also remembers whether everything after those cells is certainly blank.
/// Unknown forgotten tails are deliberately widened: the power comes from
/// correlating the two near prefixes, not from another long-horizon domain.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct JointShortSide {
    cells: [Color; JOINT_SHORT_DEPTH],
    len: u8,
    end_blank: bool,
}

impl JointShortSide {
    const fn blank() -> Self {
        Self {
            cells: [0; JOINT_SHORT_DEPTH],
            len: 0,
            end_blank: true,
        }
    }

    fn prepend(self, color: Color) -> Self {
        if self.len == 0 && self.end_blank && color == 0 {
            return self;
        }

        let mut out = self;
        let len = usize::from(out.len);
        if len < JOINT_SHORT_DEPTH {
            let mut index = len;
            while index != 0 {
                out.cells[index] = out.cells[index - 1];
                index -= 1;
            }
            out.cells[0] = color;
            out.len += 1;
            return out;
        }

        let dropped = out.cells[JOINT_SHORT_DEPTH - 1];
        let mut index = JOINT_SHORT_DEPTH - 1;
        while index != 0 {
            out.cells[index] = out.cells[index - 1];
            index -= 1;
        }
        out.cells[0] = color;
        out.end_blank &= dropped == 0;
        out
    }

    fn for_each_pull<const C: usize>(
        self,
        mut emit: impl FnMut(Color, Self),
    ) {
        let len = usize::from(self.len);
        if len != 0 {
            let color = self.cells[0];
            let mut out = self;
            let mut index = 1;
            while index < len {
                out.cells[index - 1] = out.cells[index];
                index += 1;
            }
            out.cells[len - 1] = 0;
            out.len -= 1;
            emit(color, out);
            return;
        }

        if self.end_blank {
            emit(0, self);
            return;
        }

        for color in 0..C {
            #[expect(clippy::cast_possible_truncation)]
            emit(color as Color, self);
        }
    }

    fn cell(self, index: usize) -> Option<Color> {
        if index < usize::from(self.len) {
            Some(self.cells[index])
        } else if self.end_blank {
            Some(0)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct JointShortPrefix {
    left: JointShortSide,
    right: JointShortSide,
}

impl JointShortPrefix {
    const fn blank() -> Self {
        Self {
            left: JointShortSide::blank(),
            right: JointShortSide::blank(),
        }
    }
}

struct JointWindows<P, const S: usize, const C: usize> {
    windows: Vec<Vec<P>>,
}

impl<P, const S: usize, const C: usize> JointWindows<P, S, C> {
    fn new() -> Self {
        Self {
            windows: (0..S * C * C * C).map(|_| Vec::new()).collect(),
        }
    }
    fn window(
        &self,
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
    ) -> &[P] {
        &self.windows[bkw_window_index::<C>(st, scan, left, right)]
    }
}

type JointShortPossible<const S: usize, const C: usize> =
    JointWindows<JointShortPrefix, S, C>;
type JointSideWordPrefixPossible<const S: usize, const C: usize> =
    JointWindows<JointSideWordPrefix, S, C>;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct JointNode<P> {
    st: usize,
    scan: usize,
    left: usize,
    right: usize,
    prefix: P,
}

type JointShortNode = JointNode<JointShortPrefix>;
type JointSidePrefixNode = JointNode<JointSidePrefix>;
type JointSideWordPrefixNode = JointNode<JointSideWordPrefix>;

/// Exact radius-2 same-cell crossing relation.  For one ordinary local
/// window `(left, scan, right)`, bit `l2 * C + r2` records a same-witness
/// checkpoint `l2 left [scan] right r2` reachable from the blank tape.
///
/// The domain is enabled only for C <= 8, where all C^2 second-neighbor
/// pairs fit in one u64.  Larger alphabets conservatively disable the extra
/// refinement and retain the existing radius-1 crossing relation.
struct Radius2Possible<const S: usize, const C: usize> {
    enabled: bool,
    pairs: Vec<u64>,
}

impl<const S: usize, const C: usize> Radius2Possible<S, C> {
    const fn disabled() -> Self {
        Self {
            enabled: false,
            pairs: Vec::new(),
        }
    }

    fn from_pairs(pairs: Vec<u64>) -> Self {
        debug_assert!(C <= 8);
        debug_assert_eq!(pairs.len(), S * C * C * C);
        Self {
            enabled: true,
            pairs,
        }
    }

    fn pair_mask(
        &self,
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
    ) -> u64 {
        if !self.enabled {
            return u64::MAX;
        }
        self.pairs[bkw_window_index::<C>(st, scan, left, right)]
    }

    #[expect(clippy::disallowed_names)]
    const fn required_pair_mask(
        left2: Option<usize>,
        right2: Option<usize>,
    ) -> u64 {
        if C > 8 {
            return u64::MAX;
        }

        match (left2, right2) {
            (Some(left2), Some(right2)) => {
                1_u64 << (left2 * C + right2)
            },
            (Some(left2), None) => {
                let row = (1_u64 << C) - 1;
                row << (left2 * C)
            },
            (None, Some(right2)) => {
                let mut mask = 0_u64;
                let mut left2 = 0_usize;
                while left2 < C {
                    mask |= 1_u64 << (left2 * C + right2);
                    left2 += 1;
                }
                mask
            },
            (None, None) => u64::MAX,
        }
    }

    fn compatible(
        &self,
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
        left2: Option<usize>,
        right2: Option<usize>,
    ) -> bool {
        if !self.enabled {
            return true;
        }

        self.pair_mask(st, scan, left, right)
            & Self::required_pair_mask(left2, right2)
            != 0
    }

    fn joint_short_compatible(
        &self,
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
        prefix: JointShortPrefix,
    ) -> bool {
        self.compatible(
            st,
            scan,
            left,
            right,
            prefix.left.cell(0).map(usize::from),
            prefix.right.cell(0).map(usize::from),
        )
    }

    fn radius1_projection(&self) -> [[[u64; C]; C]; S] {
        let mut possible = [[[0_u64; C]; C]; S];
        if !self.enabled {
            return possible;
        }

        for st in 0..S {
            for scan in 0..C {
                for left in 0..C {
                    for right in 0..C {
                        if self.pair_mask(st, scan, left, right) != 0 {
                            possible[st][scan][left] |= 1_u64 << right;
                        }
                    }
                }
            }
        }
        possible
    }
}

// Joint version of the run-prefix domain.  Unlike `SidePrefixPossible`, the
// left and right prefixes below always come from the same forward execution.
// This preserves correlations such as a remote left anchor being required
// while the right side has a particular shape.
const JOINT_SIDE_PREFIX_MAX_ALTS_PER_WINDOW: usize = 64;
// DirtyUnknown can emit five count classes, each with blank/dirty residuals.
const SIDE_PREFIX_MAX_PREPEND_ALTS: usize = 10;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[expect(variant_size_differences)]
enum JointSidePrefix {
    Specific {
        left: SidePrefix,
        right: SidePrefix,
        // Bit `lp | (rp << 1)` records one possible pair of whole-side
        // nonblank parities for this same run-shape alternative.
        parity_mask: u8,
        // Per-side union of colors occurring in the forgotten remainder
        // beyond the retained ordered run horizon. These masks are metadata:
        // they do not participate in shape identity and merge by OR.
        far_colors: [u64; 2],
    },
    // Conservative shape top used after a per-window antichain overflow or
    // propagated from one. Unlike the old top, it still retains the possible
    // left/right whole-side parity pairs. Far-color information is discarded
    // because an unknown shape can move the retained/far boundary arbitrarily.
    Unknown {
        parity_mask: u8,
    },
}

impl JointSidePrefix {
    const fn blank(track_parity: bool) -> Self {
        Self::Specific {
            left: SidePrefix::blank(),
            right: SidePrefix::blank(),
            parity_mask: if track_parity { 1 } else { 0b1111 },
            // The infinite forgotten remainder is blank on both sides.
            far_colors: [1; 2],
        }
    }

    const fn parity_mask(self) -> u8 {
        match self {
            Self::Specific { parity_mask, .. }
            | Self::Unknown { parity_mask } => parity_mask,
        }
    }

    fn merge_same_shape(self, other: Self) -> Self {
        debug_assert!(self.same_shape(other));
        let parity_mask = self.parity_mask() | other.parity_mask();
        match (self, other) {
            (
                Self::Specific {
                    left,
                    right,
                    far_colors: a,
                    ..
                },
                Self::Specific { far_colors: b, .. },
            ) => Self::Specific {
                left,
                right,
                parity_mask,
                far_colors: [a[0] | b[0], a[1] | b[1]],
            },
            (Self::Unknown { .. }, Self::Unknown { .. }) => {
                Self::Unknown { parity_mask }
            },
            _ => unreachable!(),
        }
    }

    fn widen_far_colors(self) -> Self {
        match self {
            Self::Specific {
                left,
                right,
                parity_mask,
                mut far_colors,
            } => {
                // The first pressure fallback forgets the exact fourth-run
                // color. Move that color into the merged forgotten-tail mask
                // before replacing its ordered descriptor with DirtyUnknown.
                if let Some(color) = left.fourth_run_color() {
                    far_colors[LEFT_SIDE] |=
                        side_prefix_color_bit(color);
                }
                if let Some(color) = right.fourth_run_color() {
                    far_colors[RIGHT_SIDE] |=
                        side_prefix_color_bit(color);
                }
                Self::Specific {
                    left: left.widen_far_color(),
                    right: right.widen_far_color(),
                    parity_mask,
                    far_colors,
                }
            },
            Self::Unknown { .. } => self,
        }
    }

    const fn widen_spill_counts(self) -> Self {
        match self {
            Self::Specific {
                left,
                right,
                parity_mask,
                far_colors,
            } => Self::Specific {
                left: left.widen_spill_count(),
                right: right.widen_spill_count(),
                parity_mask,
                far_colors,
            },
            Self::Unknown { .. } => self,
        }
    }

    fn same_shape(self, other: Self) -> bool {
        match (self, other) {
            (Self::Unknown { .. }, Self::Unknown { .. }) => true,
            (
                Self::Specific {
                    left: a_l,
                    right: a_r,
                    ..
                },
                Self::Specific {
                    left: b_l,
                    right: b_r,
                    ..
                },
            ) => a_l == b_l && a_r == b_r,
            _ => false,
        }
    }

    fn subsumes(self, other: Self) -> bool {
        if self.parity_mask() & other.parity_mask()
            != other.parity_mask()
        {
            return false;
        }

        match (self, other) {
            (Self::Unknown { .. }, _) => true,
            (_, Self::Unknown { .. }) => false,
            (
                Self::Specific {
                    left: a_l,
                    right: a_r,
                    far_colors: a_far,
                    ..
                },
                Self::Specific {
                    left: b_l,
                    right: b_r,
                    far_colors: b_far,
                    ..
                },
            ) => {
                // When a bare DirtyUnknown absorbs a specific shape,
                // its far mask must cover even the retained colors of
                // that shape. They need not occur in b_far.
                let covers =
                    |side: usize,
                     broad: SidePrefix,
                     narrow: SidePrefix| {
                        if !broad.subsumes(narrow) {
                            return false;
                        }
                        let mut needed = b_far[side];
                        if broad != narrow {
                            for run in
                                &narrow.runs[..usize::from(narrow.len)]
                            {
                                needed |=
                                    side_prefix_color_bit(run.color);
                            }
                            if let SidePrefixSpill::Run {
                                color, ..
                            } = narrow.spill
                            {
                                needed |= side_prefix_color_bit(color);
                            }
                            if let Some(color) =
                                narrow.fourth_run_color()
                            {
                                needed |= side_prefix_color_bit(color);
                            }
                        }
                        needed & !a_far[side] == 0
                    };
                covers(LEFT_SIDE, a_l, b_l)
                    && covers(RIGHT_SIDE, a_r, b_r)
            },
        }
    }
}

/// Insert one alternative into a joint run-prefix antichain. Same-shape
/// parity/far-color merging, existing-subsumes-new, and
/// new-subsumes-existing are handled in one mutable walk. If metadata merging
/// enlarges the incoming alternative, restart so it can remove entries visited
/// before the merge.
fn insert_joint_side_prefix_alt(
    alts: &mut Vec<JointSidePrefix>,
    mut prefix: JointSidePrefix,
) -> Option<JointSidePrefix> {
    let mut index = 0_usize;
    while index < alts.len() {
        let old = alts[index];
        if old.subsumes(prefix) {
            return None;
        }

        if old.same_shape(prefix) {
            prefix = old.merge_same_shape(prefix);
            alts.swap_remove(index);
            index = 0;
            continue;
        }

        if prefix.subsumes(old) {
            alts.swap_remove(index);
        } else {
            index += 1;
        }
    }

    alts.push(prefix);
    Some(prefix)
}

/// Apply a pressure widening and rebuild the antichain in its existing Vec.
/// The front of the same allocation is used as the compacted output, avoiding
/// a fresh allocation/copy every time a hot joint window crosses a pressure
/// threshold.
fn widen_joint_side_prefix_alts_in_place(
    alts: &mut Vec<JointSidePrefix>,
    widen: fn(JointSidePrefix) -> JointSidePrefix,
) {
    for prefix in alts.iter_mut() {
        *prefix = widen(*prefix);
    }

    let source_len = alts.len();
    let mut out_len = 0_usize;
    let mut read = 0_usize;
    while read < source_len {
        let mut prefix = alts[read];
        let mut index = 0_usize;
        let mut keep = true;

        while index < out_len {
            let old = alts[index];
            if old.subsumes(prefix) {
                keep = false;
                break;
            }

            if old.same_shape(prefix) {
                prefix = old.merge_same_shape(prefix);
                out_len -= 1;
                alts[index] = alts[out_len];
                index = 0;
                continue;
            }

            if prefix.subsumes(old) {
                out_len -= 1;
                alts[index] = alts[out_len];
            } else {
                index += 1;
            }
        }

        if keep {
            alts[out_len] = prefix;
            out_len += 1;
        }
        read += 1;
    }
    alts.truncate(out_len);
}

/// Advance a set of whole-side nonblank parity pairs through one exact local
/// transition.  Each concrete pair is transformed only by XOR with one fixed
/// two-bit delta, so permute the four mask bits directly instead of walking
/// the set bits on every forward edge.
fn advance_joint_side_parity(
    mask: u8,
    shift: Shift,
    print: usize,
    left: usize,
    right: usize,
) -> u8 {
    let delta = if shift {
        u8::from(print != 0) | (u8::from(right != 0) << 1)
    } else {
        u8::from(left != 0) | (u8::from(print != 0) << 1)
    };

    match delta {
        0 => mask,
        1 => ((mask & 0b0101) << 1) | ((mask & 0b1010) >> 1),
        2 => ((mask & 0b0011) << 2) | ((mask & 0b1100) >> 2),
        3 => {
            ((mask & 0b0001) << 3)
                | ((mask & 0b0010) << 1)
                | ((mask & 0b0100) >> 1)
                | ((mask & 0b1000) >> 3)
        },
        _ => unreachable!(),
    }
}

struct JointSidePrefixPossible<const S: usize, const C: usize> {
    windows: Vec<Vec<JointSidePrefix>>,
    // Once a bucket itself crosses the antichain cap, keep it permanently as
    // one shape-unknown alternative.  Its parity mask can still grow later.
    overflowed: Vec<bool>,
    // First pressure fallback: forget only the fourth-run color, recovering
    // the previous exact blank-vs-dirty far-tail abstraction.
    far_color_widened: Vec<bool>,
    // Second fallback: widen the third-run count back to the old 1/2+ lattice.
    spill_widened: Vec<bool>,
    // Blank-target frontiers start with two finite known-blank ends.  Their
    // run requirements already expose the parity facts that matter in this
    // domain, so avoid paying for same-witness parity propagation there.
    track_parity: bool,
}

impl<const S: usize, const C: usize> JointSidePrefixPossible<S, C> {
    fn new(track_parity: bool) -> Self {
        let len = S * C * C * C;
        Self {
            windows: (0..len).map(|_| Vec::new()).collect(),
            overflowed: vec![false; len],
            far_color_widened: vec![false; len],
            spill_widened: vec![false; len],
            track_parity,
        }
    }

    fn window(
        &self,
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
    ) -> &[JointSidePrefix] {
        &self.windows[bkw_window_index::<C>(st, scan, left, right)]
    }
}

// Joint version of the richer ordered cell/word-prefix domain. Unlike the
// independent `SidePrefixPossible::word_windows`, each left/right pair below
// comes from one forward execution. This prevents the backward prover from
// combining a left periodic/literal prefix from one run with an incompatible
// right prefix from another run.
const JOINT_SIDE_WORD_MAX_ALTS_PER_WINDOW: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum JointSideWordPrefix {
    Specific {
        left: SideWordPrefix,
        right: SideWordPrefix,
    },
    // Conservative top used only when the paired antichain overflows.
    Unknown,
}

impl JointSideWordPrefix {
    const fn blank() -> Self {
        Self::Specific {
            left: SideWordPrefix::blank(),
            right: SideWordPrefix::blank(),
        }
    }

    fn subsumes(self, other: Self) -> bool {
        match (self, other) {
            (Self::Unknown, _) => true,
            (_, Self::Unknown) => false,
            (
                Self::Specific {
                    left: a_l,
                    right: a_r,
                },
                Self::Specific {
                    left: b_l,
                    right: b_r,
                },
            ) => a_l.subsumes(b_l) && a_r.subsumes(b_r),
        }
    }
}

/// Bit `p` of `possible[state]` is set when the transition graph admits a
/// run from the blank initial configuration to `state` with
/// `p == (# nonblank tape cells mod 2)`.
///
/// This deliberately forgets the tape contents and therefore computes an
/// over-approximation. A missing bit is nevertheless a sound invariant and
/// can be used to prune backward configurations whose complete finite tape has
/// the wrong parity.
struct NonblankParity<const S: usize> {
    possible: [u8; S],
}

/// Joint whole-side status carried by the forward abstraction.
///
/// Bit 0 of a concrete `flags` value means the whole left side is blank and
/// bit 1 means the whole right side is blank. A clear bit means that side is
/// definitely dirty (contains at least one nonblank), not merely unknown.
const LEFT_BLANK_FLAG: u8 = 1;
const RIGHT_BLANK_FLAG: u8 = 2;
const BOTH_BLANK_FLAGS: u8 = LEFT_BLANK_FLAG | RIGHT_BLANK_FLAG;

/// Same-run blank/dirty possibilities, both aggregated by `(state, scan)` and
/// conditioned on an exact reachable local window `(left, scan, right)`.
///
/// Each stored byte is a set of the four concrete side-status combinations:
/// bit `1 << flags` is set when that exact status pair is possible.
struct JointBlankPossible<const S: usize, const C: usize> {
    any: [[u8; C]; S],
    windows: Vec<u8>,
}

impl<const S: usize, const C: usize> JointBlankPossible<S, C> {
    fn new() -> Self {
        Self {
            any: [[0; C]; S],
            windows: vec![0; S * C * C * C],
        }
    }

    fn window_mask(
        &self,
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
    ) -> u8 {
        self.windows[bkw_window_index::<C>(st, scan, left, right)]
    }
}

/// Forward over-approximations used whenever a backward configuration proves
/// something about a whole side.
///
/// The excursion-derived halfblank tables remain the strongest checks for an
/// exactly blank single side. `joint` additionally retains all four same-run
/// blank/dirty combinations and correlates them with the exact local window.
struct BlankSidePossible<const S: usize, const C: usize> {
    // For a left-blank checkpoint `0+ [scan] near`, bit `near` is set in
    // `left_half[state][scan]`.  `right_half` is symmetric for
    // `near [scan] 0+`.  Retaining the exact inward-neighbor color keeps the
    // clean-excursion proof correlated with the local window instead of
    // collapsing it to a state/scan boolean.
    left_half: [[u64; C]; S],
    right_half: [[u64; C]; S],
    joint: JointBlankPossible<S, C>,
}

/// Independent per-color capped tail-count possibilities, conditioned on the
/// exact local window. For each nonblank color `k`, the left and right tails
/// (strictly beyond the immediate neighbors) are each summarized as:
///
/// - 0: no `k`,
/// - 1: exactly one `k`,
/// - 2: at least two `k`.
///
/// A concrete status is `left_count + 3 * right_count`, so each stored `u16`
/// is a set of the nine possible `(left_count, right_count)` combinations.
/// This strictly refines the old single-color presence abstraction while
/// retaining the same exact-window conditioning.
type ColorTailCountPossible<const S: usize, const C: usize> =
    TailMasks<S, C, false>;

/// Same-run pairwise tail-presence possibilities, conditioned on the exact
/// local window. For each unordered nonblank color pair `(a, b)`, a concrete
/// status has four bits:
///
/// - bit 0: `a` occurs in the left tail,
/// - bit 1: `a` occurs in the right tail,
/// - bit 2: `b` occurs in the left tail,
/// - bit 3: `b` occurs in the right tail.
///
/// Each stored `u16` is a set of those 16 concrete statuses. This retains the
/// correlation between two colors that the independent per-color abstraction
/// deliberately joins away.
type PairTailPresencePossible<const S: usize, const C: usize> =
    TailMasks<S, C, true>;

struct TailMasks<const S: usize, const C: usize, const PAIRS: bool> {
    exact: Vec<u16>,
    by_left: Vec<u16>,
    by_right: Vec<u16>,
    any: Vec<u16>,
}

impl<const S: usize, const C: usize, const PAIRS: bool>
    TailMasks<S, C, PAIRS>
{
    const ITEMS: usize = if PAIRS {
        C.saturating_sub(1) * C.saturating_sub(2) / 2
    } else {
        C
    };

    const fn exact_index(
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
        item: usize,
    ) -> usize {
        bkw_window_index::<C>(st, scan, left, right) * Self::ITEMS
            + item
    }

    const fn side_index(
        st: usize,
        scan: usize,
        neighbor: usize,
        item: usize,
    ) -> usize {
        (((st * C) + scan) * C + neighbor) * Self::ITEMS + item
    }

    const fn any_index(st: usize, scan: usize, item: usize) -> usize {
        ((st * C) + scan) * Self::ITEMS + item
    }

    fn new() -> Self {
        Self {
            exact: vec![0; S * C * C * C * Self::ITEMS],
            by_left: vec![0; S * C * C * Self::ITEMS],
            by_right: vec![0; S * C * C * Self::ITEMS],
            any: vec![0; S * C * Self::ITEMS],
        }
    }

    fn insert(
        &mut self,
        st: usize,
        scan: usize,
        left: usize,
        right: usize,
        item: usize,
        status: u8,
    ) -> bool {
        let bit = 1_u16 << status;
        let exact = &mut self.exact
            [Self::exact_index(st, scan, left, right, item)];
        if *exact & bit != 0 {
            return false;
        }
        *exact |= bit;
        self.by_left[Self::side_index(st, scan, left, item)] |= bit;
        self.by_right[Self::side_index(st, scan, right, item)] |= bit;
        self.any[Self::any_index(st, scan, item)] |= bit;
        true
    }

    fn mask(
        &self,
        st: usize,
        scan: usize,
        left: Option<usize>,
        right: Option<usize>,
        item: usize,
    ) -> u16 {
        match (left, right) {
            (Some(left), Some(right)) => {
                self.exact
                    [Self::exact_index(st, scan, left, right, item)]
            },
            (Some(left), None) => {
                self.by_left[Self::side_index(st, scan, left, item)]
            },
            (None, Some(right)) => {
                self.by_right[Self::side_index(st, scan, right, item)]
            },
            (None, None) => self.any[Self::any_index(st, scan, item)],
        }
    }
}

impl<const S: usize, const C: usize> TailMasks<S, C, true> {
    /// Dense index for `1 <= a < b < C`, in lexicographic pair order.
    const fn pair_index(a: usize, b: usize) -> usize {
        debug_assert!(0 < a && a < b && b < C);
        let before = (a - 1) * (2 * C - a - 2) / 2;
        before + (b - a - 1)
    }
}

// A push publishes a possible tail. A pop asks for every tail under
// the same key. Either can arrive first. Emit in insertion order so
// each search keeps its existing worklist order and budget accounting.
struct Extensions<T, N> {
    tails: Vec<T>,
    waiting: Vec<N>,
}

impl<T, N> Default for Extensions<T, N> {
    fn default() -> Self {
        Self {
            tails: Vec::new(),
            waiting: Vec::new(),
        }
    }
}

impl<T: Copy + PartialEq, N: Copy> Extensions<T, N> {
    fn publish<S: Copy>(
        &mut self,
        tail: T,
        side: S,
        mut emit: impl FnMut(N, S, T) -> Option<()>,
    ) -> Option<()> {
        if !self.tails.contains(&tail) {
            self.tails.push(tail);
            for &node in &self.waiting {
                emit(node, side, tail)?;
            }
        }
        Some(())
    }

    fn request<S: Copy>(
        &mut self,
        node: N,
        side: S,
        mut emit: impl FnMut(N, S, T) -> Option<()>,
    ) -> Option<()> {
        for &tail in &self.tails {
            emit(node, side, tail)?;
        }
        self.waiting.push(node);
        Some(())
    }
}

// Both words are stored nearest cell first. A tail fact says that on one
// side a four-cell overlap may be followed by a particular fifth color.
type FiveCells = [Color; 5];
type FiveCellNode = PhaseNode<FiveCells>;
type WindowExtensions = Extensions<Color, FiveCellNode>;

// The common two- and three-color machines have only 16 or 81
// overlaps per side. Use the printed alphabet (plus blank), so padding
// a program to a larger Prog<S, C> does not select a slower path.
enum WindowOverlapTable {
    Dense {
        radix: usize,
        rows: Vec<WindowExtensions>,
    },
    Sparse(Dict<(usize, [Color; 4]), WindowExtensions>),
}

#[expect(clippy::disallowed_names)]
impl WindowOverlapTable {
    fn new<const S: usize, const C: usize>(
        instrs: &BkwInstrs<S, C>,
    ) -> Self {
        let radix = 1 + instrs
            .writers
            .iter()
            .rposition(|writers| !writers.is_empty())
            .unwrap_or(0);
        if radix > 4 {
            return Self::Sparse(Dict::new());
        }
        let rows = (0..2 * radix.pow(4))
            .map(|_| WindowExtensions::default())
            .collect();
        Self::Dense { radix, rows }
    }

    fn row(
        &mut self,
        side: usize,
        overlap: [Color; 4],
    ) -> &mut WindowExtensions {
        match self {
            Self::Dense { radix, rows } => {
                let index =
                    overlap.into_iter().fold(side, |index, color| {
                        index * *radix + usize::from(color)
                    });
                &mut rows[index]
            },
            Self::Sparse(rows) => {
                rows.entry((side, overlap)).or_default()
            },
        }
    }
}

const WINDOW_SORT_THRESHOLD: usize = 32;

struct FiveCellWindows {
    by_slot: Dict<(usize, usize), Vec<[FiveCells; 2]>>,
}

impl FiveCellWindows {
    fn from_blank<const S: usize, const C: usize>(
        instrs: &BkwInstrs<S, C>,
        node_limit: usize,
        mut edge_budget: usize,
        allowed: impl Fn(&FiveCellNode) -> bool,
    ) -> Option<Self> {
        if node_limit == 0 {
            return None;
        }
        let initial = FiveCellNode {
            state: 0,
            scan: 0,
            sides: [[0; 5]; 2],
        };
        let mut extensions = WindowOverlapTable::new(instrs);
        for side in 0..2 {
            extensions.row(side, [0; 4]).tails.push(0);
        }

        let mut seen = Set::new();
        seen.insert(initial);
        let mut pending = vec![initial];
        while let Some(node) = pending.pop() {
            let Some((print, right, state)) =
                instrs.get(node.state, node.scan)
            else {
                continue;
            };
            let pull = usize::from(right);
            let push = 1 - pull;
            let mut emit =
                |mut next: FiveCellNode, side: usize, color| {
                    edge_budget = edge_budget.checked_sub(1)?;
                    next.sides[side][4] = color;
                    if seen.insert(next) {
                        if seen.len() > node_limit {
                            return None;
                        }
                        pending.push(next);
                    }
                    Some(())
                };

            let [prefix @ .., hidden] = node.sides[push];
            let [scan, overlap @ ..] = node.sides[pull];
            let mut next = FiveCellNode {
                state,
                scan: usize::from(scan),
                sides: node.sides,
            };
            next.sides[push][1..].copy_from_slice(&prefix);
            next.sides[push][0] = Color::try_from(print).ok()?;
            next.sides[pull][..4].copy_from_slice(&overlap);
            // Both inner neighbors on each side are known before choosing
            // the fifth cell. Every concrete source has a concrete successor,
            // so a forbidden inner window also rules out its push fact.
            if !allowed(&next) {
                continue;
            }

            // Pushing hides the fifth old cell. Publish it under the
            // preceding four old cells and replay any earlier matching pops.
            extensions
                .row(push, prefix)
                .publish(hidden, push, &mut emit)?;
            extensions.row(pull, overlap).request(next, pull, emit)?;
        }

        // Only a completed closure can be used to reject a configuration.
        let mut by_slot = Dict::<_, Vec<_>>::new();
        for node in seen {
            by_slot
                .entry((node.state, node.scan))
                .or_default()
                .push(node.sides);
        }
        for windows in by_slot.values_mut() {
            if windows.len() >= WINDOW_SORT_THRESHOLD {
                windows.sort_unstable();
            }
        }
        Some(Self { by_slot })
    }

    // Restrict the first variable run on each side. A known prefix of
    // length five covers every longer continuation with that prefix.
    // Only a completed table may rule out a length.
    fn refine(&self, state: State, tape: &mut Tape) -> bool {
        if !self.allows(state, tape) {
            return false;
        }
        for left in [true, false] {
            let span = if left { &tape.lspan } else { &tape.rspan };
            // The horizon counts cells available to the variable run.
            // Only exact runs before it consume part of that budget.
            let mut remaining = 5_usize;
            let mut target = None;
            for (index, block) in
                span.span.blocks.iter().enumerate().rev()
            {
                let minimum = usize::from(block.count.minimum());
                if minimum >= remaining {
                    break;
                }
                if block.count.is_indef() {
                    target = Some((index, block.color, block.count));
                    break;
                }
                remaining -= minimum;
            }
            let Some((index, color, domain)) = target else {
                continue;
            };
            let mut length = domain.minimum();
            let mut first = None;
            let mut several = false;
            loop {
                let beyond = usize::from(length) >= remaining;
                let side = if left {
                    &mut tape.lspan
                } else {
                    &mut tape.rspan
                };
                side.span.blocks[index] = Block::exact(color, length);
                if self.allows(state, tape) {
                    several |= first.is_some() || beyond;
                    first.get_or_insert(length);
                }
                if beyond || several {
                    break;
                }
                // The window boundary stops this loop at length five.
                length += 1;
            }
            let Some(low) = first else {
                return false;
            };
            let count = if several {
                BlockCount::at_least(low)
            } else {
                BlockCount::exact(low)
            };
            let side = if left {
                &mut tape.lspan
            } else {
                &mut tape.rspan
            };
            side.span.blocks[index] = Block { color, count };
            if count != domain {
                #[cfg(debug_assertions)]
                println!("window-tighten | {state} | {tape}");
            }
        }
        true
    }

    fn allows(&self, state: State, tape: &Tape) -> bool {
        let slot = (usize::from(state), usize::from(tape.scan));
        self.allows_prefixes(
            slot,
            tape.lspan.known_prefix::<5>(),
            tape.rspan.known_prefix::<5>(),
        )
    }

    fn allows_prefixes(
        &self,
        slot: (usize, usize),
        (left, nl): (FiveCells, usize),
        (right, nr): (FiveCells, usize),
    ) -> bool {
        let Some(windows) = self.by_slot.get(&slot) else {
            return false;
        };
        if windows.len() >= WINDOW_SORT_THRESHOLD && nl != 0 {
            // Unknown suffixes are zero in known_prefix. This is the
            // smallest joint word that could match the requested prefixes.
            let lower =
                [left, if nl == left.len() { right } else { [0; 5] }];
            let start = windows.partition_point(|word| word < &lower);
            let mut candidates = windows[start..]
                .iter()
                .take_while(|sides| sides[0][..nl] == left[..nl]);
            return candidates
                .any(|sides| sides[1][..nr] == right[..nr]);
        }
        windows.iter().any(|sides| {
            sides[0][..nl] == left[..nl]
                && sides[1][..nr] == right[..nr]
        })
    }
}

// A frame names the set of possible stacks below one crossing. Preserve
// the original joint frame IDs before projection merges their summaries.
struct CrossingPaths {
    slots: Dict<(usize, usize), Vec<[u16; 2]>>,
    frames: [Vec<(u16, Vec<u16>)>; 2],
}

// Read a backward stack from far to near. Each subset contains all
// forward frames that could start the stack constructed so far.
struct FrameSets<'a> {
    frames: &'a [(u16, Vec<u16>)],
    sets: Vec<Vec<u64>>,
    ids: Dict<Vec<u64>, u16>,
    transitions: Dict<(u16, Color), u16>,
}

impl<'a> FrameSets<'a> {
    fn new(frames: &'a [(u16, Vec<u16>)]) -> Self {
        let mut any = vec![0_u64; frames.len().div_ceil(64)];
        let mut blank = any.clone();
        for (i, (half, _)) in frames.iter().enumerate() {
            any[i / 64] |= 1_u64 << (i % 64);
            if *half == 0 {
                blank[i / 64] |= 1_u64 << (i % 64);
            }
        }
        let mut ids = Dict::new();
        ids.insert(any.clone(), 0);
        ids.insert(blank.clone(), 1);
        Self {
            frames,
            sets: vec![any, blank],
            ids,
            transitions: Dict::new(),
        }
    }

    fn intern(&mut self, bits: Vec<u64>) -> Option<u16> {
        if let Some(&id) = self.ids.get(&bits) {
            return Some(id);
        }
        if self.sets.len() >= 0x1002 {
            return None;
        }
        let id = u16::try_from(self.sets.len()).ok()?;
        self.ids.insert(bits.clone(), id);
        self.sets.push(bits);
        Some(id)
    }

    // Match BKW's whole run language, from the far end toward the head.
    // An indefinite run includes every finite extension of the minimum.
    fn match_span(
        &mut self,
        span: &Span,
        fuel: &mut usize,
    ) -> Option<u16> {
        let mut set = u16::from(span.end == TapeEnd::Blanks);
        for block in span.span.iter().rev() {
            for _ in 0..block.count.minimum() {
                *fuel = fuel.checked_sub(1)?;
                let next = self.prepend(set, block.color)?;
                if next == set {
                    break;
                }
                set = next;
            }
            if block.count.is_indef() {
                loop {
                    *fuel = fuel.checked_sub(1)?;
                    let next = self.prepend(set, block.color)?;
                    if next == set {
                        break;
                    }
                    let mut union = self.sets[usize::from(set)].clone();
                    for (bits, extra) in union
                        .iter_mut()
                        .zip(&self.sets[usize::from(next)])
                    {
                        *bits |= *extra;
                    }
                    let joined = self.intern(union)?;
                    if joined == set {
                        break;
                    }
                    set = joined;
                }
            }
        }
        Some(set)
    }

    fn accepts(&self, set: u16, frame: u16) -> bool {
        let i = usize::from(frame);
        self.sets[usize::from(set)][i / 64] & (1_u64 << (i % 64)) != 0
    }

    fn prepend(&mut self, set: u16, color: Color) -> Option<u16> {
        if let Some(&id) = self.transitions.get(&(set, color)) {
            return Some(id);
        }
        // Resource exhaustion aborts the proof, never an individual path.
        if self.transitions.len() >= 0x0800 {
            return None;
        }
        let mut bits = vec![0_u64; self.frames.len().div_ceil(64)];
        for (i, (half, tails)) in self.frames.iter().enumerate() {
            if *half & 15 == u16::from(color)
                && tails.iter().any(|&tail| self.accepts(set, tail))
            {
                bits[i / 64] |= 1_u64 << (i % 64);
            }
        }
        let id = self.intern(bits)?;
        self.transitions.insert((set, color), id);
        Some(id)
    }
}

struct CrossingProduct<'a> {
    paths: &'a CrossingPaths,
    sides: [FrameSets<'a>; 2],
}

impl<'a> CrossingProduct<'a> {
    fn new(paths: &'a CrossingPaths) -> Self {
        Self {
            paths,
            sides: [0, 1].map(|i| FrameSets::new(&paths.frames[i])),
        }
    }

    fn allows(&self, node: RegularNode) -> bool {
        self.matches(
            (node.state, node.scan),
            node.sides.map(|side| side.frames),
        )
    }

    fn matches(&self, slot: (usize, usize), sets: [u16; 2]) -> bool {
        self.paths.slots.get(&slot).is_some_and(|pairs| {
            pairs.iter().any(|&[left, right]| {
                self.sides[0].accepts(sets[0], left)
                    && self.sides[1].accepts(sets[1], right)
            })
        })
    }

    fn allows_config(
        &mut self,
        cfg: &Config,
        fuel: &mut usize,
    ) -> Option<bool> {
        let slot = (usize::from(cfg.state), usize::from(cfg.tape.scan));
        let left = self.sides[0].match_span(&cfg.tape.lspan, fuel)?;
        let right = self.sides[1].match_span(&cfg.tape.rspan, fuel)?;
        Some(self.matches(slot, [left, right]))
    }
}

// Backward NFA. A state names a set of stacks by its first five
// symbols and whether a nonzero is guaranteed beyond those symbols.
// Short prefixes end in a wildcard. The empty wildcard pops any color.
// Edges point from a pushed stack to its possible one-cell residuals.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct RegularHalf {
    frames: u16,
    cells: FiveCells,
    len: u8,
    ink: bool,
}

impl RegularHalf {
    const ANY: Self = Self {
        frames: 0,
        cells: [0; 5],
        len: 0,
        ink: false,
    };
    const ZERO: Self = Self {
        frames: 0,
        cells: [0; 5],
        len: 5,
        ink: false,
    };

    #[expect(clippy::many_single_char_names)]
    fn push(
        self,
        color: Color,
        side: usize,
        product: &mut Option<CrossingProduct<'_>>,
    ) -> Option<Self> {
        let [a, b, c, d, e] = self.cells;
        Some(Self {
            frames: match product {
                Some(index) => {
                    index.sides[side].prepend(self.frames, color)?
                },
                None => 0,
            },
            cells: [color, a, b, c, d],
            len: (self.len + 1).min(5),
            ink: self.ink || e != 0,
        })
    }

    fn can_be_blank(self) -> bool {
        !self.ink && self.cells == [0; 5]
    }

    // Before a pop is resolved, only the remaining visible cells and
    // any guaranteed remote ink are known. Never pad a wildcard with zeros.
    const fn after_pop(self) -> Self {
        let [_, b, c, d, e] = self.cells;
        Self {
            frames: 0, // Wildcard until replay restores the actual tail.
            cells: [b, c, d, e, 0],
            len: self.len.saturating_sub(1),
            ink: self.ink,
        }
    }

    // Crossing halves store nearest-first nibbles and one remote-ink bit.
    // A clear ink flag in the NFA allows either kind of continuation.
    fn crossing_requirement(self, depth: usize) -> Option<(u16, u16)> {
        let cells = &self.cells[..usize::from(self.len)];
        let known = cells.len().min(depth);
        let mut mask = (1_u16 << (4 * known)) - 1;
        let mut value = 0_u16;
        for &color in cells[..known].iter().rev() {
            if color >= 16 {
                return None;
            }
            value = (value << 4) | u16::from(color);
        }
        if self.ink || cells[known..].iter().any(|&color| color != 0) {
            let dirty = 1_u16 << (4 * depth);
            mask |= dirty;
            value |= dirty;
        }
        Some((mask, value))
    }

    fn prefix(self) -> (FiveCells, usize) {
        (self.cells, usize::from(self.len))
    }
}

type RegularNode = PhaseNode<RegularHalf>;

type RegularGraph =
    Dict<(usize, RegularHalf), Extensions<RegularHalf, RegularNode>>;

fn regular_seed(
    graph: &mut RegularGraph,
    product: &mut Option<CrossingProduct<'_>>,
    side: usize,
    span: &Span,
    budget: &mut usize,
) -> Option<Vec<RegularHalf>> {
    let mut head = RegularHalf::ANY;
    if span.end == TapeEnd::Blanks {
        head = RegularHalf::ZERO;
        head.frames = u16::from(product.is_some());
        let edges = graph.entry((side, head)).or_default();
        if edges.tails.is_empty() {
            edges.tails.push(head);
        }
    }
    let mut heads = vec![head];
    let mut next = Vec::new();
    for block in span.span.iter().rev() {
        #[expect(clippy::iter_with_drain)]
        for mut tail in heads.drain(..) {
            let mut remaining = block.count.minimum();
            loop {
                *budget = budget.checked_sub(1)?;
                let pushed = tail.push(block.color, side, product)?;
                let edges = graph.entry((side, pushed)).or_default();
                if !edges.tails.contains(&tail) {
                    edges.tails.push(tail);
                }
                remaining = remaining.saturating_sub(1);
                // Once the push is a self-loop, all longer repetitions
                // have this same head. The loop itself must be published.
                if (remaining == 0 || pushed == tail)
                    && !next.contains(&pushed)
                {
                    next.push(pushed);
                }
                if pushed == tail
                    || (remaining == 0 && !block.count.is_indef())
                {
                    break;
                }
                tail = pushed;
            }
        }
        core::mem::swap(&mut heads, &mut next);
    }
    Some(heads)
}

// Only an exhausted worklist certifies exclusion. In particular, a new
// edge must wake up OLD pop requests even if their source was seen.
// Whole nodes retain the pairing of left and right stack languages.
fn regular_closure<const S: usize, const C: usize>(
    instrs: &BkwInstrs<S, C>,
    prepared: &BkwPrepared<S, C>,
    windows: Option<&FiveCellWindows>,
) -> Option<usize> {
    let crossings = prepared
        .crossing_contexts
        .as_ref()
        .or(prepared.regular_crossings.as_ref());
    regular_pass(instrs, &prepared.configs, windows, crossings, None)
        .or_else(|| {
            // If preparation exhausted every small table, try one
            // writer graph using the final refined window relation.
            let fallback;
            let table = if let Some(table) = crossings {
                table
            } else {
                fallback = CrossingContexts::build::<
                    { CrossingContexts::WRITER_ONLY },
                    false,
                    S,
                    C,
                >(
                    instrs,
                    1,
                    &prepared.win_possible,
                    0x0800,
                    0x2000,
                )?
                .0;
                &fallback
            };
            let paths = table.paths.as_deref()?;
            regular_pass(
                instrs,
                &prepared.configs,
                windows,
                Some(table),
                Some(CrossingProduct::new(paths)),
            )
        })
}

#[expect(clippy::similar_names)]
fn regular_pass<const S: usize, const C: usize>(
    instrs: &BkwInstrs<S, C>,
    targets: &Configs,
    windows: Option<&FiveCellWindows>,
    crossings: Option<&CrossingContexts>,
    mut product: Option<CrossingProduct<'_>>,
) -> Option<usize> {
    let mut graph = RegularGraph::new();
    let mut pending = Vec::new();
    let mut seen = Set::new();
    let mut seed_budget: usize = 0x2000;
    for config in targets {
        let mut seed = |side, span: &Span| {
            regular_seed(
                &mut graph,
                &mut product,
                side,
                span,
                &mut seed_budget,
            )
        };
        let left = seed(0, &config.tape.lspan)?;
        let right = seed(1, &config.tape.rspan)?;
        for &l in &left {
            for &r in &right {
                if pending.len() >= 0x2000 {
                    return None;
                }
                pending.push(RegularNode {
                    state: usize::from(config.state),
                    scan: usize::from(config.tape.scan),
                    sides: [l, r],
                });
            }
        }
    }
    let mut budget: usize = 0x0001_0000;
    let mut incoming: [Vec<(usize, BkwWriter)>; S] =
        core::array::from_fn(|_| Vec::new());
    for (print, writers) in instrs.writers.iter().enumerate() {
        for &writer in writers {
            incoming[writer.next_state].push((print, writer));
        }
    }
    while let Some(node) = pending.pop() {
        if !seen.insert(node) {
            continue;
        }
        if seen.len() > 0x2000 {
            return None;
        }
        let [left, right] = node.sides;
        if node.state == 0
            && node.scan == 0
            && left.can_be_blank()
            && right.can_be_blank()
            // Frame zero is the actual infinite blank seed on each side.
            && product.as_ref().is_none_or(|index| {
                index.sides[0].accepts(left.frames, 0)
                    && index.sides[1].accepts(right.frames, 0)
            })
        {
            return None;
        }
        if windows.is_some_and(|table| {
            !table.allows_prefixes(
                (node.state, node.scan),
                left.prefix(),
                right.prefix(),
            )
        }) {
            continue;
        }
        if crossings.is_some_and(|table| !table.allows_regular(node))
            || product.as_ref().is_some_and(|index| !index.allows(node))
        {
            continue;
        }
        for &(print, writer) in &incoming[node.state] {
            budget = budget.checked_sub(1)?;
            let pull = usize::from(!writer.shift);
            let push = 1 - pull;
            let top = node.sides[pull];
            if top.len != 0 && usize::from(top.cells[0]) != print {
                continue;
            }
            let old = node.sides[push];
            let new = old.push(
                Color::try_from(node.scan).ok()?,
                push,
                &mut product,
            )?;
            let mut request = RegularNode {
                state: writer.state,
                scan: writer.scan,
                sides: node.sides,
            };
            request.sides[push] = new;
            // Check the predecessor before publishing a shared edge.
            // A future pop can only specialize this partial predecessor.
            // The exact residual is checked again when its node is visited.
            if let Some(table) = crossings {
                request.sides[pull] = top.after_pop();
                if !table.allows_regular(request)
                    || product
                        .as_ref()
                        .is_some_and(|index| !index.allows(request))
                {
                    continue;
                }
            }
            let mut emit =
                |mut child: RegularNode, side: usize, tail| {
                    budget = budget.checked_sub(1)?;
                    child.sides[side] = tail;
                    pending.push(child);
                    Some(())
                };
            graph
                .entry((push, new))
                .or_default()
                .publish(old, push, &mut emit)?;
            if top == RegularHalf::ANY {
                pending.push(request);
                continue;
            }
            graph
                .entry((pull, top))
                .or_default()
                .request(request, pull, emit)?;
        }
    }
    Some(seen.len())
}

// The center block executes exactly until the head leaves it. All five
// blocks are in physical left-to-right order.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct BlockWindow<const W: usize, const D: usize> {
    state: usize,
    head: usize,
    blocks: [[Color; W]; 5],
    outside: [[bool; D]; 2],
}

type BlockExtensions<const W: usize, const D: usize> =
    Extensions<([Color; W], [bool; D]), BlockWindow<W, D>>;

struct BlockTarget {
    blank_sides: [bool; 2],
    left: (FiveCells, usize),
    right: (FiveCells, usize),
}

impl BlockTarget {
    fn from_tape(tape: &Tape) -> Self {
        Self {
            blank_sides: Self::blank_sides(tape),
            left: tape.lspan.known_prefix::<5>(),
            right: tape.rspan.known_prefix::<5>(),
        }
    }

    // Keep the constraints available at every cell of a crossing block.
    // Ignoring a longer known prefix only enlarges the target.
    fn matches_neighbors(
        &self,
        blank: [bool; 2],
        neighbors: [usize; 2],
    ) -> bool {
        (!self.blank_sides[0] || blank[0])
            && (!self.blank_sides[1] || blank[1])
            && (self.left.1 == 0
                || usize::from(self.left.0[0]) == neighbors[0])
            && (self.right.1 == 0
                || usize::from(self.right.0[0]) == neighbors[1])
    }

    fn blank_sides(tape: &Tape) -> [bool; 2] {
        [&tape.lspan, &tape.rspan]
            .map(|span| span.end == TapeEnd::Blanks && span.blank())
    }

    fn matches<
        const W: usize,
        const D: usize,
        const TAGGED: bool,
        const WRITER_PAIR: bool,
    >(
        &self,
        node: &BlockWindow<W, D>,
        radix: usize,
    ) -> bool {
        let cell = |index: usize| {
            window_color::<TAGGED, WRITER_PAIR>(
                node.blocks[index / W][index % W],
                radix,
            )
        };
        if self.blank_sides == [true; 2] {
            return !node.outside.iter().flatten().any(|&dirty| dirty)
                && (0..5 * W).all(|i| i == node.head || cell(i) == 0);
        }
        // The exterior belongs to the corresponding half-line. For a
        // one-sided target the opposite half-line may contain any colors.
        if (TAGGED || D != 0)
            && self.blank_sides[0]
            && (node.outside[0].contains(&true)
                || (0..node.head).any(|i| cell(i) != 0))
        {
            return false;
        }
        if (TAGGED || D != 0)
            && self.blank_sides[1]
            && (node.outside[1].contains(&true)
                || (node.head + 1..5 * W).any(|i| cell(i) != 0))
        {
            return false;
        }
        let (left, nl) = &self.left;
        let (right, nr) = &self.right;
        let nl = (*nl).min(node.head);
        let nr = (*nr).min(5 * W - node.head - 1);
        left[..nl]
            .iter()
            .enumerate()
            .all(|(i, &color)| cell(node.head - 1 - i) == color)
            && right[..nr]
                .iter()
                .enumerate()
                .all(|(i, &color)| cell(node.head + 1 + i) == color)
    }
}

// Zero encodes an untouched blank. Existing tagged modes use a low color
// nibble. Writer-pair mode uses the actual alphabet radix to fit both writers
// in the same Color-sized token.
fn window_color<const TAGGED: bool, const WRITER_PAIR: bool>(
    token: Color,
    radix: usize,
) -> Color {
    if WRITER_PAIR {
        if token == 0 {
            0
        } else {
            Color::try_from((usize::from(token) - 1) % radix)
                .expect("decoded color fits Color")
        }
    } else if TAGGED {
        token & 15
    } else {
        token
    }
}

// Keep a finite suffix of writer states in base writer_radix. The modulus
// retains the previous depth-1 writers before prepending the newest writer.
// Untouched cells use zero. Their missing predecessor is represented by writer
// zero, a conservative collision; a pair never serves as an unvisited flag.
fn writer_history_token(
    token: Color,
    print: usize,
    writer: usize,
    radix: usize,
    writer_radix: usize,
    history_modulus: usize,
) -> Option<Color> {
    let previous = if token == 0 {
        0
    } else {
        ((usize::from(token) - 1) / radix) % history_modulus
    };
    Color::try_from(
        1 + print + radix * (writer + writer_radix * previous),
    )
    .ok()
}

// Preparation only removes targets after the first probe. A microstep that
// missed the earlier target set therefore misses the final subset as well.
// D is zero for local windows and one for the blank-aware retry.
struct BlockWindowSearch<
    const W: usize,
    const D: usize = 0,
    const TAGGED: bool = false,
    const FIRST_WRITER: bool = false,
    const WRITER_PAIR: bool = false,
> {
    seen: Set<BlockWindow<W, D>>,
    pending: Vec<BlockWindow<W, D>>,
    extensions:
        Dict<(bool, [Color; W], [bool; D]), BlockExtensions<W, D>>,
    microsteps: usize,
    edges: usize,
    writer_history: u32,
    // Optional two-state far-tail DFA: (reset colors, toggle colors).
    // State zero includes every blank tail; state one excludes blankness.
    tail_automaton: Option<(u64, u64)>,
}

impl<
    const W: usize,
    const D: usize,
    const TAGGED: bool,
    const FIRST_WRITER: bool,
    const WRITER_PAIR: bool,
> BlockWindowSearch<W, D, TAGGED, FIRST_WRITER, WRITER_PAIR>
{
    fn new(offset: usize) -> Self {
        assert!(offset < W);
        assert!(!FIRST_WRITER || TAGGED);
        assert!(!WRITER_PAIR || (TAGGED && !FIRST_WRITER));
        let initial = BlockWindow {
            state: 0,
            head: 2 * W + offset,
            blocks: [[0; W]; 5],
            outside: [[false; D]; 2],
        };
        let mut seen = Set::new();
        seen.insert(initial);
        let mut extensions: Dict<_, BlockExtensions<W, D>> =
            Dict::new();
        for side in [false, true] {
            extensions
                .entry((side, [0; W], [false; D]))
                .or_default()
                .tails
                .push(([0; W], [false; D]));
        }
        Self {
            seen,
            pending: vec![initial],
            extensions,
            microsteps: 0,
            edges: 0,
            writer_history: 2,
            tail_automaton: None,
        }
    }

    // Stop a short probe only at a resumable instruction boundary. A
    // matched target is also left pending: preparation can later remove it.
    fn refutes<const S: usize, const C: usize>(
        &mut self,
        instrs: &BkwInstrs<S, C>,
        configs: &[Config],
        short_probe: bool,
        node_limit: usize,
    ) -> bool {
        if self.edges > 0x1000
            || self.seen.len() > node_limit
            || self.microsteps > 0x1000
        {
            return false;
        }
        // Use actual printed colors and actual writer indices, not padded
        // Prog dimensions. The encoding is identical for an embedded program.
        let radix = if WRITER_PAIR {
            1 + instrs
                .writers
                .iter()
                .rposition(|writers| !writers.is_empty())
                .unwrap_or(0)
        } else {
            16
        };
        #[expect(clippy::disallowed_names)]
        let writer_radix = if WRITER_PAIR {
            1 + instrs
                .instrs
                .iter()
                .rposition(|row| row.iter().any(Option::is_some))
                .unwrap_or(0)
        } else {
            1
        };
        let history_modulus = if WRITER_PAIR {
            debug_assert!(self.writer_history >= 2);
            let Some(modulus) =
                writer_radix.checked_pow(self.writer_history - 1)
            else {
                self.microsteps = 0x1001;
                return false;
            };
            modulus
        } else {
            1
        };
        let mut targets: Dict<(usize, usize), Vec<BlockTarget>> =
            Dict::new();
        let mut has_defined_target = false;
        for config in configs {
            let tape = &config.tape;
            let state = usize::from(config.state);
            let scan = usize::from(tape.scan);
            has_defined_target |= instrs.get(state, scan).is_some();
            targets
                .entry((state, scan))
                .or_default()
                .push(BlockTarget::from_tape(tape));
        }

        let (seen, pending, edges) =
            (&mut self.seen, &mut self.pending, &mut self.edges);
        'worklist: while let Some(mut node) = pending.pop() {
            let right = loop {
                if short_probe
                    && (seen.len() > 64
                        || self.microsteps >= 160
                        || *edges >= 256)
                {
                    pending.push(node);
                    return false;
                }
                let index = node.head - 2 * W;
                let scan =
                    usize::from(window_color::<TAGGED, WRITER_PAIR>(
                        node.blocks[2][index],
                        radix,
                    ));
                let instr = instrs.get(node.state, scan);
                if (has_defined_target || instr.is_none())
                    && targets.get(&(node.state, scan)).is_some_and(
                        |slot| {
                            slot.iter().any(|target| {
                                target.matches::<W, D, TAGGED, WRITER_PAIR>(&node, radix)
                            })
                        },
                    )
                {
                    pending.push(node);
                    return false;
                }
                let Some((print, right, state)) = instr else {
                    continue 'worklist;
                };
                self.microsteps += 1;
                if self.microsteps > 0x1000 {
                    return false;
                }
                node.blocks[2][index] = if WRITER_PAIR {
                    let Some(token) = writer_history_token(
                        node.blocks[2][index],
                        print,
                        node.state,
                        radix,
                        writer_radix,
                        history_modulus,
                    ) else {
                        self.microsteps = 0x1001;
                        return false;
                    };
                    token
                } else if TAGGED {
                    // Decline this optional certificate if a reachable write
                    // exceeds the encoding. Padded, unused slots cost nothing.
                    if print >= 16 {
                        self.microsteps = 0x1001;
                        return false;
                    }
                    let tag = if FIRST_WRITER {
                        let original =
                            usize::from(node.blocks[2][index]) >> 4;
                        if original == 0 {
                            node.state + 1
                        } else {
                            original
                        }
                    } else {
                        scan + 1
                    };
                    let Ok(token) = Color::try_from((tag << 4) | print)
                    else {
                        self.microsteps = 0x1001;
                        return false;
                    };
                    token
                } else {
                    Color::try_from(print)
                        .expect("instruction color fits Color")
                };
                node.state = state;
                node.head =
                    if right { node.head + 1 } else { node.head - 1 };
                if !(2 * W..3 * W).contains(&node.head) {
                    break right;
                }
            };

            // Save the outgoing block under its neighbor. Restore a block
            // with the opposite overlap when moving the window.
            let (anchor, hidden, needed) = if right {
                (node.blocks[1], node.blocks[0], node.blocks[4])
            } else {
                (node.blocks[3], node.blocks[4], node.blocks[0])
            };
            // On a push, the hidden block joins the old exterior. On a
            // pop, only extensions with the current exterior status apply.
            // The saved old status restores the exterior beyond that block.
            let push = usize::from(!right);
            let pull = usize::from(right);
            let beyond_hidden = node.outside[push];
            if D != 0 {
                let outside = if let Some((reset, toggle)) =
                    self.tail_automaton
                {
                    let mut state = beyond_hidden.contains(&true);
                    // The automaton reads from infinity toward the head.
                    // Left blocks use storage order; right blocks reverse it.
                    for i in 0..W {
                        let token =
                            hidden[if right { i } else { W - 1 - i }];
                        let color = window_color::<TAGGED, WRITER_PAIR>(
                            token, radix,
                        );
                        let bit = 1_u64 << color;
                        if reset & bit != 0 {
                            state = false;
                        } else if toggle & bit != 0 {
                            state = !state;
                        }
                    }
                    state
                } else {
                    beyond_hidden.contains(&true)
                        || hidden.iter().any(|&c| {
                            window_color::<TAGGED, WRITER_PAIR>(
                                c, radix,
                            ) != 0
                        })
                };
                node.outside[push] = [outside; D];
            }
            let pushed_status = node.outside[push];
            let pulled_status = node.outside[pull];
            if right {
                node.blocks.copy_within(1.., 0);
                node.head = 2 * W;
            } else {
                node.blocks.copy_within(..4, 1);
                node.head = 3 * W - 1;
            }

            let mut emit = |mut next: BlockWindow<W, D>,
                            side: bool,
                            (tail, outside): (
                [Color; W],
                [bool; D],
            )| {
                *edges += 1;
                if *edges > 0x1000 {
                    return None;
                }
                next.outside[usize::from(side)] = outside;
                next.blocks[if side { 4 } else { 0 }] = tail;
                if seen.insert(next) {
                    if seen.len() > node_limit {
                        return None;
                    }
                    pending.push(next);
                }
                Some(())
            };

            let hidden = (hidden, beyond_hidden);
            let pushed = self
                .extensions
                .entry((!right, anchor, pushed_status))
                .or_default();
            if pushed.publish(hidden, !right, &mut emit).is_none() {
                return false;
            }
            let pulled = self
                .extensions
                .entry((right, needed, pulled_status))
                .or_default();
            if pulled.request(node, right, emit).is_none() {
                return false;
            }
        }
        true
    }
}

fn cant_reach<const s: usize, const c: usize, T: Ord, F>(
    prog: &Prog<s, c>,
    steps: Steps,
    mut slots: Set<(State, T)>,
    entrypoints: Option<Entrypoints>,
    get_configs: F,
    use_exact_seen: bool,
    instrs: Option<&BkwInstrs<s, c>>,
    window_seed: Option<BkwWindowSeed<s, c>>,
) -> BackwardResult
where
    F: Fn(&Set<(State, T)>) -> Configs,
{
    if slots.is_empty() {
        return Refuted(0);
    }

    let entrypoints =
        entrypoints.unwrap_or_else(|| prog.get_entrypoints());

    slots.retain(|(state, _)| entrypoints.contains_key(state));

    if slots.is_empty() {
        return Refuted(0);
    }

    // Prepare forward facts once and reuse them for every fallback.
    let local_instrs = OnceCell::new();
    let instrs = instrs.unwrap_or_else(|| {
        local_instrs.get_or_init(|| BkwInstrs::new(prog))
    });
    let Some(mut prepared) =
        prepare_bkw(instrs, &slots, &get_configs, window_seed)
    else {
        return Refuted(0);
    };
    let first = cant_reach_once::<s, c>(
        &prepared,
        steps,
        &entrypoints,
        instrs,
        use_exact_seen,
    );

    if !matches!(first, StepLimit | DepthLimit | CountLimit) {
        return RunCrossings::finish(first, instrs, &prepared);
    }
    // Resume the preparation probe with the surviving targets and full budget.
    if prepared.pair_search.refutes(
        instrs,
        &prepared.configs,
        false,
        512,
    ) {
        return Refuted(0);
    }

    // An overflow leaves the ordinary pass inconclusive. Try the same
    // finite closure from the original targets, without a second BKW run.
    if matches!(first, CountLimit)
        && let Some(size) = prepared.regular_result.get_or_init(|| {
            let windows = prepared
                .wide_windows
                .get()
                .and_then(Option::as_ref)
                .or_else(|| {
                    prepared
                        .run_windows
                        .get_or_init(|| {
                            build_windows(&prepared, instrs, true)
                        })
                        .as_ref()
                });
            regular_closure(instrs, &prepared, windows)
        })
    {
        if cfg!(debug_assertions) {
            println!("regular-closure | overflow | {size} nodes");
        }
        return Refuted(0);
    }

    // A translated block boundary keeps different reversals exact. Widen
    // the block only when both pair alignments have failed to certify.
    if BlockWindowSearch::<2>::new(1).refutes(
        instrs,
        &prepared.configs,
        false,
        512,
    ) {
        return Refuted(0);
    }
    // A blank half-tape is part of spinout targets too. Preserve the distant
    // blank/nonblank bit in the existing width-four pass whenever a target
    // constrains either side. This replaces the untracked pass without adding another search.
    let has_blank_side = prepared
        .configs
        .iter()
        .any(|cfg| BlockTarget::blank_sides(&cfg.tape).contains(&true));
    let wide_refuted = if has_blank_side {
        BlockWindowSearch::<4, 1>::new(0).refutes(
            instrs,
            &prepared.configs,
            false,
            768,
        )
    } else {
        BlockWindowSearch::<4>::new(0).refutes(
            instrs,
            &prepared.configs,
            false,
            768,
        )
    };
    if wide_refuted {
        return Refuted(0);
    }
    // Erase targets have a blank exterior on both sides. Keep the remote
    // nonblank information only for searches that can use it.
    if prepared
        .configs
        .iter()
        .all(|cfg| BlockTarget::blank_sides(&cfg.tape) == [true; 2])
        && BlockWindowSearch::<2, 1>::new(0).refutes(
            instrs,
            &prepared.configs,
            false,
            512,
        )
    {
        return Refuted(0);
    }

    // Preserve the cheaper certificates first. A matching overlap must now
    // agree on both the current colors and the reads that preceded the writes.
    let configs = &prepared.configs;
    if BlockWindowSearch::<2, 1, true>::new(0)
        .refutes(instrs, configs, false, 0x0400)
        || BlockWindowSearch::<3, 1, true>::new(0)
            .refutes(instrs, configs, false, 0x0400)
    {
        return Refuted(0);
    }
    if has_blank_side
        && BlockWindowSearch::<8, 1, true>::new(0)
            .refutes(instrs, configs, false, 512)
    {
        return Refuted(0);
    }
    // The first writer is an immutable cell annotation. Matching it across
    // an overlap prevents joining regions produced by different origins.
    if BlockWindowSearch::<1, 1, true, true>::new(0)
        .refutes(instrs, configs, false, 512)
        || BlockWindowSearch::<2, 1, true, true>::new(0)
            .refutes(instrs, configs, false, 0x0400)
    {
        return Refuted(0);
    }
    if has_blank_side
        && BlockWindowSearch::<3, 1, true, true>::new(0)
            .refutes(instrs, configs, false, 0x0400)
    {
        return Refuted(0);
    }
    if (has_blank_side && tail_automata_refute(instrs, configs))
        || two_writer_history_refutes(instrs, configs)
        || deeper_writer_history_refutes(instrs, configs)
    {
        return Refuted(0);
    }
    RunCrossings::finish(first, instrs, &prepared)
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
enum CrossingWrite {
    #[default]
    Unmarked,
    ChangedColor,
    ByState(State),
    BoundaryHistory(u8),
    AdjacentHistories(u8, u8),
}

impl CrossingWrite {
    const fn history(self) -> u8 {
        match self {
            Self::BoundaryHistory(bits) => bits,
            _ => 0,
        }
    }
}

// A push records the writing slot and the opposite half as it was at the
// call site. Those annotations stay with this frame until it is popped.
// Shallow variants also carry per-color residues for the remote tail.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct CrossingFrame {
    half: u16,
    opposite: u16,
    writer: Option<Slot>,
    incoming_write: CrossingWrite,
}

impl CrossingFrame {
    const BLANK: Self = Self {
        half: 0,
        opposite: 0,
        writer: None,
        incoming_write: CrossingWrite::Unmarked,
    };
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct CrossingNode<Entry = Slot> {
    slot: Entry,
    sides: [u16; 2],
}

#[derive(Default)]
struct FrameExtensions<Half = u16, Entry = Slot> {
    half: Half,
    write: CrossingWrite,
    links: Extensions<u16, CrossingNode<Entry>>,
}

impl<H: Default, E: Default> FrameExtensions<H, E> {
    fn blank() -> Self {
        let mut frame = Self::default();
        frame.links.tails.push(0);
        frame
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
struct CountedHalf {
    runs: u64,
    // Folded track occupancy or the linear crossing history.
    marks: u8,
    // Exact at 0 and 1; 2 includes every larger count.
    count: u8,
}

#[derive(Clone, Copy)]
enum BlockHistory {
    None,
    Entry,
    InkBalance,
}

struct BalanceCandidates {
    parity: Vec<[usize; 2]>,
    paired: Option<[usize; 2]>,
}

struct RunCrossings {
    targets: Dict<(usize, usize), Vec<BlockTarget>>,
    cell_bits: usize,
}

// A sweep runs from one newly visited cell to the next. Induct on
// complete cycles of sweeps, allowing both the tape and the number
// of visits to individual cells to grow.
//
// A visit determines the write and outgoing crossing. Inside a cell,
// consecutive visits agree on the stored color and the next arrival
// is from the side just exited. Inserting a word into a valid history
// with unchanged endpoints inserts a loop in these local constraints.
// Consequently the word can be repeated any number of times.
//
// Project each history onto either edge, emitting the arrival and/or
// departure on that edge. Projection preserves a single insertion.
// Adjacent projections agree at parameters 0 and 1, hence always,
// by the insertion identity in SegmentFamily. Inside a nonconstant
// strip the first three columns give the two agreeing neighbor pairs.
// At its growing end, a whole group of copies is one insertion.
//
// The matching histories describe an actual execution. Follow each
// crossing to the next visit in the neighboring cell. Edge order and
// the local constraints force that visit. No visits can remain after
// exit, since the last departure of the nearest unfinished cell would
// point toward the exit across an already exhausted edge.
#[derive(Clone, Default, PartialEq, Eq)]
struct VisitColumn {
    start: usize,
    end: usize,
    visits: Vec<usize>,
}

impl VisitColumn {
    // A column is indexed by the number of blocks on either side
    // within a growing strip. The sample at cycle k contains i+j=k.
    // A fixed column uses i=k, j=0. Run lengths of aligned visit
    // words must be base + i*left + j*right with nonnegative slopes.
    // Every growing word already occurs in the base. Seeing it twice
    // verifies the join between copies, so it is a local loop.
    //
    // Why finitely many samples suffice for matching crossing lists:
    // encode a word as the polynomial sum of token[t]*X^t, using
    // nonzero tokens. For r variable powers in one parameter k the
    // polynomial is a sum of at most r+1 terms A(X)*(X^d)^k over
    // rational functions. The d's are cumulative length slopes, by
    // the geometric sum formula. Equal lengths at k=0,1 give common
    // initial and final slopes. Thus two words with at most r powers
    // agree identically if they agree at 2r successive k (invert the
    // Vandermonde matrix for distinct d). Constant words are trivial.
    //
    // Projecting onto either boundary preserves the power bound.
    // With two growing runs per column we need a 4 by 4 grid, applying
    // the argument along each axis. Eight cycles contain that grid
    // even for a seam between copies, where k=i+j+1. Five cycles
    // allow one growing run and a 2 by 2 grid. Across sweeps the tape
    // words have at most three or two growing strips respectively.
    // Even at wraparound we have seven or four paired samples.
    #[expect(clippy::excessive_nesting)]
    fn affine<'a>(
        at: impl Fn(usize, usize) -> &'a Self,
        strip: bool,
        limit: usize,
    ) -> bool {
        let base = at(0, 0);
        let left = at(1, 0);
        let right = if strip { at(0, 1) } else { base };
        let n = base.visits.len();
        let Some(dx) = left.visits.len().checked_sub(n) else {
            return false;
        };
        let Some(dy) = right.visits.len().checked_sub(n) else {
            return false;
        };
        let last = |k| if strip { k } else { 0 };
        for k in 1..limit {
            for j in 0..=last(k) {
                let col = at(k - j, j);
                if col.start != base.start
                    || col.end != base.end
                    || col.visits.len() != n + (k - j) * dx + j * dy
                {
                    return false;
                }
                if dx + dy == 0 && col != base {
                    return false;
                }
            }
        }
        if dx + dy == 0 {
            return true;
        }
        for width in 1..=6.min(n) {
            if !dx.is_multiple_of(width) || !dy.is_multiple_of(width) {
                continue;
            }
            'align: for shift in 0..width.min(n - width + 1) {
                let split = |col: &'a Self| {
                    let (prefix, rest) = col.visits.split_at(shift);
                    let chunks = rest.chunks_exact(width);
                    let end = chunks.remainder();
                    let mut runs: Vec<(&[usize], usize)> = Vec::new();
                    for part in chunks {
                        if let Some((word, count)) = runs.last_mut()
                            && *word == part
                        {
                            *count += 1;
                        } else {
                            runs.push((part, 1));
                        }
                    }
                    (prefix, runs, end)
                };
                let (pre, runs, end) = split(base);
                let mut slopes = vec![[0, 0]; runs.len()];
                for (axis, col) in [left, right].into_iter().enumerate()
                {
                    let (prefix, parts, suffix) = split(col);
                    if prefix != pre
                        || suffix != end
                        || runs.len() != parts.len()
                    {
                        continue 'align;
                    }
                    for (i, (word, count)) in
                        parts.into_iter().enumerate()
                    {
                        if word != runs[i].0 || count < runs[i].1 {
                            continue 'align;
                        }
                        slopes[i][axis] = count - runs[i].1;
                    }
                }
                let powers = if limit == 8 { 2 } else { 1 };
                if slopes.iter().filter(|s| **s != [0, 0]).count()
                    > powers
                {
                    continue;
                }
                for k in 2..limit {
                    for j in 0..=last(k) {
                        let (prefix, parts, suffix) =
                            split(at(k - j, j));
                        if prefix != pre
                            || suffix != end
                            || runs.len() != parts.len()
                        {
                            continue 'align;
                        }
                        for (i, (word, count)) in
                            parts.into_iter().enumerate()
                        {
                            if word != runs[i].0
                                || count
                                    != runs[i].1
                                        + slopes[i][0] * (k - j)
                                        + slopes[i][1] * j
                            {
                                continue 'align;
                            }
                        }
                    }
                }
                return true;
            }
        }
        false
    }

    fn extends(&self, next: &Self) -> bool {
        self.visits.is_empty() == next.visits.is_empty()
            && self.start == next.start
            && self.end == next.end
            && (self.visits == next.visits
                || SegmentFamily::insertion(&self.visits, &next.visits)
                    .is_some())
    }

    // A growing strip starts with two adjacent cells and gains a
    // fixed number per cycle. All cells keep the same input and output
    // colors. Either the visit histories are identical across the strip
    // or cell i has i copies of the same inserted visit word.
    #[expect(clippy::missing_asserts_for_indexing)]
    fn ramp(short: &[Self], long: &[Self], reverse: bool) -> bool {
        if short[0] == short[1] {
            return !reverse
                && short[0].extends(&long[0])
                && long.iter().all(|col| col == &long[0]);
        }
        let at = |i: usize| {
            &long[if reverse { long.len() - 1 - i } else { i }]
        };
        let first = at(0);
        let second = at(1);
        if first != &short[usize::from(reverse)]
            || second != &short[usize::from(!reverse)]
            || first.start != second.start
            || first.end != second.end
            || first.visits.is_empty()
        {
            return false;
        }

        let a = &first.visits;
        let b = &second.visits;
        let Some(pos) = SegmentFamily::insertion(a, b) else {
            return false;
        };
        let delta = b.len() - a.len();
        (2..long.len()).all(|i| {
            let col = at(i);
            let v = &col.visits;
            col.start == first.start
                && col.end == first.end
                && v.len() == a.len() + i * delta
                && v.starts_with(&a[..pos])
                && v.ends_with(&a[pos..])
                && v[pos..pos + i * delta]
                    .chunks_exact(delta)
                    .all(|piece| piece == &b[pos..pos + delta])
        })
    }
}

struct VisitSweep {
    state: usize,
    right: bool,
    cols: Vec<VisitColumn>,
    duration: i32,
    marks: usize,
}

impl VisitSweep {
    // At column i and growth j keep the fewest strips used. A strip
    // of width w is one block at cycle zero, k+1 blocks at cycle k.
    // Keep the head and both endpoints outside every strip.
    fn fits(samples: &[&Self], growth: usize) -> bool {
        let limit = samples.len();
        let len = samples[0].cols.len();
        let max_strips = (limit - 1) / 2;
        let mut reached = vec![[4_usize; 17]; len + 1];
        reached[0][0] = 0;
        for i in 0..len {
            for j in 0..=growth {
                let used = reached[i][j];
                if used > max_strips {
                    continue;
                }
                if VisitColumn::affine(
                    |k, _| &samples[k].cols[i + k * j],
                    false,
                    limit,
                ) {
                    reached[i + 1][j] = used.min(reached[i + 1][j]);
                }
                if i == 0 || used == max_strips {
                    continue;
                }
                for width in 1..=(growth - j).min(len - i - 1) {
                    if reached[i + width][j + width] <= used + 1 {
                        continue;
                    }
                    if (0..width).all(|offset| {
                        VisitColumn::affine(
                            |a, b| {
                                &samples[a + b].cols[i
                                    + (a + b) * j
                                    + b * width
                                    + offset]
                            },
                            true,
                            limit,
                        )
                    }) {
                        reached[i + width][j + width] = used + 1;
                    }
                }
            }
        }
        reached[len][growth] <= max_strips
    }

    fn affine_cycle(
        history: &[Self],
        period: usize,
        limit: usize,
    ) -> bool {
        let offset = history.len() - limit * period;
        let entry = &history[offset - 1];
        let phases = &history[offset..];
        let key = |s: &Self| (s.state, s.right);
        if key(entry) != key(&phases[period - 1])
            || !phases
                .iter()
                .zip(&phases[period..])
                .all(|(a, b)| key(a) == key(b))
        {
            return false;
        }
        if !phases[..period].iter().any(|s| {
            s.right != entry.right
                || s.cols.iter().any(|c| c.visits.len() > 1)
        }) {
            return false;
        }
        // Fast rejection only. Each strip contributes at most a
        // quadratic number of visits and an affine number of marks.
        for index in 0..period {
            let phase = |k: usize| &phases[index + k * period];
            for k in 3..limit {
                if phase(k).duration - phase(k - 3).duration
                    != 3 * (phase(k - 1).duration
                        - phase(k - 2).duration)
                    || phase(k).marks + phase(k - 2).marks
                        != 2 * phase(k - 1).marks
                {
                    return false;
                }
            }
        }
        (0..period).all(|index| {
            let samples: Vec<_> =
                phases[index..].iter().step_by(period).collect();
            Self::fits(&samples, period)
        })
    }

    fn finish<const S: usize, const C: usize>(
        instrs: &BkwInstrs<S, C>,
        result: BackwardResult,
        blank: bool,
    ) -> BackwardResult {
        if matches!(result, StepLimit | CountLimit | DepthLimit)
            && Self::closes(instrs, blank).is_some()
        {
            Refuted(0)
        } else {
            result
        }
    }

    // Bit j at i means the first i cells match i+j cells one cycle
    // later. A strip stays interior so neither endpoint is duplicated.
    fn lifts(&self, next: &Self) -> bool {
        if self.state != next.state || self.right != next.right {
            return false;
        }
        let short = &self.cols;
        let long = &next.cols;
        let growth = long.len() - short.len();
        let mut reached = vec![0; short.len() + 1];
        reached[0] = 1;
        for i in 0..short.len() {
            for j in set_bits(reached[i]) {
                if short[i].extends(&long[i + j]) {
                    reached[i + 1] |= 1 << j;
                }
                if i == 0
                    || i + 2 >= short.len()
                    || short[i].start != short[i + 1].start
                    || short[i].end != short[i + 1].end
                {
                    continue;
                }
                for k in j + 1..=growth {
                    let pair = &short[i..i + 2];
                    let strip = &long[i + j..i + 2 + k];
                    if VisitColumn::ramp(pair, strip, false)
                        || VisitColumn::ramp(pair, strip, true)
                    {
                        reached[i + 2] |= 1 << k;
                    }
                }
            }
        }
        reached[short.len()] & (1 << growth) != 0
    }

    // Each phase has fixed run colors and affine run lengths. Compare
    // the last phase against the next cycle's first phase before adding
    // the same fresh blank at the same end. Three samples check both
    // the constant and the slope of the shifted sequence.
    fn linear(
        a: &[VisitColumn],
        b: &[VisitColumn],
        c: &[VisitColumn],
    ) -> bool {
        let mut first = a.iter().map(|col| col.end).peekable();
        let mut second = b.iter().map(|col| col.end).peekable();
        let mut third = c.iter().map(|col| col.end).peekable();
        while let Some(color) = first.next() {
            if second.next() != Some(color)
                || third.next() != Some(color)
            {
                return false;
            }
            let mut base = 0;
            let mut next = 0;
            let mut last = 0;
            while first.next_if_eq(&color).is_some() {
                base += 1;
            }
            while second.next_if_eq(&color).is_some() {
                next += 1;
            }
            while third.next_if_eq(&color).is_some() {
                last += 1;
            }
            if base + last != 2 * next || base > next {
                return false;
            }
        }
        second.next().is_none() && third.next().is_none()
    }

    fn cycle(history: &[Self], period: usize) -> bool {
        let n = history.len();
        let off = n - 2 * period;
        let first = &history[off - 1];
        let second = &history[off + period - 1];
        let third = &history[n - 1];
        let key = |s: &Self| (s.state, s.right);
        if key(first) != key(second)
            || key(first) != key(third)
            || !Self::linear(&first.cols, &second.cols, &third.cols)
        {
            return false;
        }
        let (before, after) = history[off..].split_at(period);
        // A reversal must recur. Each phase retains its exit direction
        // and no column loses visits. This also excludes spinout.
        before.iter().any(|s| {
            s.right != first.right
                || s.cols.iter().any(|c| c.visits.len() > 1)
        }) && before.iter().zip(after).rev().all(|(a, b)| a.lifts(b))
    }

    // Each crossing carries the ink bit of the side left behind,
    // including the newly written cell. The other side is unchanged
    // until the head returns. At first arrival it is fixed by the
    // initial tape. Tagging both the visits and initial cells keeps
    // these constraints local even across inserted copies.
    fn ink_bits(ink: [usize; 2]) -> usize {
        2 * usize::from(ink[1] != 0) + usize::from(ink[0] != 0)
    }

    fn closes<const S: usize, const C: usize>(
        instrs: &BkwInstrs<S, C>,
        blank: bool,
    ) -> Option<()> {
        let mut cols = vec![VisitColumn::default()];
        let mut state = 0;
        let mut right = true;
        let mut pos = 0;
        let mut first_visit = true;
        let mut history: Vec<Self> = Vec::new();
        let mut ink = [0; 2];
        let mut last = 0;
        for time in 1..=0x10000 {
            let cell = &mut cols[pos];
            let scan = cell.end;
            // Mark the unique initial arrival separately. Other visits
            // record state, read color and direction of arrival.
            let flags = if blank { Self::ink_bits(ink) } else { 0 };
            cell.visits.push(
                flags
                    + 4 * ((state * C + scan) * 3
                        + if first_visit {
                            2
                        } else {
                            usize::from(right)
                        }),
            );
            first_visit = false;
            let (print, shift, target) = instrs.get(state, scan)?;
            if blank && ink == [0, 0] && print == 0 {
                return None;
            }
            ink[usize::from(!shift)] += usize::from(print != 0);
            cell.end = print;
            state = target;
            right = shift;
            pos = if right { pos + 1 } else { pos.wrapping_sub(1) };
            if pos < cols.len() {
                ink[usize::from(right)] -=
                    usize::from(cols[pos].end != 0);
                continue;
            }
            first_visit = true;
            let mut next: Vec<_> = cols
                .iter()
                .map(|c| VisitColumn {
                    start: c.end,
                    end: c.end,
                    visits: vec![],
                })
                .collect();
            history.push(Self {
                state,
                right,
                cols,
                duration: time - last,
                marks: ink[0] + ink[1],
            });
            last = time;
            let n = history.len();
            if n <= 72
                && (1..=((n - 1) / 2).min(16))
                    .any(|p| Self::cycle(&history, p))
            {
                return Some(());
            }
            for limit in [5, 8] {
                if (1..=((n - 1) / limit).min(16))
                    .any(|p| Self::affine_cycle(&history, p, limit))
                {
                    return Some(());
                }
            }
            if n >= 144 {
                return None;
            }
            if right {
                pos = next.len();
                next.push(VisitColumn::default());
            } else {
                pos = 0;
                next.insert(0, VisitColumn::default());
            }
            if blank {
                let mut counts = [0, ink[0] + ink[1]];
                for col in &mut next {
                    let dirty = usize::from(col.start != 0);
                    counts[1] -= dirty;
                    col.start = col.start * 4 + Self::ink_bits(counts);
                    counts[0] += dirty;
                }
            }
            cols = next;
        }
        None
    }
}

// A segment is entered from an endpoint and executed until its first
// exit. On exit the direction records which end was crossed.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Segment {
    state: usize,
    right: bool,
    cells: Vec<usize>,
}

impl Segment {
    fn extend(mut self) -> Self {
        if self.right {
            self.cells.push(0);
        } else {
            self.cells.insert(0, 0);
        }
        self.right = !self.right;
        self
    }

    const fn entry(&self) -> usize {
        if self.right { 0 } else { self.cells.len() - 1 }
    }
}

// The longer word inserts a nonempty word; repeat it k times.
// Moving the insertion across x changes the word u to v with ux = xv,
// so u^k x = x v^k. Any matching insertion gives the same family.
#[derive(Clone, PartialEq, Eq, Hash)]
struct SegmentFamily {
    base: Segment,
    longer: Vec<usize>,
    outside: [bool; 2],
}

impl SegmentFamily {
    fn from_pair(base: &Segment, other: &Segment) -> Option<Self> {
        if (base.state, base.right) != (other.state, other.right) {
            return None;
        }
        Self::insertion(&base.cells, &other.cells)?;
        Some(Self {
            base: base.clone(),
            longer: other.cells.clone(),
            outside: [false; 2],
        })
    }

    fn insertion(a: &[usize], b: &[usize]) -> Option<usize> {
        if b.len() <= a.len() {
            return None;
        }
        let period = b.len() - a.len();
        // The rightmost possible insertion follows the common prefix.
        let i = a
            .iter()
            .zip(b)
            .position(|(x, y)| x != y)
            .unwrap_or(a.len());
        (a[i..] == b[i + period..]).then_some(i)
    }

    fn successor(&self) -> Option<Self> {
        let i = Self::insertion(&self.base.cells, &self.longer)?;
        let period = self.longer.len() - self.base.cells.len();
        let mut longer = self.longer.clone();
        longer.splice(i..i, self.longer[i..i + period].iter().copied());
        Some(Self {
            base: Segment {
                state: self.base.state,
                right: self.base.right,
                cells: self.longer.clone(),
            },
            longer,
            outside: self.outside,
        })
    }

    fn extend(self) -> Self {
        let mut longer = self.longer;
        if self.base.right {
            longer.push(0);
        } else {
            longer.insert(0, 0);
        }
        Self {
            base: self.base.extend(),
            longer,
            outside: self.outside,
        }
    }

    fn outside_of(&self, start: usize, end: usize) -> [bool; 2] {
        [
            self.outside[0]
                || self.base.cells[..start].iter().any(|&c| c != 0),
            self.outside[1]
                || self.base.cells[end..].iter().any(|&c| c != 0),
        ]
    }
}

struct SegmentProof<'a, const S: usize, const C: usize> {
    instrs: &'a BkwInstrs<S, C>,
    search: &'a RunCrossings,
    rules: Vec<(SegmentFamily, SegmentFamily)>,
    fuel: usize,
    max_width: usize,
    blank_tape: bool,
}

impl<const S: usize, const C: usize> SegmentProof<'_, S, C> {
    // For whole-tape blank targets only the disjunction matters.
    // Store that bit in the first slot so equivalent rules share a key.
    fn outside(
        &self,
        tape: &SegmentFamily,
        start: usize,
        end: usize,
    ) -> [bool; 2] {
        let ink = tape.outside_of(start, end);
        if self.blank_tape {
            [ink[0] || ink[1], false]
        } else {
            ink
        }
    }

    // An outside bit guarantees ink. A clear bit makes no promise.
    // Ignoring neighbor tests enlarges the forbidden set.
    fn advance(
        &mut self,
        tape: &mut Segment,
        pos: usize,
        outside: [bool; 2],
    ) -> Option<()> {
        self.fuel = self.fuel.checked_sub(1)?;
        let scan = tape.cells[pos];
        if let Some(goals) =
            self.search.targets.get(&(tape.state, scan))
        {
            let ink = [
                outside[0] || tape.cells[..pos].iter().any(|&c| c != 0),
                outside[1]
                    || tape.cells[pos + 1..].iter().any(|&c| c != 0),
            ];
            if goals.iter().any(|goal| {
                !(goal.blank_sides[0] && ink[0]
                    || goal.blank_sides[1] && ink[1])
            }) {
                return None;
            }
        }
        let (print, right, state) =
            self.instrs.get(tape.state, scan)?;
        tape.cells[pos] = print;
        tape.state = state;
        tape.right = right;
        Some(())
    }

    fn exit(
        &mut self,
        mut tape: Segment,
        outside: [bool; 2],
    ) -> Option<Segment> {
        let mut pos = tape.entry();
        while pos < tape.cells.len() {
            self.advance(&mut tape, pos, outside)?;
            pos = if tape.right {
                pos + 1
            } else {
                pos.wrapping_sub(1)
            };
        }
        Some(tape)
    }

    // Concrete exits propose a rule. Its index is stable for this width
    // and doubles as the bit position in a path's dependency set.
    fn propose(
        &mut self,
        input: SegmentFamily,
    ) -> Option<(usize, SegmentFamily)> {
        if let Some((index, (_, output))) = self
            .rules
            .iter()
            .enumerate()
            .find(|(_, (key, _))| *key == input)
        {
            return Some((index, output.clone()));
        }
        if self.rules.len() >= u64::BITS as usize {
            return None;
        }
        SegmentFamily::insertion(&input.base.cells, &input.longer)?;
        let base = self.exit(input.base.clone(), input.outside)?;
        let other = self.exit(
            Segment {
                cells: input.longer.clone(),
                ..input.base.clone()
            },
            input.outside,
        )?;
        if (base.state, base.right) != (other.state, other.right) {
            return None;
        }
        SegmentFamily::insertion(&base.cells, &other.cells)?;
        let output = SegmentFamily {
            base,
            longer: other.cells,
            outside: input.outside,
        };
        self.rules.push((input, output.clone()));
        Some((self.rules.len() - 1, output))
    }

    // Prove input(k+1) -> output(k+1) using only rules at k. The head
    // positions delimit the repeated word in the two representative words.
    // Return just the lower-parameter rules used by a successful path.
    #[expect(clippy::many_single_char_names)]
    fn verify(&mut self, index: usize) -> Option<u64> {
        let input = self.rules[index].0.successor()?;
        let expected = self.rules[index].1.successor()?;
        let period = input.longer.len() - input.base.cells.len();
        let p = input.base.entry();
        let q = if input.base.right { 0 } else { p + period };
        let mut todo = vec![(input, p, q, 0_u64)];
        let mut seen = Set::new();
        while let Some((tape, p, q, used)) = todo.pop() {
            self.fuel = self.fuel.checked_sub(1)?;
            let n = tape.base.cells.len();
            if p >= n {
                if q >= n + period && tape == expected {
                    return Some(used);
                }
                continue;
            }
            if q >= n + period || !seen.insert((tape.clone(), p, q)) {
                continue;
            }
            // A literal step must leave the insertion wholly on one side.
            let x = &tape.base.cells;
            let y = &tape.longer;
            if x[p] == y[q]
                && ((q == p + period
                    && SegmentFamily::insertion(&x[..p], &y[..q])
                        .is_some())
                    || (q == p
                        && SegmentFamily::insertion(
                            &x[p + 1..],
                            &y[q + 1..],
                        )
                        .is_some()))
            {
                let mut next = tape.clone();
                self.advance(&mut next.base, p, tape.outside)?;
                next.longer[q] = next.base.cells[p];
                let delta =
                    if next.base.right { 1 } else { usize::MAX };
                todo.push((
                    next,
                    p.wrapping_add(delta),
                    q.wrapping_add(delta),
                    used,
                ));
            }
            // Enter a smaller-parameter segment from either end. The
            // unchanged exterior must be identical in both words.
            // Alignment determines the entry edge. The last move
            // can point away from this segment after a reversal.
            let right = p == q;
            if !right && q != p + period {
                continue;
            }
            // Wide searches can exhaust the 64 rule slots on unused
            // decompositions. Try the longest usable
            // subsegment there and keep the literal step as a fallback.
            let greedy = self.max_width > 4;
            let limit = self.max_width.min(n);
            for length in 1..=limit {
                let width =
                    if greedy { limit + 1 - length } else { length };
                let start = if right {
                    p
                } else {
                    (p + 1).wrapping_sub(width)
                };
                if start.saturating_add(width) > n {
                    continue;
                }
                let end = start + width;
                if x[..start] != y[..start]
                    || x[end..] != y[end + period..]
                {
                    continue;
                }
                let Some((id, out)) = self.propose(SegmentFamily {
                    base: Segment {
                        state: tape.base.state,
                        right,
                        cells: x[start..end].to_vec(),
                    },
                    longer: y[start..end + period].to_vec(),
                    outside: self.outside(&tape, start, end),
                }) else {
                    continue;
                };
                let mut next = tape.clone();
                next.base.cells[start..end]
                    .copy_from_slice(&out.base.cells);
                next.longer[start..end + period]
                    .copy_from_slice(&out.longer);
                next.base.state = out.base.state;
                next.base.right = out.base.right;
                let back = start.wrapping_sub(1);
                let (a, b) = if out.base.right {
                    (end, end + period)
                } else {
                    (back, back)
                };
                todo.push((next, a, b, used | (1 << id)));
                if greedy {
                    break;
                }
            }
        }
        None
    }

    // Two consecutive cycles supply the concrete base cases for every
    // phase. Require the final extension to add exactly one more word.
    fn seed(
        &mut self,
        start: &Segment,
        exits: &[Segment],
    ) -> Option<()> {
        let period = exits.len() / 2;
        let (first, second) = exits.split_at(period);
        let later = first.last()?.clone().extend();
        let mut input = SegmentFamily::from_pair(start, &later)?;
        let expected = input.successor()?;
        self.rules.clear();
        for (a, b) in first.iter().zip(second) {
            let output = SegmentFamily::from_pair(a, b)?;
            self.rules.push((input, output.clone()));
            input = output.extend();
        }
        (input == expected).then_some(())
    }

    fn closes(&mut self) -> Option<()> {
        let initial = Segment {
            state: 0,
            right: true,
            cells: vec![0],
        };
        let mut entry = initial.clone();
        let mut exits = Vec::new();
        // Bound the trace, not the alphabet or the shape of the word.
        // Reuse checked exits across periods and subsegment widths.
        while exits.len() < 32 {
            let Some(exit) = self.exit(entry, [false; 2]) else {
                break;
            };
            entry = exit.clone().extend();
            exits.push(exit);
        }
        self.fuel = 0x8000;
        // Try longer periods before spending the budget on later
        // occurrences of the same short candidate.
        for offset in 0..exits.len().saturating_sub(1) {
            let start = if offset == 0 {
                initial.clone()
            } else {
                exits[offset - 1].clone().extend()
            };
            for period in 1..=(exits.len() - offset) / 2 {
                let sample = &exits[offset..offset + 2 * period];
                if self.seed(&start, sample).is_none() {
                    continue;
                }
                // Seed every phase, then check the transitive dependencies
                // of the selected paths. A discarded branch can propose
                // a false rule without invalidating an independent proof.
                // Cycles are safe because each call decreases k.
                for width in [2, 3, 4, 8] {
                    self.max_width = width;
                    self.rules.truncate(period);
                    // The 32-exit sample gives at most 16 seed rules.
                    let mut pending = (1_u64 << period) - 1;
                    let mut checked = 0_u64;
                    while pending != 0 {
                        let index = pending.trailing_zeros() as usize;
                        let Some(used) = self.verify(index) else {
                            break;
                        };
                        checked |= 1 << index;
                        pending = (pending | used) & !checked;
                    }
                    if pending == 0 {
                        return Some(());
                    }
                    if self.fuel == 0 {
                        return None;
                    }
                }
            }
        }
        None
    }
}

// The ordinary candidate code 0 disables counting on that side. Keep
// internal zeros distinct from both that code and all printed colors.
const INTERNAL_ZERO: usize = 8;

// Cells per block, retained runs, count modulus, grid offset, node limit.
type CrossingPlan = (usize, usize, u8, usize, usize);

impl RunCrossings {
    // Each plan starts from blank and must close on every original target.
    // Short run summaries often close before the prefix tables are needed.
    const EARLY_HALT: &[CrossingPlan] = &[
        (1, 2, 1, 0, 0x100),
        (3, 1, 1, 0, 0x400),
        (2, 2, 1, 1, 0x1000),
        (5, 2, 1, 0, 0x400),
    ];
    const UNDEFINED: &[CrossingPlan] = &[
        (2, 1, 1, 1, 0x200),
        (6, 1, 2, 2, 0x200),
        (1, 2, 2, 0, 0x800),
        (4, 1, 1, 1, 0x1000),
        (3, 2, 1, 2, 0x2000),
        (2, 3, 3, 0, 0x1000),
        (1, 3, 2, 0, 0x400),
        (1, 3, 3, 0, 0x800),
        (2, 2, 2, 0, 0x800),
        (6, 3, 2, 0, 0x1000),
        (8, 2, 2, 0, 0x2000),
        // Translate the block grid by one cell. A reversal on
        // the original seam now executes inside an exact block.
        (2, 2, 3, 1, 0x600),
        (2, 4, 3, 1, 0xc00),
        (2, 5, 3, 1, 0x3000),
        // Keep less run history to let more crossings share a frame.
        // The shifted eight-cell grid also moves reversals off seams.
        (1, 1, 3, 0, 0x200),
        (4, 1, 1, 0, 0x400),
        (3, 2, 2, 0, 0x1000),
        (8, 1, 1, 5, 0xc00),
        // Leave the two largest closures until the smaller plans fail.
        (2, 3, 1, 0, 0x4c00),
        (4, 3, 2, 0, 0x4c00),
    ];
    // Try shallow blank proofs before the expensive prefix tables.
    const EARLY_BLANK: &[CrossingPlan] = &[
        (3, 1, 2, 2, 0x200),
        (1, 1, 1, 0, 0x100),
        (1, 2, 1, 0, 0x200),
        (8, 1, 1, 2, 0x200),
    ];
    const BLANK: &[CrossingPlan] =
        &[(4, 3, 2, 0, 0x300), (16, 1, 1, 2, 0x400)];
    const ONE_SIDED: &[CrossingPlan] = &[
        (2, 3, 3, 0, 0x600),
        (3, 3, 2, 1, 0x800),
        (3, 2, 2, 0, 0x1000),
        (4, 3, 2, 0, 0x1000),
        (6, 3, 2, 0, 0x1000),
        (8, 2, 2, 0, 0x800),
        // Try shallow summaries before larger translated blocks.
        (2, 2, 1, 0, 0x100),
        (3, 1, 1, 1, 0x300),
        (2, 2, 1, 1, 0x300),
        (2, 2, 2, 1, 0x500),
        (1, 3, 2, 0, 0x600),
        (3, 1, 2, 1, 0x400),
        (2, 4, 2, 0, 0x4000),
        (4, 4, 2, 1, 0x800),
        (5, 3, 3, 1, 0x2000),
    ];

    fn from_configs<const S: usize, const C: usize>(
        instrs: &BkwInstrs<S, C>,
        configs: &[Config],
    ) -> Option<(Self, usize)> {
        #[expect(clippy::disallowed_names)]
        let colors = instrs
            .writers
            .iter()
            .rposition(|row| !row.is_empty())
            .map_or(1, |last| last + 1);
        if colors > 8 {
            return None;
        }
        let mut targets = Dict::<_, Vec<_>>::new();
        for cfg in configs {
            let slot =
                (usize::from(cfg.state), usize::from(cfg.tape.scan));
            targets
                .entry(slot)
                .or_default()
                .push(BlockTarget::from_tape(&cfg.tape));
        }
        let search = Self {
            targets,
            cell_bits: (colors - 1).bit_width().max(1) as usize,
        };
        Some((search, colors))
    }

    fn early_probe<const S: usize, const C: usize>(
        &self,
        instrs: &BkwInstrs<S, C>,
        halt: bool,
    ) -> bool {
        let plans = if halt {
            Self::EARLY_HALT
        } else {
            Self::EARLY_BLANK
        };
        plans
            .iter()
            .any(|&plan| self.closes(instrs, plan, 0, [0; 2]).is_some())
    }

    fn finish<const S: usize, const C: usize>(
        result: BackwardResult,
        instrs: &BkwInstrs<S, C>,
        prepared: &BkwPrepared<S, C>,
    ) -> BackwardResult {
        if result.is_refuted() {
            return result;
        }
        let Some((search, colors)) =
            Self::from_configs(instrs, &prepared.configs)
        else {
            return result;
        };
        let mut blank_half = false;
        let mut blank_tape = true;
        let mut defined_target = false;
        let mut multi_state_frontier = false;
        for (&slot, goals) in &search.targets {
            let instr = instrs.get(slot.0, slot.1);
            defined_target |= instr.is_some();
            for goal in goals {
                let one_blank = goal.blank_sides.contains(&true);
                blank_half |= one_blank;
                blank_tape &= goal.blank_sides == [true; 2];
                multi_state_frontier |= slot.1 == 0
                    && one_blank
                    && instr.is_some_and(|(_, _, next)| next != slot.0);
            }
        }
        let Some(candidates) = search.candidate_colors(instrs, colors)
        else {
            return result;
        };
        // Split repeated words by entry state or, for one-sided
        // targets, by the balance of blank and nonblank pushes.
        let history: &[(CrossingPlan, BlockHistory)] =
            if !defined_target {
                &[
                    ((2, 1, 1, 0, 0x200), BlockHistory::Entry),
                    ((3, 1, 1, 0, 0x400), BlockHistory::Entry),
                ]
            } else if blank_tape {
                &[((1, 2, 1, 0, 0x800), BlockHistory::Entry)]
            } else if blank_half && !multi_state_frontier {
                &[((1, 1, 1, 0, 0x200), BlockHistory::InkBalance)]
            } else {
                &[]
            };
        for &(plan, mode) in history {
            if search
                .close_blocks(instrs, plan, 0, [0; 2], mode)
                .is_some()
            {
                return Refuted(0);
            }
        }
        for tracked in candidates.parity {
            if search
                .closes(instrs, (1, 1, 2, 0, 0x200), 0, tracked)
                .is_some()
            {
                return Refuted(0);
            }
        }
        if multi_state_frontier
            && search
                .closes(instrs, (1, 3, 2, 0, 0x600), 0, [0; 2])
                .is_some()
        {
            return Refuted(0);
        }
        // Preserve the original parity plans. A coarser run counter
        // lets the balance close even when separate parities fragment it.
        if let Some(tracked) = candidates.paired
            && search
                .closes(instrs, (1, 1, 1, 0, 0x100), 0, tracked)
                .is_some()
        {
            return Refuted(0);
        }
        // Retry only after preparation removed targets.
        if (!defined_target || blank_tape)
            && prepared.configs.len() != prepared.early_probe_count
            && search.early_probe(instrs, !defined_target)
        {
            return Refuted(0);
        }
        // Track the right-hand count of a color or the two-cell
        // word [color, 0] without splitting runs by parity.
        if !defined_target {
            for color in 1..colors {
                for width in 1..=2 {
                    let plan = (width, 1, 1, width - 1, 0x100);
                    if search
                        .closes(instrs, plan, 0, [0, color])
                        .is_some()
                    {
                        return Refuted(0);
                    }
                }
            }
        }
        let plans: &[CrossingPlan] = if !defined_target {
            if search
                .closes(instrs, (4, 1, 1, 2, 0x400), 2, [0; 2])
                .is_some()
            {
                return Refuted(0);
            }
            Self::UNDEFINED
        } else if blank_tape {
            Self::BLANK
        } else if blank_half && !multi_state_frontier {
            Self::ONE_SIDED
        } else if blank_half {
            &[(2, 3, 3, 0, 0x600), (3, 3, 2, 1, 0x800)]
        } else {
            &[(2, 3, 3, 0, 0x100), (4, 3, 2, 0, 0x200)]
        };
        for &plan in plans {
            if search.closes(instrs, plan, 0, [0; 2]).is_some() {
                return Refuted(0);
            }
        }
        // Fold at either seam adjacent to the starting cell. A single
        // frame now restores both fronts, even at unequal growth rates.
        for (left, right) in [(1, 1), (1, 2), (2, 1)] {
            for start in [left - 1, left] {
                let plan = (left + right, 1, 1, start, 0x100);
                if search.closes(instrs, plan, left, [0; 2]).is_some() {
                    return Refuted(0);
                }
            }
        }
        let mut proof = SegmentProof {
            instrs,
            search: &search,
            rules: Vec::new(),
            fuel: 0x2000,
            max_width: 2,
            blank_tape,
        };
        if proof.closes().is_some() {
            return Refuted(0);
        }
        result
    }

    // A concrete match skips this fallback. Otherwise the sample ranks colors;
    // every proof starts again from blank and tracks the exact balance.
    #[expect(clippy::disallowed_names)]
    fn candidate_colors<const S: usize, const C: usize>(
        &self,
        instrs: &BkwInstrs<S, C>,
        colors: usize,
    ) -> Option<BalanceCandidates> {
        const STEPS: usize = 0x180;
        let mut tape = [0_usize; 2 * STEPS + 1];
        let mut head = STEPS;
        let mut state = 0;
        let mut printed = [false; 8];
        let mut counts = [[0_i16; 8]; 2];
        let mut peaks = counts;
        // Length of each half excluding the infinite blank suffix.
        let mut lengths = [0_usize; 2];
        let mut ranges = [[(0_i16, 0_i16); 8]; 8];
        for _ in 0..STEPS {
            if let Some(goals) = self.targets.get(&(state, tape[head]))
            {
                let blank = lengths.map(|len| len == 0);
                let neighbors = [tape[head - 1], tape[head + 1]];
                if goals.iter().any(|goal| {
                    goal.matches_neighbors(blank, neighbors)
                }) {
                    return None;
                }
            }
            let Some((print, right, next)) =
                instrs.get(state, tape[head])
            else {
                break;
            };
            let pull = usize::from(right);
            tape[head] = print;
            head = if right { head + 1 } else { head - 1 };
            let push = 1 - pull;
            if print != 0 || lengths[push] > 0 {
                printed[print] = true;
                lengths[push] += 1;
                counts[push][print] += 1;
                peaks[push][print] =
                    peaks[push][print].max(counts[push][print]);
            }
            if lengths[pull] > 0 {
                lengths[pull] -= 1;
                counts[pull][tape[head]] -= 1;
            }
            state = next;
            for (l, row) in ranges[..colors].iter_mut().enumerate() {
                for (r, (low, high)) in
                    row[..colors].iter_mut().enumerate()
                {
                    let difference = counts[0][l] - counts[1][r];
                    *low = (*low).min(difference);
                    *high = (*high).max(difference);
                }
            }
        }
        // A narrow difference between two varying counts suggests a
        // balance worth checking. The sample never proves a refutation.
        let mut paired = None;
        let mut ranked = Vec::new();
        printed[0] = false;
        for (l, row) in ranges[..colors].iter().enumerate() {
            for (r, &(low, high)) in row[..colors].iter().enumerate() {
                let spread = high - low;
                if spread < peaks[0][l] + peaks[1][r] && spread <= 8 {
                    let pair = [l, r].map(|c| {
                        if c == 0 { INTERNAL_ZERO } else { c }
                    });
                    let score = (spread, pair);
                    if paired.is_none_or(|best| score < best) {
                        paired = Some(score);
                    }
                }
                // Recover the original one-sided ranges: index zero in
                // those plans means an identically zero counter.
                let (low, high) = match (l, r) {
                    (0, 0) => continue,
                    (0, _) => (-peaks[1][r], 0),
                    (_, 0) => (0, peaks[0][l]),
                    _ => (low, high),
                };
                if (printed[l] || printed[r]) && low >= -8 && high <= 8
                {
                    ranked.push((high - low, l == 0 || r == 0, [l, r]));
                }
            }
        }
        ranked.sort_unstable();
        let candidates = ranked
            .into_iter()
            .take(4)
            .map(|(_, _, pair)| pair)
            .collect();
        Some(BalanceCandidates {
            parity: candidates,
            paired: paired.map(|(_, pair)| pair),
        })
    }

    fn closes<const S: usize, const C: usize>(
        &self,
        instrs: &BkwInstrs<S, C>,
        plan: CrossingPlan,
        split: usize,
        tracked: [usize; 2],
    ) -> Option<()> {
        self.close_blocks(
            instrs,
            plan,
            split,
            tracked,
            BlockHistory::None,
        )
    }

    fn close_blocks<const S: usize, const C: usize>(
        &self,
        instrs: &BkwInstrs<S, C>,
        (width, depth, modulus, initial_offset, limit): CrossingPlan,
        split: usize,
        tracked: [usize; 2],
        history: BlockHistory,
    ) -> Option<()> {
        let bits = self.cell_bits;
        let cell_mask = (1_u64 << bits) - 1;
        // A zero split selects the ordinary linear grid. Otherwise
        // each word stores a left and right track in tape order.
        // Only the innermost word joins them across the split.
        let folded = split != 0;
        let word_bits = bits * width + usize::from(folded);
        let run_bits = word_bits + 2;
        // A disabled plan contributes no proof. In particular, never
        // truncate the retained context when the alphabet is large.
        if run_bits * depth >= u64::BITS as usize {
            return None;
        }
        let word_mask = (1_u64 << word_bits) - 1;
        let seam = if folded { 1 << (bits * width) } else { 0 };
        let left_mask = (1 << (bits * split)) - 1;
        let right_mask = word_mask & !(left_mask | seam);
        let runs_mask = (1_u64 << (run_bits * depth)) - 1;
        type Entry = (usize, usize, u64, i8);
        let initial = CrossingNode {
            slot: (0, initial_offset, seam, 0),
            sides: [0; 2],
        };
        let mut seen = Set::new();
        seen.insert(initial);
        let mut pending = vec![initial];
        let mut ids: [Dict<
            (CountedHalf, CountedHalf, (usize, usize, u64)),
            u16,
        >; 2] = core::array::from_fn(|_| Dict::new());
        #[expect(clippy::disallowed_names)]
        let mut rows: [Vec<FrameExtensions<CountedHalf, Entry>>;
            2] =
            core::array::from_fn(|_| vec![FrameExtensions::blank()]);
        let mut children = Vec::new();
        let mut edges = 0;
        let mut steps = 0;
        // A deterministic block that has taken this many steps without an
        // exit must repeat internally. The work limit is separate.
        let local_limit = S.saturating_mul(width).saturating_mul(
            usize::try_from(word_mask + 1).unwrap_or(usize::MAX),
        );
        'work: while let Some(node) = pending.pop() {
            let (mut state, mut offset, mut word, balance) = node.slot;
            let origin = (state, offset, word);
            let halves = [0, 1]
                .map(|j| rows[j][usize::from(node.sides[j])].half);
            let mut local = 0;
            let right = loop {
                if local == local_limit {
                    continue 'work;
                }
                local += 1;
                steps += 1;
                if steps > 32 * limit {
                    return None;
                }
                let pos = offset * bits;
                let scan =
                    usize::try_from((word >> pos) & cell_mask).ok()?;
                if let Some(goals) = self.targets.get(&(state, scan)) {
                    let before = word & ((1 << pos) - 1);
                    let after = (word & !seam) >> (pos + bits);
                    if folded {
                        // Inner words lie entirely toward the seam.
                        // Outer words contribute one track per side.
                        // Ignore neighbor constraints conservatively.
                        let inner = halves[0].marks == 0;
                        let outer = halves[1].marks;
                        let left = before == 0
                            && outer & 1 == 0
                            && (offset < split || inner);
                        let right = after == 0
                            && outer & 2 == 0
                            && (offset >= split || inner);
                        if goals.iter().any(|goal| {
                            (!goal.blank_sides[0] || left)
                                && (!goal.blank_sides[1] || right)
                        }) {
                            return None;
                        }
                    } else {
                        let left = if offset == 0 {
                            (halves[0].runs & word_mask)
                                >> (word_bits - bits)
                        } else {
                            word >> (pos - bits)
                        } & cell_mask;
                        let right_cell = if offset + 1 == width {
                            halves[1].runs
                        } else {
                            after
                        } & cell_mask;
                        let blank = [
                            before == 0 && halves[0].runs == 0,
                            after == 0 && halves[1].runs == 0,
                        ];
                        let neighbors = [
                            usize::try_from(left).ok()?,
                            usize::try_from(right_cell).ok()?,
                        ];
                        if goals.iter().any(|goal| {
                            goal.matches_neighbors(blank, neighbors)
                        }) {
                            return None;
                        }
                    }
                }
                let Some((print, right, next)) =
                    instrs.get(state, scan)
                else {
                    continue 'work;
                };
                word = (word & !(cell_mask << pos))
                    | ((print as u64) << pos);
                state = next;
                if (right && offset + 1 == width)
                    || (!right && offset == 0)
                {
                    // At either outer edge the next frame is farther
                    // from the seam. At an unjoined split it is nearer.
                    break folded || right;
                }
                if folded
                    && word & seam == 0
                    && offset + usize::from(right) == split
                {
                    break false;
                }
                offset = if right { offset + 1 } else { offset - 1 };
            };
            let pull = usize::from(right);
            let push = 1 - pull;
            let source = halves[pull];
            let old = halves[push];
            let pulled = source.runs & word_mask;
            // Count classes 1..=modulus cycle; zero is the infinite blank
            // run. A pop restores the published tail, including its count.
            let runs = if old.runs & word_mask == word {
                let count = (old.runs >> word_bits) & 3;
                if count == 0 {
                    old.runs
                } else {
                    (old.runs & !(3 << word_bits))
                        | ((1 + count % u64::from(modulus))
                            << word_bits)
                }
            } else {
                ((old.runs << run_bits) & runs_mask)
                    | (1 << word_bits)
                    | word
            };
            // An internal zero has a nonblank somewhere beyond it.
            // Zero padding at infinity never contributes to a count.
            let matches =
                |side: usize, block: u64, dirty: bool| match tracked
                    [side]
                {
                    0 => false,
                    INTERNAL_ZERO => block == 0 && dirty,
                    color => block == color as u64,
                };
            let added = u8::from(matches(push, word, old.runs != 0));
            let removed =
                u8::from(matches(pull, pulled, source.runs != 0));
            let change = i8::from(added != 0) + i8::from(removed != 0);
            let balance =
                balance + if right { change } else { -change };
            if balance.abs() > 16 {
                return None;
            }
            let half = CountedHalf {
                runs,
                marks: if folded {
                    old.marks
                        | u8::from(word & left_mask != 0)
                        | (u8::from(word & right_mask != 0) << 1)
                } else {
                    match history {
                        BlockHistory::None => 0,
                        // A vs other entry states on the pulled frame.
                        BlockHistory::Entry => {
                            (source.marks << 1)
                                | u8::from(origin.0 != 0)
                        },
                        // Count pushes on this stack, including explicit
                        // zeros. A pop restores the saved residue.
                        BlockHistory::InkBalance => {
                            (old.marks + if word == 0 { 1 } else { 3 })
                                & 3
                        },
                    }
                },
                count: (old.count + added).min(2),
            };
            let id = *ids[push]
                .entry((half, source, origin))
                .or_insert_with(|| {
                    let id = u16::try_from(rows[push].len())
                        .expect("bounded crossing rows");
                    rows[push].push(FrameExtensions {
                        half,
                        ..FrameExtensions::default()
                    });
                    id
                });
            // Stay on the same track. With split zero only the
            // right track exists, giving ordinary block entry.
            let entry = match (offset < split, right) {
                (true, true) => split - 1,
                (false, true) => split,
                (true, false) => 0,
                (false, false) => width - 1,
            };
            let mut next = CrossingNode {
                slot: (state, entry, pulled, balance),
                sides: [0; 2],
            };
            next.sides[push] = id;
            CrossingContexts::replay_crossing(
                &mut rows,
                node,
                next,
                pull,
                |mut child, side, tail| {
                    edges += 1;
                    if edges > 4 * limit {
                        return None;
                    }
                    child.sides[side] = tail;
                    children.push(child);
                    Some(())
                },
            )?;
            for &child in &children {
                // Delayed replay can emit an earlier waiter. Use its own
                // balance and the summaries of its two restored halves.
                let [l, r] = [0, 1].map(|j| {
                    rows[j][usize::from(child.sides[j])].half.count
                });
                let difference = i16::from(l) - i16::from(r);
                let needed = i16::from(child.slot.3);
                if (needed > difference && l < 2)
                    || (needed < difference && r < 2)
                {
                    continue;
                }
                if seen.insert(child) {
                    if seen.len() > limit {
                        return None;
                    }
                    pending.push(child);
                }
            }
            children.clear();
        }
        Some(())
    }
}

enum BinaryBlockExit {
    Trapped,
    Cross(usize, bool, u16),
}

struct CrossingContexts {
    paths: Option<Box<CrossingPaths>>,
    depth: usize,
    by_slot: Dict<(usize, usize), Vec<[u16; 2]>>,
}

impl CrossingContexts {
    const WRITER_ONLY: u8 = 1;
    const TWO_CELL_TAIL: u8 = 4;
    const BOUNDARY_HISTORY: u8 = 5;
    const ADJACENT_HISTORY: u8 = 6;

    #[expect(clippy::disallowed_names)]
    fn replay_crossing<H, Entry: Copy + PartialEq>(
        rows: &mut [Vec<FrameExtensions<H, Entry>>; 2],
        node: CrossingNode<Entry>,
        next: CrossingNode<Entry>,
        pull: usize,
        mut emit: impl FnMut(CrossingNode<Entry>, usize, u16) -> Option<()>,
    ) -> Option<()> {
        let push = 1 - pull;
        let pushed = next.sides[push];
        let old_id = node.sides[push];
        let source_id = usize::from(node.sides[pull]);
        rows[push][usize::from(pushed)]
            .links
            .publish(old_id, push, &mut emit)?;
        let links = &mut rows[pull][source_id].links;
        // Only crossing searches skip duplicate requests on small lists.
        if links.waiting.len() <= 16 && links.waiting.contains(&next) {
            return Some(());
        }
        links.request(next, pull, emit)
    }

    // An undefined instruction aborts the proof. A repeated local
    // configuration stays inside the block forever and has no successor.
    fn binary_block_exit<
        const WIDTH: usize,
        const S: usize,
        const C: usize,
    >(
        instrs: &BkwInstrs<S, C>,
        mut state: usize,
        entry: usize,
    ) -> Option<BinaryBlockExit> {
        let mut offset = entry >> 2;
        let mut word = u16::try_from(entry & 3)
            .expect("two-bit entry fits in u16");
        for _ in 0..S * WIDTH * (1 << WIDTH) {
            let scan = usize::from((word >> offset) & 1);
            let (print, right, next) = instrs.get(state, scan)?;
            let bit = 1 << offset;
            if print == 0 {
                word &= !bit;
            } else {
                word |= bit;
            }
            state = next;
            if (right && offset + 1 == WIDTH) || (!right && offset == 0)
            {
                return Some(BinaryBlockExit::Cross(
                    state, right, word,
                ));
            }
            if right {
                offset += 1;
            } else {
                offset -= 1;
            }
        }
        Some(BinaryBlockExit::Trapped)
    }

    // Aligned binary words are stored with the left cell in bit zero.
    // The balance is the number of 10 pairs minus the number of 01 pairs
    // on the entire tape. A block exit changes only the current word.
    fn pair_balance_halt_closure<const S: usize, const C: usize>(
        instrs: &BkwInstrs<S, C>,
    ) -> Option<()> {
        const POSITIVE: u16 = 4;
        const NEGATIVE: u16 = 8;
        let weight = |word: u16| match word {
            1 => 1_i8,
            2 => -1,
            _ => 0,
        };
        // Each half records its nearest pair and the presence of each
        // signed word anywhere on that half, including the nearest pair.
        #[expect(clippy::disallowed_names)]
        let mut rows: [Vec<
            FrameExtensions<(), (usize, usize, i8)>,
        >; 2] = core::array::from_fn(|_| {
            let mut side: Vec<_> =
                (0..16).map(|_| FrameExtensions::default()).collect();
            side[0] = FrameExtensions::blank();
            side
        });
        let initial = CrossingNode {
            slot: (0, 0, 0_i8),
            sides: [0; 2],
        };
        let mut seen = Set::new();
        seen.insert(initial);
        let mut pending = vec![initial];
        let mut edges = 0;
        while let Some(node) = pending.pop() {
            let (state, entry, balance) = node.slot;
            let BinaryBlockExit::Cross(state, right, word) =
                Self::binary_block_exit::<2, S, C>(
                    instrs, state, entry,
                )?
            else {
                continue;
            };
            let balance = balance + weight(word)
                - weight(
                    u16::try_from(entry & 3)
                        .expect("two-bit entry fits in u16"),
                );
            if balance.abs() > 12 {
                return None;
            }
            let pull = usize::from(right);
            let push = 1 - pull;
            let source = node.sides[pull];
            let old = node.sides[push];
            let flag = match word {
                1 => POSITIVE,
                2 => NEGATIVE,
                _ => 0,
            };
            let next_entry =
                usize::from(source & 3) | (usize::from(!right) << 2);
            let mut next = CrossingNode {
                slot: (state, next_entry, balance),
                sides: [0; 2],
            };
            next.sides[push] =
                (old & (POSITIVE | NEGATIVE)) | flag | word;
            Self::replay_crossing(
                &mut rows,
                node,
                next,
                pull,
                |mut child, side, tail| {
                    edges += 1;
                    if edges > 192 {
                        return None;
                    }
                    child.sides[side] = tail;
                    // A delayed replay can belong to an earlier waiter.
                    // Use that child's balance and scanned block.
                    let (_, entry, balance) = child.slot;
                    let needed = balance
                        - weight(
                            u16::try_from(entry & 3)
                                .expect("two-bit entry fits in u16"),
                        );
                    let [l, r] = child.sides;
                    let positive = i8::from(l & POSITIVE != 0)
                        + i8::from(r & POSITIVE != 0);
                    let negative = i8::from(l & NEGATIVE != 0)
                        + i8::from(r & NEGATIVE != 0);
                    // Each flagged half contributes at least one occurrence.
                    // With both signs present the total is unrestricted.
                    if (positive == 0 && needed > -negative)
                        || (negative == 0 && needed < positive)
                    {
                        return Some(());
                    }
                    if seen.insert(child) {
                        if seen.len() > 96 {
                            return None;
                        }
                        pending.push(child);
                    }
                    Some(())
                },
            )?;
        }
        Some(())
    }

    // Each nibble stores a block word and a run-length class. Class zero
    // denotes the infinite blank exterior; finite classes range from 1 to MOD.
    fn run_halt_closure<
        const WIDTH: usize,
        const RUNS: usize,
        const MOD: u16,
        const S: usize,
        const C: usize,
    >(
        instrs: &BkwInstrs<S, C>,
    ) -> Option<()> {
        debug_assert!(matches!(
            (WIDTH, RUNS, MOD),
            (2, 4, 2) | (1, 2, 3)
        ));
        let mask = u16::MAX >> (16 - 4 * RUNS);
        let initial = CrossingNode {
            slot: (0, 0),
            sides: [0; 2],
        };
        let mut seen = Set::new();
        seen.insert(initial);
        let mut pending = vec![initial];
        let mut edges = 0;
        let mut ids: [Dict<(u16, u16, Slot), u16>; 2] =
            core::array::from_fn(|_| Dict::new());
        #[expect(clippy::disallowed_names)]
        let mut rows: [Vec<FrameExtensions>; 2] =
            core::array::from_fn(|_| vec![FrameExtensions::blank()]);

        while let Some(node) = pending.pop() {
            let BinaryBlockExit::Cross(state, right, word) =
                Self::binary_block_exit::<WIDTH, S, C>(
                    instrs,
                    usize::from(node.slot.0),
                    usize::from(node.slot.1),
                )?
            else {
                continue;
            };
            let pull = usize::from(right);
            let push = 1 - pull;
            let source = rows[pull][usize::from(node.sides[pull])].half;
            let old = rows[push][usize::from(node.sides[push])].half;
            let half = if old & 3 == word {
                let count = (old >> 2) & 3;
                if count == 0 {
                    old
                } else {
                    (old & !0b1100) | ((1 + count % MOD) << 2)
                }
            } else {
                ((old << 4) & mask) | 4 | word
            };
            let key = (half, source, node.slot);
            let pushed = *ids[push].entry(key).or_insert_with(|| {
                let id = u16::try_from(rows[push].len())
                    .expect("bounded crossing rows");
                rows[push].push(FrameExtensions {
                    half,
                    ..FrameExtensions::default()
                });
                id
            });
            // The next block is read in tape order on either side.
            let offset = if right { 0 } else { WIDTH - 1 };
            let entry = (offset << 2) | usize::from(source & 3);
            let mut next = CrossingNode {
                slot: (
                    State::try_from(state).ok()?,
                    Color::try_from(entry).ok()?,
                ),
                sides: [0; 2],
            };
            next.sides[push] = pushed;
            Self::replay_crossing(
                &mut rows,
                node,
                next,
                pull,
                |mut child, side, tail| {
                    edges += 1;
                    if edges > 512 || edges > seen.len() + 128 {
                        return None;
                    }
                    child.sides[side] = tail;
                    if seen.insert(child) {
                        if seen.len() > 256 {
                            return None;
                        }
                        pending.push(child);
                    }
                    Some(())
                },
            )?;
        }
        Some(())
    }

    // Check erasure inside a three-cell block, then join crossings only at
    // its boundaries. Words are stored left-to-right on both sides.
    fn block_erase_closure<const S: usize, const C: usize>(
        instrs: &BkwInstrs<S, C>,
    ) -> Option<()> {
        const BLOCK_MASK: u32 = 63;
        const REMOTE_INK: u32 = 1 << 18;
        let initial = CrossingNode {
            slot: (0, 0),
            sides: [0; 2],
        };
        let mut pending = vec![initial];
        let mut seen = Set::new();
        seen.insert(initial);
        let mut ids: [Dict<(u32, u32, Slot), u16>; 2] =
            core::array::from_fn(|_| Dict::new());
        #[expect(clippy::disallowed_names)]
        let mut rows: [Vec<FrameExtensions<u32>>; 2] =
            core::array::from_fn(|_| vec![FrameExtensions::blank()]);
        let mut steps = 0;
        let mut edges = 0;
        'work: while let Some(node) = pending.pop() {
            // The low state bit gives the entry end (0 = left, 1 = right).
            let mut state = usize::from(node.slot.0) / 2;
            let mut offset = usize::from(node.slot.0 & 1) * 2;
            let mut word = u32::from(node.slot.1);
            let sides = [0, 1]
                .map(|i| rows[i][usize::from(node.sides[i])].half);
            let right = loop {
                let shift = 2 * offset;
                let scan = ((word >> shift) & 3) as usize;
                let Some((print, right, next)) =
                    instrs.get(state, scan)
                else {
                    continue 'work;
                };
                steps += 1;
                if steps > 0x1000 || print > 3 {
                    return None;
                }
                word = (word & !(3 << shift))
                    | (u32::try_from(print).ok()? << shift);
                if word == 0 && sides == [0, 0] {
                    return None;
                }
                state = next;
                if (right && offset == 2) || (!right && offset == 0) {
                    break right;
                }
                if right {
                    offset += 1;
                } else {
                    offset -= 1;
                }
            };
            let pull = usize::from(right);
            let push = 1 - pull;
            let source = sides[pull];
            let old = sides[push];
            // Keep three exact blocks and a bit for ink beyond them. The
            // displaced third block and any older ink enter the new exterior.
            let half = ((old << 6) & (REMOTE_INK - 1))
                | word
                | if old >> 12 != 0 { REMOTE_INK } else { 0 };
            let key = (half, source, node.slot);
            let pushed = *ids[push].entry(key).or_insert_with(|| {
                let id = u16::try_from(rows[push].len())
                    .expect("bounded crossing rows");
                rows[push].push(FrameExtensions {
                    half,
                    ..FrameExtensions::default()
                });
                id
            });
            let mut next = CrossingNode {
                slot: (
                    State::try_from(2 * state + usize::from(!right))
                        .ok()?,
                    Color::try_from(source & BLOCK_MASK).ok()?,
                ),
                sides: [0; 2],
            };
            next.sides[push] = pushed;
            Self::replay_crossing(
                &mut rows,
                node,
                next,
                pull,
                |mut child, side, tail| {
                    edges += 1;
                    if edges > 0x0800 {
                        return None;
                    }
                    child.sides[side] = tail;
                    if seen.insert(child) {
                        if seen.len() > 0x0500 {
                            return None;
                        }
                        pending.push(child);
                    }
                    Some(())
                },
            )?;
        }
        Some(())
    }

    // Moduli 2 and 3 keep one neighbor and per-color remote counts.
    // Split parity separates alternating remote cells into two bit planes.
    // Modulus 0 uses the payload for the wider literal window instead.
    fn build<
        const MODULUS: u8,
        const SPLIT_PARITY: bool,
        const S: usize,
        const C: usize,
    >(
        instrs: &BkwInstrs<S, C>,
        depth: usize,
        windows: &WinPossible<S, C>,
        node_limit: usize,
        edge_limit: usize,
    ) -> Option<(Self, usize, usize)> {
        Self::build_frames::<MODULUS, SPLIT_PARITY, 4, S, C>(
            instrs, depth, depth, windows, node_limit, edge_limit,
            false,
        )
    }

    fn build_frames<
        const MODULUS: u8,
        const SPLIT_PARITY: bool,
        const CELL_BITS: usize,
        const S: usize,
        const C: usize,
    >(
        instrs: &BkwInstrs<S, C>,
        depth: usize,
        output_depth: usize,
        windows: &WinPossible<S, C>,
        mut node_limit: usize,
        edge_limit: usize,
        halt_only: bool,
    ) -> Option<(Self, usize, usize)> {
        let histories = MODULUS == Self::BOUNDARY_HISTORY
            || MODULUS == Self::ADJACENT_HISTORY;
        debug_assert!(!SPLIT_PARITY || MODULUS == 2);
        debug_assert!(
            MODULUS == 0
                || histories
                || (matches!(MODULUS, Self::WRITER_ONLY | 2 | 3)
                    && depth == 1)
                || (MODULUS == Self::TWO_CELL_TAIL && depth == 2)
        );
        let binary_tail = MODULUS == Self::TWO_CELL_TAIL
            && instrs.writers.iter().skip(2).all(Vec::is_empty);
        debug_assert!(
            CELL_BITS == 4
                || ((MODULUS == 0 || histories)
                    && output_depth <= depth)
        );
        debug_assert!(CELL_BITS * depth < 16);
        let replay_limit = if halt_only { 128 } else { 16 };
        let symbol = (1_u16 << CELL_BITS) - 1;
        let dirty_bit = 1_u16 << (CELL_BITS * depth);
        let cells = dirty_bit - 1;
        let last_cell = symbol << (CELL_BITS * (depth - 1));
        // Intern frames separately on each side. Row zero is the blank
        // frame and its pop returns itself on the infinite blank tape.
        let mut ids: [Dict<CrossingFrame, u16>; 2] =
            core::array::from_fn(|_| {
                let mut map = Dict::new();
                map.insert(CrossingFrame::BLANK, 0);
                map
            });
        #[expect(clippy::disallowed_names)]
        let mut rows: [Vec<FrameExtensions>; 2] =
            core::array::from_fn(|_| vec![FrameExtensions::blank()]);
        let initial = CrossingNode {
            slot: (0, 0),
            sides: [0; 2],
        };
        let mut seen = Set::new();
        seen.insert(initial);
        let mut pending = vec![initial];
        let mut edges = 0;
        while let Some(node) = pending.pop() {
            let state = usize::from(node.slot.0);
            let scan = usize::from(node.slot.1);
            if MODULUS == 3 || SPLIT_PARITY {
                let left =
                    rows[0][usize::from(node.sides[0])].half & 15;
                let right =
                    rows[1][usize::from(node.sides[1])].half & 15;
                if windows.right[state][scan][usize::from(left)]
                    & (1_u64 << right)
                    == 0
                {
                    continue;
                }
            }
            let Some((print, right, next_state)) =
                instrs.get(state, scan)
            else {
                if halt_only {
                    return None;
                }
                // Once a halt is possible, finish only a small optional
                // refinement. A partial table is never used to reject a node.
                if MODULUS == 3 || SPLIT_PARITY {
                    node_limit = node_limit.min(96);
                    if seen.len() > node_limit {
                        return None;
                    }
                }
                continue;
            };
            if print > usize::from(symbol)
                || (MODULUS == Self::TWO_CELL_TAIL && print > 7)
                || (MODULUS == 2 && print > 11)
                || ((MODULUS == 3 || SPLIT_PARITY) && print > 5)
            {
                return None;
            }
            let pull = usize::from(right);
            let push = 1 - pull;
            let source_id = usize::from(node.sides[pull]);
            let source = rows[pull][source_id].half;
            // An abstract spinout witness suffices to abandon this optional
            // pass. Only a completed closure can exclude a target.
            if histories
                && !halt_only
                && scan == 0
                && source == 0
                && next_state == state
            {
                return None;
            }
            let next_scan = usize::from(source & symbol);
            if MODULUS == 0 || MODULUS == Self::TWO_CELL_TAIL {
                // Before publishing this push both new neighbors are known:
                // the written cell and the second cell of the pulled half.
                let second =
                    usize::from((source >> CELL_BITS) & symbol);
                let (left, right) = if right {
                    (print, second)
                } else {
                    (second, print)
                };
                if windows.right[next_state][next_scan][left]
                    & (1_u64 << right)
                    == 0
                {
                    continue;
                }
            }
            let old_id = node.sides[push];
            let old = rows[push][usize::from(old_id)].half;
            let dirty = old & (dirty_bit | last_cell) != 0;
            let mut half = ((old << CELL_BITS) & cells)
                | u16::try_from(print).ok()?;
            if dirty {
                half |= dirty_bit;
            }
            if MODULUS == Self::TWO_CELL_TAIL {
                // Bits 0..7 hold two cells, bit 8 records any remote ink.
                // On pop the saved frame restores the entire tail summary.
                let displaced = usize::from((old >> 4) & 15);
                let remote = old >> 9;
                let summary = if binary_tail {
                    (remote + u16::from(displaced != 0)) & 3
                } else {
                    remote | Self::color_bit(displaced)
                };
                half |= summary << 9;
            } else if SPLIT_PARITY {
                // Tail position zero is the cell just beyond the neighbor.
                // A push shifts both distance classes and puts the displaced
                // neighbor in class zero. A pop restores the saved frame.
                let displaced = Self::color_bit(usize::from(old & 15));
                let even = ((old >> 10) & 31) ^ displaced;
                let odd = (old >> 5) & 31;
                half |= (even << 5) | (odd << 10);
            } else if MODULUS == 2 {
                // The displaced neighbor enters the remote tail. A pop
                // restores the whole previous frame, including its parities.
                let displaced = usize::from(old & 15);
                half |= ((old >> 5) ^ Self::color_bit(displaced)) << 5;
            } else if MODULUS == 3 {
                // The two five-bit planes are disjoint: a color is in the
                // lower plane for residue one and the upper plane for two.
                let bit = Self::color_bit(usize::from(old & 15)) << 5;
                let high = bit << 5;
                let mut counts = old & 0x7fe0;
                if counts & high != 0 {
                    counts ^= high;
                } else if counts & bit != 0 {
                    counts ^= bit | high;
                } else {
                    counts |= bit;
                }
                half |= counts;
            }
            let incoming = rows[pull][source_id].write;
            let frame = CrossingFrame {
                half,
                opposite: source,
                writer: Some(node.slot),
                incoming_write: if MODULUS == Self::ADJACENT_HISTORY {
                    // A pop can restore only remainders published under both
                    // edge histories as they stood at the original push.
                    CrossingWrite::AdjacentHistories(
                        incoming.history(),
                        rows[push][usize::from(old_id)].write.history(),
                    )
                } else {
                    incoming
                },
            };
            // A side gains at most one row per expanded node.
            let pushed = *ids[push].entry(frame).or_insert_with(|| {
                let id = u16::try_from(rows[push].len())
                    .expect("bounded crossing rows");
                // Later pulls see this cell's own write, not the history
                // of the cell that was opposite it when it was pushed.
                let write = if histories {
                    let prior = incoming.history();
                    let bits = if MODULUS == Self::ADJACENT_HISTORY
                        && halt_only
                    {
                        // Five base-three digits fit in a byte. State labels
                        // outside the first three share their residue class.
                        u8::try_from(
                            (3 * usize::from(prior) + next_state % 3)
                                % 243,
                        )
                        .expect("five ternary digits fit in a byte")
                    } else {
                        let next =
                            (prior << 1) | u8::from(next_state != 0);
                        if MODULUS == Self::ADJACENT_HISTORY {
                            next
                        } else {
                            next & 63
                        }
                    };
                    if bits == 0 {
                        CrossingWrite::Unmarked
                    } else {
                        CrossingWrite::BoundaryHistory(bits)
                    }
                } else if matches!(MODULUS, Self::WRITER_ONLY | 3) {
                    CrossingWrite::ByState(node.slot.0)
                } else if MODULUS == 2 && !SPLIT_PARITY && scan != print
                {
                    CrossingWrite::ChangedColor
                } else {
                    CrossingWrite::Unmarked
                };
                rows[push].push(FrameExtensions {
                    half,
                    write,
                    ..FrameExtensions::default()
                });
                id
            });
            let mut next = CrossingNode {
                slot: (
                    State::try_from(next_state).ok()?,
                    Color::try_from(next_scan).ok()?,
                ),
                sides: [0; 2],
            };
            next.sides[push] = pushed;
            let emit = |mut child: CrossingNode, side: usize, tail| {
                edges += 1;
                // Long literals help when they separate competing remainders.
                // Abandon this optional pass if replay keeps revisiting nodes.
                if edges > edge_limit
                    || (CELL_BITS < 4
                        && edges > seen.len() + replay_limit)
                {
                    return None;
                }
                child.sides[side] = tail;
                if seen.insert(child) {
                    if seen.len() > node_limit {
                        return None;
                    }
                    pending.push(child);
                }
                Some(())
            };
            Self::replay_crossing(&mut rows, node, next, pull, emit)?;
        }
        let mut by_slot = Dict::<_, Vec<_>>::new();
        // Only completed, literal four-bit projections used by regular
        // closure need the links. Residue metadata lives above the nibble.
        let keep = CELL_BITS == 4
            && !SPLIT_PARITY
            && !halt_only
            && MODULUS <= 3
            && output_depth == depth;
        let mut slots = Dict::<_, Vec<_>>::new();
        let remaining_nodes = node_limit - seen.len();
        for node in seen {
            let slot =
                (usize::from(node.slot.0), usize::from(node.slot.1));
            let pair = [0, 1].map(|side| {
                rows[side][usize::from(node.sides[side])].half
            });
            if keep {
                slots.entry(slot).or_default().push(node.sides);
            }
            let pairs = by_slot.entry(slot).or_default();
            if output_depth == 0 {
                // Only four joint blank/nonblank combinations are possible.
                let sides = pair.map(|half| u16::from(half != 0));
                if !pairs.contains(&sides) {
                    pairs.push(sides);
                }
                continue;
            }
            pairs.push(if CELL_BITS < 4 {
                // Restore the ordinary nibble representation only after closure.
                pair.map(|mut half| {
                    let mut result = 0;
                    for i in 0..output_depth {
                        result |= (half & symbol) << (4 * i);
                        half >>= CELL_BITS;
                    }
                    result
                        | (u16::from(half != 0) << (4 * output_depth))
                })
            } else if MODULUS == Self::TWO_CELL_TAIL {
                pair.map(|half| half & (cells | dirty_bit))
            } else {
                pair
            });
        }
        for pairs in by_slot.values_mut() {
            pairs.sort_unstable();
            pairs.dedup();
        }
        Some((
            Self {
                paths: keep.then(|| {
                    Box::new(CrossingPaths {
                        slots,
                        frames: rows.map(|side| {
                            side.into_iter()
                                .map(|frame| {
                                    (frame.half, frame.links.tails)
                                })
                                .collect()
                        }),
                    })
                }),
                depth: output_depth,
                by_slot,
            },
            remaining_nodes,
            edge_limit - edges,
        ))
    }

    const fn color_bit(color: usize) -> u16 {
        if color == 0 { 0 } else { 1_u16 << (color - 1) }
    }

    fn wide<const S: usize, const C: usize>(
        instrs: &BkwInstrs<S, C>,
        windows: &WinPossible<S, C>,
        targets: &[Config],
    ) -> Option<Self> {
        let build = |depth| {
            Self::build::<0, false, S, C>(
                instrs, depth, windows, 0x0500, 0x1000,
            )
        };
        let (mut wide, nodes, edges) = build(3).or_else(|| build(2))?;
        if nodes > 0
            && edges > 0
            && targets
                .iter()
                .any(|cfg| wide.allows(cfg.state, &cfg.tape))
            && let Some((spatial, ..)) = Self::build::<2, true, S, C>(
                instrs,
                1,
                windows,
                nodes.min(512),
                edges.min(0x0800),
            )
        {
            wide.intersect_spatial(&spatial);
        }
        if targets.iter().any(|cfg| {
            BlockTarget::blank_sides(&cfg.tape).contains(&true)
                && wide.allows(cfg.state, &cfg.tape)
        }) && let Some((short, ..)) =
            Self::build::<{ Self::TWO_CELL_TAIL }, false, S, C>(
                instrs,
                2,
                windows,
                (2 * (0x0500 - nodes)).min(768),
                (4 * (0x1000 - edges)).min(0x0c00),
            )
        {
            // Project a longer half onto the two cells and the remote-ink bit.
            wide.by_slot.retain(|slot, pairs| {
                let Some(reached) = short.by_slot.get(slot) else {
                    return false;
                };
                pairs.retain(|pair| {
                    let key = pair.map(|h| {
                        (h & 255) | (u16::from(h >> 8 != 0) << 8)
                    });
                    reached.binary_search(&key).is_ok()
                });
                !pairs.is_empty()
            });
        }
        let used_nodes = 0x0500 - nodes;
        let used_edges = 0x1000 - edges;
        if used_edges > used_nodes && used_edges <= 2 * used_nodes {
            #[expect(clippy::disallowed_names)]
            let max_print =
                instrs.writers.iter().rposition(|row| !row.is_empty());
            // Reserve the six-cell halt pass for large three-color closures.
            // It can stop at the first undefined instruction.
            let blank_side = targets.iter().any(|cfg| {
                BlockTarget::blank_sides(&cfg.tape).contains(&true)
                    && wide.allows(cfg.state, &cfg.tape)
            });
            let halt_only = !blank_side
                && max_print == Some(2)
                && used_nodes >= 640
                && targets.iter().all(|cfg| {
                    instrs
                        .get(
                            usize::from(cfg.state),
                            usize::from(cfg.tape.scan),
                        )
                        .is_none()
                })
                && targets
                    .iter()
                    .any(|cfg| wide.allows(cfg.state, &cfg.tape));
            if !blank_side && !halt_only {
                return Some(wide);
            }
            let node_limit = (3 * used_nodes).min(0x0500);
            let edge_limit = (3 * used_edges).min(0x1000);
            let packed = match max_print {
                Some(0 | 1) => Self::build_frames::<0, false, 1, S, C>(
                    instrs, 10, wide.depth, windows, node_limit,
                    edge_limit, false,
                ),
                Some(2 | 3) => Self::build_frames::<0, false, 2, S, C>(
                    instrs,
                    if halt_only { 6 } else { 7 },
                    wide.depth,
                    windows,
                    node_limit,
                    edge_limit,
                    halt_only,
                ),
                _ => None,
            };
            if let Some((packed, ..)) = packed {
                wide.by_slot.retain(|slot, pairs| {
                    let Some(reached) = packed.by_slot.get(slot) else {
                        return false;
                    };
                    pairs.retain(|pair| {
                        reached.binary_search(pair).is_ok()
                    });
                    !pairs.is_empty()
                });
            }
        }
        Some(wide)
    }

    // Match both halves against one reached pair at the same (state, scan).
    // When the wide window ends in blanks all distant parities are known.
    // Otherwise only its nearest color and the presence of remote ink are used.
    fn intersect_spatial(&mut self, spatial: &Self) {
        const UNKNOWN_TAIL: u16 = 1 << 15;
        const DIRTY: u16 = 1 << 4;
        let depth = self.depth;
        let signature = |half: u16| {
            let mut key = half & 15;
            if half >> (4 * depth) != 0 {
                return Some(key | UNKNOWN_TAIL | DIRTY);
            }
            for i in 1..depth {
                let color = usize::from((half >> (4 * i)) & 15);
                if color > 5 {
                    return None;
                }
                if color != 0 {
                    key |= DIRTY;
                    key ^= Self::color_bit(color)
                        << (5 + 5 * ((i - 1) % 2));
                }
            }
            Some(key)
        };
        let mut keys = Set::new();
        self.by_slot.retain(|slot, pairs| {
            let Some(reached) = spatial.by_slot.get(slot) else {
                return false;
            };
            keys.clear();
            for &[l, r] in reached {
                keys.insert([l, r]);
                let partial_l = UNKNOWN_TAIL | (l & 31);
                let partial_r = UNKNOWN_TAIL | (r & 31);
                if l & DIRTY != 0 {
                    keys.insert([partial_l, r]);
                }
                if r & DIRTY != 0 {
                    keys.insert([l, partial_r]);
                    if l & DIRTY != 0 {
                        keys.insert([partial_l, partial_r]);
                    }
                }
            }
            pairs.retain(|&[l, r]| {
                signature(l).zip(signature(r)).is_some_and(|pair| {
                    let key: [u16; 2] = pair.into();
                    keys.contains(&key)
                })
            });
            !pairs.is_empty()
        });
    }

    // Project a single jointly reached pair into the existing exact-window
    // masks. The ordinary window fixed point rebuilds their aggregates.
    fn refine_parities<const S: usize, const C: usize>(
        &self,
        windows: &mut WinPossible<S, C>,
    ) -> bool {
        let track_colors = WinPossible::<S, C>::color_parity_enabled();
        let mut masks = vec![(0_u8, 0_u64); windows.side_parity.len()];
        for (&(state, scan), pairs) in &self.by_slot {
            for &[l, r] in pairs {
                let left = usize::from(l & 15);
                let right = usize::from(r & 15);
                let lp = (l >> 5) ^ Self::color_bit(left);
                let rp = (r >> 5) ^ Self::color_bit(right);
                let index =
                    bkw_window_index::<C>(state, scan, left, right);
                let (sides, colors) = &mut masks[index];
                let pair = (lp.count_ones() & 1)
                    | ((rp.count_ones() & 1) << 1);
                *sides |= 1 << pair;
                if track_colors {
                    *colors |=
                        1_u64 << (lp ^ rp ^ Self::color_bit(scan));
                }
            }
        }
        for (index, (sides, colors)) in masks.iter_mut().enumerate() {
            windows.side_parity[index] &= *sides;
            *sides = windows.side_parity[index];
            if track_colors {
                windows.color_parity[index] &= *colors;
                if windows.color_parity[index] == 0 {
                    *sides = 0;
                }
            }
        }
        windows.retain_exact_windows(|st, scan, left, right| {
            let index = bkw_window_index::<C>(st, scan, left, right);
            masks[index].0 != 0
        })
    }

    fn refine_mod3<const S: usize, const C: usize>(
        &self,
        windows: &mut WinPossible<S, C>,
    ) -> bool {
        // The table counts the whole half, so put the immediate neighbor
        // back before projecting the two tails into a joint residue pair.
        let residue = |half: u16| {
            (u32::from(half & 15 != 0)
                + ((half >> 5) & 31).count_ones()
                + 2 * ((half >> 10) & 31).count_ones())
                % 3
        };
        let mut masks = vec![0_u16; windows.side_mod3.len()];
        for (&(state, scan), pairs) in &self.by_slot {
            for &[left, right] in pairs {
                let index = bkw_window_index::<C>(
                    state,
                    scan,
                    usize::from(left & 15),
                    usize::from(right & 15),
                );
                masks[index] |=
                    1 << (residue(left) + 3 * residue(right));
            }
        }
        for (allowed, reached) in
            windows.side_mod3.iter_mut().zip(&mut masks)
        {
            *allowed &= *reached;
            *reached = *allowed;
        }
        windows.retain_exact_windows(|st, scan, left, right| {
            masks[bkw_window_index::<C>(st, scan, left, right)] != 0
        })
    }

    fn refine<const S: usize, const C: usize>(
        &self,
        windows: &mut WinPossible<S, C>,
    ) -> bool {
        let mut reachable = [[[0_u64; C]; C]; S];
        for (&(state, scan), pairs) in &self.by_slot {
            for &[left, right] in pairs {
                reachable[state][scan][usize::from(left & 15)] |=
                    1_u64 << (right & 15);
            }
        }
        windows.refine_crossing_reachability_relation(&reachable)
    }

    // Build the literal-prefix and remote-ink requirements in one pass.
    // After a variable repetition, only the minimum length remains known.
    fn half_requirement(
        span: &Span,
        depth: usize,
    ) -> Option<(u16, u16)> {
        let dirty = 1_u16 << (4 * depth);
        let mut value = 0;
        let mut known = 0;
        let mut remaining = depth;
        let mut variable = false;
        let mut may_have_ink = span.end == TapeEnd::Unknown;
        for block in span.span.iter() {
            let length = usize::from(block.count.minimum());
            if !variable {
                for _ in 0..remaining.min(length) {
                    if block.color >= 16 {
                        return None;
                    }
                    value |= u16::from(block.color) << (4 * known);
                    known += 1;
                }
            }
            if length > remaining && block.color != 0 {
                return Some((
                    ((1_u16 << (4 * known)) - 1) | dirty,
                    value | dirty,
                ));
            }
            variable |= block.count.is_indef();
            if variable && !may_have_ink {
                may_have_ink = block.contains_nonblank();
            }
            remaining = remaining.saturating_sub(length);
        }
        if !variable && span.end == TapeEnd::Blanks {
            known = depth;
        }
        let mask = (1_u16 << (4 * known)) - 1;
        Some((if may_have_ink { mask } else { mask | dirty }, value))
    }

    fn allows(&self, state: State, tape: &Tape) -> bool {
        let Some(pairs) = self
            .by_slot
            .get(&(usize::from(state), usize::from(tape.scan)))
        else {
            return false;
        };
        let (Some((lm, lv)), Some((rm, rv))) = (
            Self::half_requirement(&tape.lspan, self.depth),
            Self::half_requirement(&tape.rspan, self.depth),
        ) else {
            return false;
        };
        self.matches_pair(pairs, [(lm, lv), (rm, rv)])
    }

    fn allows_regular(&self, node: RegularNode) -> bool {
        let Some(pairs) = self.by_slot.get(&(node.state, node.scan))
        else {
            return false;
        };
        let [Some(left), Some(right)] = node
            .sides
            .map(|side| side.crossing_requirement(self.depth))
        else {
            // An unencodable prefix cannot justify pruning.
            return true;
        };
        self.matches_pair(pairs, [left, right])
    }

    fn matches_pair(
        &self,
        pairs: &[[u16; 2]],
        [(lm, lv), (rm, rv)]: [(u16, u16); 2],
    ) -> bool {
        // Wide tables contain only literals and the dirty bit. Shallow
        // residue tables also carry higher bits, so they use masked matching.
        if self.depth >= 2
            && pairs.len() >= WINDOW_SORT_THRESHOLD
            && lm == (1_u16 << (4 * self.depth + 1)) - 1
        {
            if rm == lm {
                return pairs.binary_search(&[lv, rv]).is_ok();
            }
            let start = pairs.partition_point(|pair| pair[0] < lv);
            return pairs[start..]
                .iter()
                .take_while(|pair| pair[0] == lv)
                .any(|pair| pair[1] & rm == rv);
        }
        pairs.iter().any(|&[l, r]| l & lm == lv && r & rm == rv)
    }
}

// A finite-state summary retains order across arbitrarily long tails:
// toggle selected colors until a reset color is encountered. The same DFA
// state participates in extension matching, so it is not merely a target
// filter. No new block representation or wider local window is needed.
fn tail_automata_refute<const S: usize, const C: usize>(
    instrs: &BkwInstrs<S, C>,
    configs: &[Config],
) -> bool {
    let radix = 1 + instrs
        .writers
        .iter()
        .rposition(|writers| !writers.is_empty())
        .unwrap_or(0);
    // Bound candidate construction as well as the searches themselves.
    if !(2..=8).contains(&radix) {
        return false;
    }
    let Some((first, _, _)) = instrs.get(0, 0) else {
        return false;
    };
    // Initial blank must be a fixed point. Never toggle blank or reset to one.
    if first == 0 {
        return false;
    }
    let nonzero = (1_u64 << radix) - 2;
    let mut target_writes = 0_u64;
    for config in configs {
        if let Some((print, _, _)) = instrs
            .get(config.state.into(), usize::from(config.tape.scan))
        {
            target_writes |= 1_u64 << print;
        }
    }
    let mut candidates = Vec::new();
    let mut add = |reset: u64, toggle: u64| {
        let candidate = (reset, toggle);
        if toggle != 0 && !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    };
    // Try the initial marker first, then complements of target write colors,
    // then alternative separators. This ordering depends on instructions,
    // not padded Prog dimensions or any particular machine string.
    add(1, 1_u64 << first);
    for color in 1..radix {
        let bit = 1_u64 << color;
        if target_writes & bit != 0 {
            add(1, nonzero ^ bit);
        }
    }
    for color in 1..radix {
        let bit = 1_u64 << color;
        if color != first && target_writes & bit == 0 {
            add(bit, 1_u64 << first);
        }
    }
    for color in 1..radix {
        add(1, 1_u64 << color);
        add(1, nonzero ^ (1_u64 << color));
    }
    for color in 1..radix {
        for reset in 1..radix {
            if color != reset {
                add(1_u64 << reset, 1_u64 << color);
            }
        }
    }
    let mut microsteps = 0;
    let mut edges = 0;
    for automaton in candidates {
        if microsteps >= 0x1000 || edges >= 0x1000 {
            break;
        }
        let mut search = BlockWindowSearch::<1, 1>::new(0);
        search.tail_automaton = Some(automaton);
        search.microsteps = microsteps;
        search.edges = edges;
        if search.refutes(instrs, configs, false, 512) {
            return true;
        }
        microsteps = search.microsteps;
        edges = search.edges;
    }
    false
}

// Optional retry after the existing certificates fail. All block sizes share
// one microstep and emission allowance, rather than each getting a fresh cap.
fn two_writer_history_refutes<const S: usize, const C: usize>(
    instrs: &BkwInstrs<S, C>,
    configs: &[Config],
) -> bool {
    let mut microsteps = 0;
    let mut edges = 0;
    macro_rules! attempt {
        ($width:literal, $limit:literal) => {{
            if microsteps >= 0x1000 || edges >= 0x1000 {
                return false;
            }
            let mut search =
                BlockWindowSearch::<$width, 1, true, false, true>::new(
                    0,
                );
            search.microsteps = microsteps;
            search.edges = edges;
            let refuted =
                search.refutes(instrs, configs, false, $limit);
            (refuted, search.microsteps, search.edges)
        }};
    }
    let (refuted, used, emitted) = attempt!(1, 256);
    if refuted {
        return true;
    }
    microsteps = used;
    edges = emitted;
    let (refuted, used, emitted) = attempt!(2, 768);
    if refuted {
        return true;
    }
    microsteps = used;
    edges = emitted;
    let (refuted, _, _) = attempt!(3, 768);
    refuted
}

// Deeper histories are a fallback after the established two-writer retry.
// Select depths using actual alphabet/writer indices, so padding does not
// change the schedule. All attempts share one additional bounded work budget.
fn deeper_writer_history_refutes<const S: usize, const C: usize>(
    instrs: &BkwInstrs<S, C>,
    configs: &[Config],
) -> bool {
    let radix = 1 + instrs
        .writers
        .iter()
        .rposition(|writers| !writers.is_empty())
        .unwrap_or(0);
    #[expect(clippy::disallowed_names)]
    let writers = 1 + instrs
        .instrs
        .iter()
        .rposition(|row| row.iter().any(Option::is_some))
        .unwrap_or(0);
    let fits = |depth| {
        writers
            .checked_pow(depth)
            .and_then(|histories| radix.checked_mul(histories))
            .is_some_and(|tokens| tokens <= usize::from(Color::MAX))
    };
    let mut microsteps = 0;
    let mut edges = 0;
    macro_rules! attempt {
        ($depth:literal, $width:literal, $limit:literal) => {{
            if microsteps >= 0x1000 || edges >= 0x1000 {
                return false;
            }
            if fits($depth) {
                let mut search = BlockWindowSearch::<
                    $width,
                    1,
                    true,
                    false,
                    true,
                >::new(0);
                search.writer_history = $depth;
                search.microsteps = microsteps;
                search.edges = edges;
                let refuted =
                    search.refutes(instrs, configs, false, $limit);
                (refuted, search.microsteps, search.edges)
            } else {
                (false, microsteps, edges)
            }
        }};
    }
    let (refuted, used, emitted) = attempt!(3, 1, 768);
    if refuted {
        return true;
    }
    microsteps = used;
    edges = emitted;
    let (refuted, used, emitted) = attempt!(5, 1, 512);
    if refuted {
        return true;
    }
    microsteps = used;
    edges = emitted;
    let (refuted, used, emitted) = attempt!(4, 1, 512);
    if refuted {
        return true;
    }
    microsteps = used;
    edges = emitted;
    let (refuted, used, emitted) = attempt!(4, 2, 768);
    if refuted {
        return true;
    }
    microsteps = used;
    edges = emitted;
    let (refuted, _, _) = attempt!(3, 2, 768);
    refuted
}

/// Reused by blank and two-step-like one-sided target filters. They require
/// identical clean/unrestricted excursions and half-blank relations.
struct BkwHalfblankTargets<const S: usize, const C: usize> {
    windows: WinPossible<S, C>,
    left_any: SideExcursions<S, C>,
    right_any: SideExcursions<S, C>,
    left_half: [[u64; C]; S],
    right_half: [[u64; C]; S],
}

/// Initial window information already computed by a target prefilter.
/// Halt's last-departure test also computes the exact crossing closure; keep
/// that fixed point for the first whole-side refinement instead of repeating it.
struct BkwWindowSeed<const S: usize, const C: usize> {
    windows: WinPossible<S, C>,
    initial_any: Option<(SideExcursions<S, C>, SideExcursions<S, C>)>,
    crossings: Option<(
        SideExcursions<S, C>,
        SideExcursions<S, C>,
        Radius2Possible<S, C>,
    )>,
}

struct PhaseFilters<const S: usize, const C: usize> {
    head: PhasePossible<S, C>,
    pair: PairPhasePossible<S, C>,
    quad: QuadPhasePossible<S, C>,
    run: RunPhasePossible<S, C>,
    blocks: QuadPhasePossible<S, C>,
}

impl<const S: usize, const C: usize> PhaseFilters<S, C> {
    fn prepare(
        instrs: &BkwInstrs<S, C>,
        configs: &mut Configs,
    ) -> Option<Self> {
        macro_rules! retain_phase {
            ($possible:expr) => {{
                let possible = $possible;
                configs.retain(|Config { state, tape }| {
                    possible.compatible(*state, tape)
                });
                if configs.is_empty() {
                    return None;
                }
                possible
            }};
        }
        let needs_blank_edge =
            configs.iter().any(|Config { tape, .. }| {
                tape.lspan.end == TapeEnd::Blanks
                    || tape.rspan.end == TapeEnd::Blanks
            });
        let mut quad = retain_phase!(if needs_blank_edge {
            QuadPhasePossible::from_blank(instrs)
        } else {
            QuadPhasePossible::with_parity(instrs)
        });
        let pair = retain_phase!(PairPhasePossible::from_blank(instrs));
        let mut run =
            retain_phase!(RunPhasePossible::from_blank(instrs));
        let head = retain_phase!(PhasePossible::from_blank(instrs));
        run.refine(instrs);
        configs.retain(|Config { state, tape }| {
            run.compatible(*state, tape)
        });
        if configs.is_empty() {
            return None;
        }
        if quad.slots.is_none() {
            quad = QuadPhasePossible::with_mode(
                instrs,
                QUAD_PHASE_MAX_CONFIGS,
                if needs_blank_edge { 4 } else { 2 },
                true,
            );
            configs.retain(|Config { state, tape }| {
                quad.compatible(*state, tape)
            });
            if configs.is_empty() {
                return None;
            }
        }
        // A failed modulo-four search leaves no facts. Try its smaller
        // parity quotient before starting the complementary refinements.
        if needs_blank_edge && quad.slots.is_none() {
            quad = retain_phase!(QuadPhasePossible::with_phases::<2>(
                instrs, 256, 2, true, 640, 128,
            ));
        }
        let blocks =
            retain_phase!(QuadPhasePossible::from_block_runs(instrs));
        // Different position residues retain genuinely different word
        // correlations. Publish only a closed fixed point, and fold its
        // facts into the existing matcher instead of adding a search check.
        quad = retain_phase!(quad.intersect(
            QuadPhasePossible::with_phases::<3>(
                instrs, 256, 3, true, 640, 256
            ),
        ));
        // Try a short period-five refinement, then a cheaper one-phase
        // summary. The latter can close when residue-specific keys exhaust
        // the budget. Bound both queued work and total expansions.
        quad = retain_phase!(quad.intersect(
            QuadPhasePossible::with_phases::<5>(
                instrs, 128, 5, true, 256, 32
            ),
        ));
        quad = retain_phase!(quad.intersect(
            QuadPhasePossible::with_phases::<1>(
                instrs, 384, 1, true, 0x0400, 64
            ),
        ));
        quad = retain_phase!(
            quad.intersect(QuadPhasePossible::from_run_order(instrs),)
        );
        quad = retain_phase!(quad.intersect(
            QuadPhasePossible::from_write_tags::<2, false>(
                instrs, 128, 256, 64
            ),
        ));
        quad = retain_phase!(quad.intersect(
            QuadPhasePossible::from_write_tags::<3, true>(
                instrs, 512, 0x0500, 128
            ),
        ));
        Some(Self {
            head,
            pair,
            quad,
            run,
            blocks,
        })
    }

    fn compatible(&self, state: State, tape: &Tape) -> bool {
        self.quad.compatible(state, tape)
            && self.pair.compatible(state, tape)
            && self.head.compatible(state, tape)
            && self.run.compatible(state, tape)
            && self.blocks.compatible(state, tape)
    }
}

/// Forward facts and original targets shared across the search passes.
#[expect(clippy::struct_excessive_bools)]
struct BkwPrepared<const s: usize, const c: usize> {
    early_probe_count: usize,
    pair_search: BlockWindowSearch<2>,
    regular_result: OnceCell<Option<usize>>,
    wide_windows: OnceCell<Option<FiveCellWindows>>,
    run_windows: OnceCell<Option<FiveCellWindows>>,
    crossing_contexts: Option<CrossingContexts>,
    // Keep a completed shallow projection only if the wide build missed.
    regular_crossings: Option<CrossingContexts>,
    configs: Configs,
    phase_filters: PhaseFilters<s, c>,
    win_possible: WinPossible<s, c>,
    radius2_possible: Radius2Possible<s, c>,
    side_possible: SidePossible<s, c>,
    side_triple_possible: SideTriplePossible<s, c>,
    joint_side_triple_possible: JointSideTriplePossible<s, c>,
    side_prefix_possible: SidePrefixPossible<s, c>,
    joint_short_possible: JointShortPossible<s, c>,
    joint_side_prefix_possible: JointSidePrefixPossible<s, c>,
    joint_side_word_prefix_possible: JointSideWordPrefixPossible<s, c>,
    blank_side_possible: BlankSidePossible<s, c>,
    color_tail_count: ColorTailCountPossible<s, c>,
    pair_tail_presence: PairTailPresencePossible<s, c>,
    forbid_left: [bool; c],
    forbid_right: [bool; c],
    left_fresh_zero: bool,
    right_fresh_zero: bool,
    left_forced_blank: bool,
    right_forced_blank: bool,
}

// Phase masks describe a finite side segment followed by blank infinity.
// Length codes are 0/1/2/3, even >= 4, odd >= 5. Keeping the boundary and
// length parity is essential: including infinity in the masks loses the
// distinction between clearing a run and stopping inside it.
// Monomorphized relation algebra retains each domain's native bit width.
macro_rules! phase_relation_ops {
    ($bits:ty, $size:expr, $apply:ident,
     $compose:ident, $apply_power:ident, $traverse:ident) => {
        fn $apply(
            relation: &[$bits; $size],
            mut states: $bits,
        ) -> $bits {
            let mut result = 0;
            while states != 0 {
                let index = usize::try_from(states.trailing_zeros())
                    .expect("phase state fits usize");
                states &= states - 1;
                result |= relation[index];
            }
            result
        }
        fn $compose(
            first: [$bits; $size],
            second: [$bits; $size],
        ) -> [$bits; $size] {
            first.map(|states| $apply(&second, states))
        }
        fn $apply_power(
            mut relation: [$bits; $size],
            mut count: usize,
            mut states: $bits,
        ) -> $bits {
            while count != 0 && states != 0 {
                if count & 1 != 0 {
                    states = $apply(&relation, states);
                }
                count >>= 1;
                if count != 0 {
                    relation = $compose(relation, relation);
                }
            }
            states
        }
        // After the first cell, all transitions within a run are identical.
        fn $traverse<const FIRST_COPY: bool>(
            span: &Span,
            mut states: $bits,
            cell: impl Fn(Color, Color) -> [$bits; $size],
            advance: impl Fn(Color, Color, $bits) -> $bits,
        ) -> ($bits, Color) {
            let mut previous = 0;
            for block in span.span.iter() {
                let color = block.color;
                let mut minimum = usize::from(block.count.minimum());
                if FIRST_COPY {
                    states = advance(previous, color, states);
                    previous = color;
                    if states == 0 {
                        return (0, previous);
                    }
                    minimum -= 1;
                    if minimum == 0 && !block.count.is_indef() {
                        continue;
                    }
                }
                let relation = cell(previous, color);
                previous = color;
                states = $apply_power(relation, minimum, states);
                if states == 0 {
                    return (0, previous);
                }
                if block.count.is_indef() {
                    loop {
                        let next = states | $apply(&relation, states);
                        if next == states {
                            break;
                        }
                        states = next;
                    }
                }
            }
            (states, previous)
        }
    };
}

phase_relation_ops!(
    u8,
    8,
    phase_apply,
    phase_compose,
    phase_apply_power,
    phase_traverse
);
phase_relation_ops!(
    u16,
    9,
    edge_phase_apply,
    edge_phase_compose,
    edge_phase_apply_power,
    edge_phase_traverse
);
phase_relation_ops!(
    u64,
    41,
    run_phase_apply,
    run_phase_compose,
    run_phase_apply_power,
    run_phase_traverse
);

// Shared mechanics only: each domain keeps its own representation and budget.
trait PhaseDomain: Copy + Eq + Hash {
    const BLANK: Self;
    fn push_phase(self, color: Color, modulus: u8) -> Option<Self>;
    fn pull_phase(self, modulus: u8, emit: impl FnMut(Color, Self));
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct PhaseNode<D> {
    state: usize,
    scan: usize,
    sides: [D; 2],
}

// Do not expose partial summaries: callers discard their output on failure.
fn explore_phase<const S: usize, const C: usize, D: PhaseDomain>(
    instrs: &BkwInstrs<S, C>,
    budget: usize,
    modulus: u8,
    mut record: impl FnMut(usize, [D; 2]),
) -> bool {
    if budget == 0 {
        return false;
    }
    let initial = PhaseNode {
        state: 0,
        scan: 0,
        sides: [D::BLANK; 2],
    };
    let mut seen = Set::new();
    seen.insert(initial);
    let mut pending = vec![initial];
    while let Some(config) = pending.pop() {
        record(config.state * C + config.scan, config.sides);
        let Some((print, right, state)) =
            instrs.get(config.state, config.scan)
        else {
            continue;
        };
        let pull_side = usize::from(right);
        let push_side = 1 - pull_side;
        let print = Color::try_from(print)
            .expect("instruction color fits Color");
        // Compute once, even when the pull produces several alternatives.
        let Some(pushed) =
            config.sides[push_side].push_phase(print, modulus)
        else {
            return false;
        };
        let mut exhausted = false;
        config.sides[pull_side].pull_phase(
            modulus,
            |scan, remainder| {
                if exhausted {
                    return;
                }
                let mut sides = config.sides;
                sides[pull_side] = remainder;
                sides[push_side] = pushed;
                let next = PhaseNode {
                    state,
                    scan: usize::from(scan),
                    sides,
                };
                if !seen.contains(&next) {
                    if seen.len() == budget {
                        exhausted = true;
                    } else {
                        seen.insert(next);
                        pending.push(next);
                    }
                }
            },
        );
        if exhausted {
            return false;
        }
    }
    true
}

trait PhaseMatch: Copy + Eq + Hash {
    const BUDGET: usize;
    fn limit_budget(budget: usize) -> usize {
        budget
    }
    const UNKNOWN_FAST: bool = false;
    fn matches_phase(self, span: &Span) -> bool;
}

impl PhaseMatch for PhaseSide {
    const BUDGET: usize = PHASE_SIDE_MAX_CONFIGS;
    fn matches_phase(self, span: &Span) -> bool {
        self.matches(span)
    }
}

struct PhaseReach<D, const S: usize, const C: usize> {
    slots: Option<Vec<PhaseSlot<D>>>,
}

impl<D: PhaseDomain + PhaseMatch, const S: usize, const C: usize>
    PhaseReach<D, S, C>
{
    fn from_blank(instrs: &BkwInstrs<S, C>) -> Self {
        Self::with_budget(instrs, D::BUDGET)
    }

    fn with_budget(instrs: &BkwInstrs<S, C>, budget: usize) -> Self {
        let mut slots = vec![Vec::new(); S * C];
        if !explore_phase(
            instrs,
            D::limit_budget(budget),
            0,
            |slot, sides: [D; 2]| slots[slot].push(sides),
        ) {
            return Self { slots: None };
        }
        Self {
            slots: Some(
                slots.into_iter().map(PhaseSlot::new).collect(),
            ),
        }
    }

    fn compatible(&self, state: State, tape: &Tape) -> bool {
        self.slots.as_ref().is_none_or(|slots| {
            slots[usize::from(state) * C + usize::from(tape.scan)]
                .compatible(tape)
        })
    }
}

// Intern sides independently, retaining the original joint witnesses.
struct PhaseSlot<D> {
    sides: [Vec<D>; 2],
    pairs: Vec<[usize; 2]>,
}

impl<D: PhaseMatch> PhaseSlot<D> {
    fn new(alternatives: Vec<[D; 2]>) -> Self {
        let mut sides = [Vec::new(), Vec::new()];
        let mut indices = [Dict::new(), Dict::new()];
        let pairs = alternatives
            .into_iter()
            .map(|pair| {
                core::array::from_fn(|side| {
                    *indices[side].entry(pair[side]).or_insert_with(
                        || {
                            let index = sides[side].len();
                            sides[side].push(pair[side]);
                            index
                        },
                    )
                })
            })
            .collect();
        Self { sides, pairs }
    }

    fn compatible(&self, tape: &Tape) -> bool {
        if D::UNKNOWN_FAST
            && tape.lspan.span.first().is_none()
            && tape.lspan.end == TapeEnd::Unknown
            && tape.rspan.span.first().is_none()
            && tape.rspan.end == TapeEnd::Unknown
        {
            return !self.pairs.is_empty();
        }
        if self.pairs.len() <= 1 {
            return self.pairs.iter().any(|pair| {
                self.sides[LEFT_SIDE][pair[LEFT_SIDE]]
                    .matches_phase(&tape.lspan)
                    && self.sides[RIGHT_SIDE][pair[RIGHT_SIDE]]
                        .matches_phase(&tape.rspan)
            });
        }
        let size =
            self.sides[LEFT_SIDE].len() + self.sides[RIGHT_SIDE].len();
        // Small domains and small head slots avoid heap allocation. Larger
        // head slots retain a dynamically sized cache, never a truncated one.
        if size <= 0x0400 {
            self.compatible_cached(tape, &mut [0; 0x0400])
        } else {
            self.compatible_cached(tape, &mut vec![0; size])
        }
    }

    fn compatible_cached(&self, tape: &Tape, cache: &mut [u8]) -> bool {
        let offset = self.sides[LEFT_SIDE].len();
        self.pairs.iter().any(|pair| {
            let left = pair[LEFT_SIDE];
            if cache[left] == 0 {
                cache[left] = 1 + u8::from(
                    self.sides[LEFT_SIDE][left]
                        .matches_phase(&tape.lspan),
                );
            }
            if cache[left] == 1 {
                return false;
            }
            let right = pair[RIGHT_SIDE];
            let index = offset + right;
            if cache[index] == 0 {
                cache[index] = 1 + u8::from(
                    self.sides[RIGHT_SIDE][right]
                        .matches_phase(&tape.rspan),
                );
            }
            cache[index] == 2
        })
    }
}

impl PhaseDomain for PhaseSide {
    const BLANK: Self = Self::BLANK;
    fn push_phase(self, color: Color, _modulus: u8) -> Option<Self> {
        Some(self.push(color))
    }
    fn pull_phase(self, _modulus: u8, emit: impl FnMut(Color, Self)) {
        self.pull(emit);
    }
}

impl PhaseDomain for HeadPhaseSide {
    const BLANK: Self = Self::BLANK;
    fn push_phase(self, color: Color, _modulus: u8) -> Option<Self> {
        Some(self.push(color))
    }
    fn pull_phase(self, _modulus: u8, emit: impl FnMut(Color, Self)) {
        self.pull(emit);
    }
}

impl PhaseMatch for HeadPhaseSide {
    const BUDGET: usize = PHASE_SIDE_MAX_CONFIGS;
    fn matches_phase(self, span: &Span) -> bool {
        self.matches(span)
    }
}

impl PhaseDomain for PairPhaseSide {
    const BLANK: Self = Self::BLANK;
    fn push_phase(self, color: Color, _modulus: u8) -> Option<Self> {
        (usize::from(color) < PAIR_PHASE_COLORS)
            .then(|| self.push(color))
    }
    fn pull_phase(self, _modulus: u8, emit: impl FnMut(Color, Self)) {
        self.pull(emit);
    }
}

impl PhaseMatch for PairPhaseSide {
    const BUDGET: usize = PAIR_PHASE_MAX_CONFIGS;
    fn matches_phase(self, span: &Span) -> bool {
        self.matches(span)
    }
}

impl<const MIN: u8, const MAX: u8> PhaseDomain
    for RunPhaseSide<MIN, MAX>
{
    const BLANK: Self = Self::BLANK;
    fn push_phase(self, color: Color, _modulus: u8) -> Option<Self> {
        self.push(color)
    }
    fn pull_phase(self, _modulus: u8, emit: impl FnMut(Color, Self)) {
        self.pull(emit);
    }
}

impl<const MIN: u8, const MAX: u8> PhaseMatch
    for RunPhaseSide<MIN, MAX>
{
    fn limit_budget(budget: usize) -> usize {
        budget.min(Self::BUDGET)
    }
    const BUDGET: usize = RUN_PHASE_MAX_CONFIGS;
    const UNKNOWN_FAST: bool = true;
    fn matches_phase(self, span: &Span) -> bool {
        self.matches(span)
    }
}

impl<const P: usize> PhaseDomain for QuadPhaseSide<P> {
    const BLANK: Self = Self::BLANK;
    fn push_phase(self, color: Color, modulus: u8) -> Option<Self> {
        (usize::from(color) < QUAD_PHASE_COLORS)
            .then(|| self.push(color, modulus))
    }
    fn pull_phase(self, modulus: u8, emit: impl FnMut(Color, Self)) {
        self.pull(modulus, emit);
    }
}

const PHASE_SIDE_MAX_CONFIGS: usize = 0x2000;
const PHASE_SIDE_NEXT: [u8; 6] = [1, 2, 3, 4, 5, 4];

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct PhaseSide {
    len: u8,
    colors: [u64; 2],
}

impl PhaseSide {
    const BLANK: Self = Self {
        len: 0,
        colors: [0; 2],
    };

    const fn normalized(mut self) -> Self {
        if self.len == 0 {
            return Self::BLANK;
        }
        if self.len == 1 {
            self.colors[1] = 0;
        }
        if self.colors[0] | self.colors[1] == 1 {
            Self::BLANK
        } else {
            self
        }
    }

    fn push(self, color: Color) -> Self {
        Self {
            len: PHASE_SIDE_NEXT[usize::from(self.len)],
            colors: [self.colors[1] | (1_u64 << color), self.colors[0]],
        }
        .normalized()
    }

    fn pull(self, mut emit: impl FnMut(Color, Self)) {
        if self.len == 0 {
            emit(0, self);
            return;
        }
        let lengths: &[u8] = match self.len {
            1 => &[0],
            2 => &[1],
            3 => &[2],
            4 => &[3, 5],
            5 => &[4],
            _ => unreachable!("phase length code"),
        };
        let mut colors = self.colors[0];
        while colors != 0 {
            let color = Color::try_from(colors.trailing_zeros())
                .expect("phase color fits Color");
            colors &= colors - 1;
            for &len in lengths {
                emit(
                    color,
                    Self {
                        len,
                        colors: [self.colors[1], self.colors[0]],
                    }
                    .normalized(),
                );
            }
        }
    }

    // Seven-state language matcher: states 0..5 count cells consumed in the
    // finite segment; state 6 has entered its blank tail. The two saturated
    // counters preserve parity. This automaton is local to ONE side summary,
    // not a product of the existing forward domains. Array slot 7 is reserved
    // for the optional exact nearest cell.
    fn cell_relation(self, color: Color) -> [u8; 8] {
        let mut relation = [0; 8];
        for (position, out) in relation[..6].iter_mut().enumerate() {
            if (self.len >= 4 || position < usize::from(self.len))
                && self.colors[position % 2] & (1_u64 << color) != 0
            {
                *out |= 1_u8 << PHASE_SIDE_NEXT[position];
            }
            if color == 0 && position == usize::from(self.len) {
                *out |= 1 << 6;
            }
        }
        if color == 0 {
            relation[6] = 1 << 6;
        }
        relation
    }

    fn matches(self, span: &Span) -> bool {
        phase_matches(span, 1, (1 << self.len) | (1 << 6), |color| {
            self.cell_relation(color)
        })
    }
}

fn phase_matches(
    span: &Span,
    mut states: u8,
    accepting: u8,
    cell_relation: impl Fn(Color) -> [u8; 8],
) -> bool {
    (states, _) = phase_traverse::<false>(
        span,
        states,
        |_, color| cell_relation(color),
        |_, color, states| phase_apply(&cell_relation(color), states),
    );
    if states == 0 {
        return false;
    }

    if span.end == TapeEnd::Unknown {
        // Every reachable matcher state has a finite completion.
        return states != 0;
    }
    let zeros = cell_relation(0);
    loop {
        // The finite segment can end here, or has already ended. All
        // remaining concrete cells must be zero for a blank-ended span.
        if states & accepting != 0 {
            return true;
        }
        let next = states | phase_apply(&zeros, states);
        if next == states {
            return false;
        }
        states = next;
    }
}

type PhaseTailPossible<const S: usize, const C: usize> =
    PhaseReach<PhaseSide, S, C>;

// An exact nearest cell and a phase summary of the remaining finite side.
// Even the blank side has an exact zero cell; its tail is blank infinity.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct HeadPhaseSide {
    head: Color,
    tail: PhaseSide,
}

impl HeadPhaseSide {
    const BLANK: Self = Self {
        head: 0,
        tail: PhaseSide::BLANK,
    };

    fn push(self, color: Color) -> Self {
        Self {
            head: color,
            tail: self.tail.push(self.head),
        }
    }

    fn pull(self, mut emit: impl FnMut(Color, Self)) {
        self.tail
            .pull(|head, tail| emit(self.head, Self { head, tail }));
    }

    fn matches(self, span: &Span) -> bool {
        if !span.matches_color(self.head) {
            return false;
        }
        if span.span.first().is_none() {
            return span.end == TapeEnd::Unknown
                || self.tail.len == 0
                || (self.tail.colors[0] & 1 != 0
                    && (self.tail.len == 1
                        || self.tail.colors[1] & 1 != 0));
        }

        // State 7 consumes the exact cell, then enters the tail automaton.
        phase_matches(
            span,
            1 << 7,
            (1 << self.tail.len) | (1 << 6),
            |color| {
                let mut relation = self.tail.cell_relation(color);
                if color == self.head {
                    relation[7] = 1;
                }
                relation
            },
        )
    }
}

// Intern each side independently, but keep the original pairs: compatibility
// must still be witnessed by a single reachable joint alternative.

enum PhasePossible<const S: usize, const C: usize> {
    Head(PhaseReach<HeadPhaseSide, S, C>),
    Tail(PhaseTailPossible<S, C>),
}

impl<const S: usize, const C: usize> PhasePossible<S, C> {
    fn from_blank(instrs: &BkwInstrs<S, C>) -> Self {
        Self::with_head_budget(instrs, PHASE_SIDE_MAX_CONFIGS)
    }

    fn with_head_budget(
        instrs: &BkwInstrs<S, C>,
        budget: usize,
    ) -> Self {
        let head = PhaseReach::with_budget(instrs, budget);
        if head.slots.is_some() {
            Self::Head(head)
        } else {
            Self::Tail(PhaseTailPossible::from_blank(instrs))
        }
    }

    fn compatible(&self, state: State, tape: &Tape) -> bool {
        match self {
            Self::Tail(fallback) => fallback.compatible(state, tape),
            Self::Head(head) => head.compatible(state, tape),
        }
    }
}

// Oriented adjacent pairs, indexed by the parity of their nearer endpoint.
// The finite segment ends at an exact nonblank color. Its length is exact
// below four and otherwise retained modulo four. This prevents an interior
// zero from becoming a fictitious blank edge after a sweep.
// Eight actual colors fit in each u64; unused generic dimensions do not
// disable the analysis. A reachable write outside this range disables it.
const PAIR_PHASE_MAX_CONFIGS: usize = 512;
const PAIR_PHASE_COLORS: usize = 8;
const PAIR_PHASE_NEXT: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 4];

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct PairPhaseSide {
    len: u8,
    head: Color,
    last: Color,
    pairs: [u64; 2],
}

impl PairPhaseSide {
    const BLANK: Self = Self {
        len: 0,
        head: 0,
        last: 0,
        pairs: [0; 2],
    };

    fn normalized(mut self) -> Option<Self> {
        if self.len == 0 {
            return Some(Self::BLANK);
        }
        debug_assert_ne!(self.last, 0);
        if self.len == 1 {
            if self.head != self.last {
                return None;
            }
            self.pairs = [0; 2];
        } else if self.len == 2 {
            let edge = 1_u64
                << (PAIR_PHASE_COLORS * usize::from(self.head)
                    + usize::from(self.last));
            if self.pairs[0] & edge == 0 {
                return None;
            }
            self.pairs = [edge, 0];
        }
        Some(self)
    }

    fn push(self, color: Color) -> Self {
        if self.len == 0 {
            return if color == 0 {
                Self::BLANK
            } else {
                Self {
                    len: 1,
                    head: color,
                    last: color,
                    pairs: [0; 2],
                }
            };
        }
        let boundary = 1_u64
            << (PAIR_PHASE_COLORS * usize::from(color)
                + usize::from(self.head));
        Self {
            len: PAIR_PHASE_NEXT[usize::from(self.len)],
            head: color,
            last: self.last,
            pairs: [self.pairs[1] | boundary, self.pairs[0]],
        }
    }

    fn pull(self, mut emit: impl FnMut(Color, Self)) {
        if self.len <= 1 {
            emit(self.head, Self::BLANK);
            return;
        }
        let lengths: &[u8] = match self.len {
            2 => &[1],
            3 => &[2],
            4 => &[3, 7],
            5 => &[4],
            6 => &[5],
            7 => &[6],
            _ => unreachable!("pair phase length code"),
        };
        let mut successors = (self.pairs[0]
            >> (PAIR_PHASE_COLORS * usize::from(self.head)))
            & 0xff;
        while successors != 0 {
            let head = Color::try_from(successors.trailing_zeros())
                .expect("pair phase color fits Color");
            successors &= successors - 1;
            for &len in lengths {
                if let Some(remainder) = (Self {
                    len,
                    head,
                    last: self.last,
                    pairs: [self.pairs[1], self.pairs[0]],
                })
                .normalized()
                {
                    emit(self.head, remainder);
                }
            }
        }
    }

    fn cell_relation(self, previous: Color, color: Color) -> [u16; 9] {
        let mut relation = [0; 9];
        if usize::from(color) >= PAIR_PHASE_COLORS {
            return relation;
        }
        for (position, out) in relation[..8].iter_mut().enumerate() {
            let allowed = if position == 0 {
                color == self.head
            } else {
                self.pairs[(position - 1) % 2]
                    & (1_u64
                        << (PAIR_PHASE_COLORS * usize::from(previous)
                            + usize::from(color)))
                    != 0
            };
            if (self.len >= 4 || position < usize::from(self.len))
                && allowed
            {
                *out |= 1 << PAIR_PHASE_NEXT[position];
            }
            if color == 0
                && position == usize::from(self.len)
                && (self.len == 0 || previous == self.last)
            {
                *out |= 1 << 8;
            }
        }
        if color == 0 {
            relation[8] = 1 << 8;
        }
        relation
    }

    fn matches(self, span: &Span) -> bool {
        if !span.matches_color(self.head) {
            return false;
        }
        if span.span.first().is_none() {
            return span.end == TapeEnd::Unknown || self.len == 0;
        }
        let (states, previous) = edge_phase_traverse::<true>(
            span,
            1,
            |previous, color| self.cell_relation(previous, color),
            |previous, color, states| {
                edge_phase_apply(
                    &self.cell_relation(previous, color),
                    states,
                )
            },
        );
        if states == 0 {
            return false;
        }
        if span.end == TapeEnd::Unknown {
            // Some pair paths may have no finite completion. Keeping them is
            // conservative; only an empty matcher state proves incompatibility.
            return true;
        }
        // No unconsumed nonblank endpoint can fit in the implicit zero tail.
        // Unlike the unanchored domain, no trailing-zero closure is needed.
        let boundary = if self.len == 0 || previous == self.last {
            1 << self.len
        } else {
            0
        };
        states & (boundary | (1 << 8)) != 0
    }
}

type PairPhasePossible<const S: usize, const C: usize> =
    PhaseReach<PairPhaseSide, S, C>;

// Shared forward run filter: preserve the entire sequence of equal-color runs.
// MIN=3 keeps exact counts 1/2, then parity (the original domain).
// MIN=2 keeps exact count 1, then residues modulo three. Both use codes
// through 4 and the same five matcher positions; no larger bitsets.
// Unlike cell windows, this keeps an arbitrarily long uniform barrier intact.
// Both sides remain in the same configuration; no independent-side join.
const RUN_PHASE_MAX_CONFIGS: usize = 512;
const RUN_PHASE_MAX_RUNS: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct RunPhaseSide<const MIN: u8 = 3, const MAX: u8 = 4> {
    runs: [(Color, u8); RUN_PHASE_MAX_RUNS],
    len: usize,
}

impl<const MIN: u8, const MAX: u8> RunPhaseSide<MIN, MAX> {
    const BLANK: Self = Self {
        runs: [(0, 0); RUN_PHASE_MAX_RUNS],
        len: 0,
    };

    fn push(mut self, color: Color) -> Option<Self> {
        if self.len == 0 && color == 0 {
            return Some(self);
        }
        if self.len != 0 && self.runs[0].0 == color {
            let count = &mut self.runs[0].1;
            *count = if *count == MAX { MIN } else { *count + 1 };
        } else {
            if self.len == RUN_PHASE_MAX_RUNS {
                return None;
            }
            self.runs.copy_within(..self.len, 1);
            self.runs[0] = (color, 1);
            self.len += 1;
        }
        Some(self)
    }

    fn pull(mut self, mut emit: impl FnMut(Color, Self)) {
        if self.len == 0 {
            emit(0, self);
            return;
        }
        let (color, count) = self.runs[0];
        if count == 1 {
            self.runs.copy_within(1..self.len, 0);
            self.len -= 1;
            self.runs[self.len] = (0, 0);
            emit(color, self);
        } else {
            self.runs[0].1 = count - 1;
            emit(color, self);
            if count == MIN {
                self.runs[0].1 = MAX;
                emit(color, self);
            }
        }
    }
}

// Preserve parity facts and add a small complementary residue summary only
// after the existing phase filters have failed to discharge every target.
struct RunPhasePossible<const S: usize, const C: usize> {
    parity: PhaseReach<RunPhaseSide, S, C>,
    mod_three: Option<PhaseReach<RunPhaseSide<2>, S, C>>,
}

impl<const S: usize, const C: usize> RunPhasePossible<S, C> {
    fn from_blank(instrs: &BkwInstrs<S, C>) -> Self {
        Self {
            parity: PhaseReach::from_blank(instrs),
            mod_three: None,
        }
    }

    fn refine(&mut self, instrs: &BkwInstrs<S, C>) {
        let possible = PhaseReach::with_budget(instrs, 256);
        if possible.slots.is_some() {
            self.mod_three = Some(possible);
        }
    }

    fn compatible(&self, state: State, tape: &Tape) -> bool {
        self.parity.compatible(state, tape)
            && self
                .mod_three
                .as_ref()
                .is_none_or(|possible| possible.compatible(state, tape))
    }
}

// Five positions per run: exact consumed counts below MIN, then residues.
// Accepting a count also activates the next run's start. The final state
// consumes the infinite blank tail. Forty-one bits cover eight whole runs.
const RUN_PHASE_STATES: usize = 5 * RUN_PHASE_MAX_RUNS + 1;
type RunPhaseRelation = [u64; RUN_PHASE_STATES];

#[expect(clippy::multiple_inherent_impl)]
impl<const MIN: u8, const MAX: u8> RunPhaseSide<MIN, MAX> {
    fn advance(self, color: Color, mut states: u64) -> u64 {
        let mut out = 0;
        while states != 0 {
            let index = usize::try_from(states.trailing_zeros())
                .expect("run state fits usize");
            states &= states - 1;
            let run = index / 5;
            if run == self.len {
                if color == 0 {
                    out |= 1 << index;
                }
                continue;
            }
            let (run_color, count) = self.runs[run];
            if color != run_color {
                continue;
            }
            let position = index % 5;
            if position > usize::from(MAX) {
                continue;
            }
            let next = if position == usize::from(MAX) {
                usize::from(MIN)
            } else {
                position + 1
            };
            if count < MIN && next > usize::from(count) {
                continue;
            }
            if next == usize::from(count) {
                out |= 1 << (5 * (run + 1));
            }
            if count >= MIN || next < usize::from(count) {
                out |= 1 << (5 * run + next);
            }
        }
        out
    }

    fn cell_relation(self, color: Color) -> RunPhaseRelation {
        let mut relation = [0; RUN_PHASE_STATES];
        for (index, &(run_color, count)) in
            self.runs[..self.len].iter().enumerate()
        {
            if color != run_color {
                continue;
            }
            for position in 0..=usize::from(MAX) {
                let next = if position == usize::from(MAX) {
                    usize::from(MIN)
                } else {
                    position + 1
                };
                if count < MIN && next > usize::from(count) {
                    continue;
                }
                #[expect(clippy::disallowed_names)]
                let row = &mut relation[5 * index + position];
                if next == usize::from(count) {
                    *row |= 1 << (5 * (index + 1));
                }
                if count >= MIN || next < usize::from(count) {
                    *row |= 1 << (5 * index + next);
                }
            }
        }
        if color == 0 {
            relation[5 * self.len] = 1 << (5 * self.len);
        }
        relation
    }

    fn matches(self, span: &Span) -> bool {
        if span.span.first().is_none() {
            return span.end == TapeEnd::Unknown || self.len == 0;
        }
        let head = if self.len == 0 { 0 } else { self.runs[0].0 };
        if !span.matches_color(head) {
            return false;
        }
        if span.end == TapeEnd::Blanks && span.blank() {
            return self.len == 0;
        }
        let (states, _) = run_phase_traverse::<true>(
            span,
            1,
            |_, color| self.cell_relation(color),
            |_, color, states| self.advance(color, states),
        );
        if states == 0 {
            return false;
        }
        span.end == TapeEnd::Unknown
            || states & (1 << (5 * self.len)) != 0
    }
}

// Pair consecutive cells before run compression. A single buffered cell
// preserves alignment; the rest is a stack of equal two-cell blocks.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct BlockRunSide {
    buffer: Option<Color>,
    blocks: RunPhaseSide<2, 3>,
}

impl PhaseDomain for BlockRunSide {
    const BLANK: Self = Self {
        buffer: None,
        blocks: RunPhaseSide::BLANK,
    };

    fn push_phase(self, color: Color, _modulus: u8) -> Option<Self> {
        if usize::from(color) >= QUAD_PHASE_COLORS {
            return None;
        }
        if let Some(previous) = self.buffer {
            let code = Color::try_from(
                4 * usize::from(color) + usize::from(previous),
            )
            .expect("two-cell block fits Color");
            Some(Self {
                buffer: None,
                blocks: self.blocks.push(code)?,
            })
        } else if color == 0 && self.blocks.len == 0 {
            Some(Self::BLANK)
        } else {
            Some(Self {
                buffer: Some(color),
                ..self
            })
        }
    }

    fn pull_phase(
        self,
        _modulus: u8,
        mut emit: impl FnMut(Color, Self),
    ) {
        if let Some(color) = self.buffer {
            emit(
                color,
                Self {
                    buffer: None,
                    ..self
                },
            );
        } else {
            self.blocks.pull(|code, blocks| {
                let far = code % 4;
                let buffer =
                    (far != 0 || blocks.len != 0).then_some(far);
                emit(code / 4, Self { buffer, blocks });
            });
        }
    }
}

impl BlockRunSide {
    const fn blank(self) -> bool {
        self.buffer.is_none() && self.blocks.len == 0
    }

    const fn prefix(self) -> [Color; 3] {
        let code = if self.blocks.len == 0 {
            0
        } else {
            self.blocks.runs[0].0
        };
        if let Some(color) = self.buffer {
            [color, code / 4, code % 4]
        } else {
            let next = if self.blocks.len == 0 {
                0
            } else if self.blocks.runs[0].1 >= 2 {
                code / 4
            } else if self.blocks.len > 1 {
                self.blocks.runs[1].0 / 4
            } else {
                0
            };
            [code / 4, code % 4, next]
        }
    }
}

// Four-cell words retain correlations that independent adjacent pairs lose.
// The exact first three cells and last nonblank cell anchor the finite side;
// length is exact below four and otherwise retains the selected residue. Each phase
// has four u64 rows: the first color selects the row, the remaining three
// select a bit. Only actual reachable writes >= 4 disable this domain.
const QUAD_PHASE_MAX_CONFIGS: usize = 512;
const QUAD_PHASE_COLORS: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct QuadPhaseSide<const P: usize = 2> {
    len: u8,
    prefix: [Color; 3],
    last: Color,
    words: [[u64; 4]; P],
}

impl<const P: usize> QuadPhaseSide<P> {
    const BLANK: Self = Self {
        len: 0,
        prefix: [0; 3],
        last: 0,
        words: [[0; 4]; P],
    };

    fn normalized(mut self) -> Option<Self> {
        if self.len == 0 {
            return Some(Self::BLANK);
        }
        debug_assert_ne!(self.last, 0);
        if self.len < 4 {
            let len = usize::from(self.len);
            if self.prefix[len - 1] != self.last {
                return None;
            }
            self.prefix[len..].fill(0);
            self.words = [[0; 4]; P];
        }
        Some(self)
    }

    fn push(self, color: Color, modulus: u8) -> Self {
        if self.len == 0 {
            return if color == 0 {
                Self::BLANK
            } else {
                Self {
                    len: 1,
                    prefix: [color, 0, 0],
                    last: color,
                    words: [[0; 4]; P],
                }
            };
        }
        let mut words = self.words;
        words.rotate_right(1);
        if self.len >= 3 {
            let bit = 16 * usize::from(self.prefix[0])
                + 4 * usize::from(self.prefix[1])
                + usize::from(self.prefix[2]);
            words[0][usize::from(color)] |= 1_u64 << bit;
        }
        Self {
            len: if self.len == 3 + modulus {
                4
            } else {
                self.len + 1
            },
            prefix: [color, self.prefix[0], self.prefix[1]],
            last: self.last,
            words,
        }
    }

    fn pull(self, modulus: u8, mut emit: impl FnMut(Color, Self)) {
        let head = self.prefix[0];
        if self.len <= 1 {
            emit(head, Self::BLANK);
            return;
        }
        if self.len < 4 {
            emit(
                head,
                Self {
                    len: self.len - 1,
                    prefix: [self.prefix[1], self.prefix[2], 0],
                    last: self.last,
                    words: [[0; 4]; P],
                },
            );
            return;
        }
        let mut words = self.words;
        words.rotate_left(1);
        let lengths = if self.len == 4 {
            [3, 3 + modulus]
        } else {
            [self.len - 1; 2]
        };
        let lengths = &lengths[..if self.len == 4 { 2 } else { 1 }];
        let shift = 16 * usize::from(self.prefix[1])
            + 4 * usize::from(self.prefix[2]);
        let mut successors =
            (self.words[0][usize::from(head)] >> shift) & 0xf;
        while successors != 0 {
            let color = Color::try_from(successors.trailing_zeros())
                .expect("quad phase color fits Color");
            successors &= successors - 1;
            for &len in lengths {
                if let Some(remainder) = (Self {
                    len,
                    prefix: [self.prefix[1], self.prefix[2], color],
                    last: self.last,
                    words,
                })
                .normalized()
                {
                    emit(head, remainder);
                }
            }
        }
    }
}

struct QuadPhasePossible<const S: usize, const C: usize> {
    // For each slot and blank-side requirement, retain exact adjacent color
    // pairs. Both neighbors and the blank requirements must have a common
    // reachable witness. Partial fixed points are never retained.
    slots: Option<Vec<[u16; 4]>>,
    // Packed exact prefixes: left 6 bits, right 6 bits, joint blank flags 2.
    // Each configuration can contribute several prefix pairs before deduplication.
    prefixes: Option<Vec<Vec<u16>>>,
}

// Each domain chooses what stays exact in a merge key. Publish no facts
// until the shared bounded worklist reaches a closed fixed point.
trait PhaseMerge: PhaseDomain {
    const STACK: bool = false;
    fn read_phase(color: usize) -> usize {
        color
    }
    fn write_phase(_state: usize, _read: usize, color: Color) -> Color {
        color
    }
    fn merge_key(self) -> Self;
    fn merge_phase(&mut self, other: Self);
}

impl<const P: usize> PhaseMerge for QuadPhaseSide<P> {
    fn merge_key(mut self) -> Self {
        self.words = [[0; 4]; P];
        self
    }

    fn merge_phase(&mut self, other: Self) {
        for (target, source) in self.words.iter_mut().zip(other.words) {
            for (target, source) in target.iter_mut().zip(source) {
                *target |= source;
            }
        }
    }
}

// Binary write tags distinguish either initial-state writes or writes
// over a nonblank cell. Tag 2 projects back to color 1; zero stays untagged,
// so both variants preserve the original meaning of blank-side facts.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct WriteTagSide<const P: usize, const INITIAL: bool>(
    QuadPhaseSide<P>,
);

impl<const P: usize, const INITIAL: bool> PhaseDomain
    for WriteTagSide<P, INITIAL>
{
    const BLANK: Self = Self(QuadPhaseSide::<P>::BLANK);

    fn push_phase(self, color: Color, modulus: u8) -> Option<Self> {
        self.0.push_phase(color, modulus).map(Self)
    }

    fn pull_phase(
        self,
        modulus: u8,
        mut emit: impl FnMut(Color, Self),
    ) {
        self.0
            .pull_phase(modulus, |color, side| emit(color, Self(side)));
    }
}

impl<const P: usize, const INITIAL: bool> PhaseMerge
    for WriteTagSide<P, INITIAL>
{
    const STACK: bool = true;
    fn read_phase(color: usize) -> usize {
        if color == 2 { 1 } else { color }
    }
    fn write_phase(state: usize, read: usize, color: Color) -> Color {
        let tagged = if INITIAL { state == 0 } else { read != 0 };
        if tagged && color == 1 { 2 } else { color }
    }
    fn merge_key(self) -> Self {
        Self(self.0.merge_key())
    }
    fn merge_phase(&mut self, other: Self) {
        self.0.merge_phase(other.0);
    }
}

// Two exact near run tokens and the far token anchor a language of run
// adjacencies. A token is 3 * color + count, where count is 1 or >= 2.
// The run length is exact below three and otherwise means at least three.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct RunOrderSide {
    len: u8,
    prefix: [Color; 2],
    last: Color,
    pairs: [u16; 12],
}

impl RunOrderSide {
    fn with_head(mut self, token: Color) -> Self {
        self.prefix[0] = token;
        if self.len == 1 {
            self.last = token;
        } else {
            self.pairs[usize::from(token)] |= 1 << self.prefix[1];
        }
        self
    }

    fn prefixes(self, mut emit: impl FnMut([Color; 3])) {
        if self.len == 0 {
            emit([0; 3]);
            return;
        }
        let head = self.prefix[0] / 3;
        let second = if self.len == 1 { 0 } else { self.prefix[1] / 3 };
        if self.prefix[0] % 3 == 2 {
            emit([head, head, second]);
            emit([head; 3]);
        } else if self.len == 1 {
            emit([head, 0, 0]);
        } else if self.prefix[1] % 3 == 2 {
            emit([head, second, second]);
        } else if self.len == 2 {
            emit([head, second, 0]);
        } else {
            let mut tails = self.pairs[usize::from(self.prefix[1])];
            while tails != 0 {
                let token = Color::try_from(tails.trailing_zeros())
                    .expect("run token fits Color");
                tails &= tails - 1;
                emit([head, second, token / 3]);
            }
        }
    }
}

impl PhaseDomain for RunOrderSide {
    const BLANK: Self = Self {
        len: 0,
        prefix: [0; 2],
        last: 0,
        pairs: [0; 12],
    };

    fn push_phase(
        mut self,
        color: Color,
        _modulus: u8,
    ) -> Option<Self> {
        if usize::from(color) >= QUAD_PHASE_COLORS {
            return None;
        }
        if self.len == 0 {
            if color != 0 {
                self.len = 1;
                self.prefix[0] = 3 * color + 1;
                self.last = self.prefix[0];
            }
            return Some(self);
        }
        if self.prefix[0] / 3 == color {
            return Some(self.with_head(3 * color + 2));
        }
        let token = 3 * color + 1;
        self.pairs[usize::from(token)] |= 1 << self.prefix[0];
        self.prefix = [token, self.prefix[0]];
        self.len = (self.len + 1).min(3);
        Some(self)
    }

    fn pull_phase(
        self,
        _modulus: u8,
        mut emit: impl FnMut(Color, Self),
    ) {
        if self.len == 0 {
            emit(0, self);
            return;
        }
        let head = self.prefix[0] / 3;
        if self.prefix[0] % 3 == 2 {
            emit(head, self.with_head(3 * head + 1));
            emit(head, self);
        } else if self.len == 1 {
            emit(head, Self::BLANK);
        } else if self.len == 2 {
            emit(
                head,
                Self {
                    len: 1,
                    prefix: [self.prefix[1], 0],
                    last: self.last,
                    pairs: [0; 12],
                },
            );
        } else {
            let first = self.prefix[1];
            let mut tails = self.pairs[usize::from(first)];
            while tails != 0 {
                let next = Color::try_from(tails.trailing_zeros())
                    .expect("run token fits Color");
                tails &= tails - 1;
                if next == self.last {
                    let mut pairs = [0; 12];
                    pairs[usize::from(first)] = 1 << next;
                    emit(
                        head,
                        Self {
                            len: 2,
                            prefix: [first, next],
                            pairs,
                            ..self
                        },
                    );
                }
                emit(
                    head,
                    Self {
                        prefix: [first, next],
                        ..self
                    },
                );
            }
        }
    }
}

impl PhaseMerge for RunOrderSide {
    const STACK: bool = true;

    fn merge_key(mut self) -> Self {
        self.pairs = [0; 12];
        self
    }

    fn merge_phase(&mut self, other: Self) {
        for (target, source) in self.pairs.iter_mut().zip(other.pairs) {
            *target |= source;
        }
    }
}

fn explore_merged_phase<
    const S: usize,
    const C: usize,
    D: PhaseMerge,
>(
    instrs: &BkwInstrs<S, C>,
    modulus: u8,
    budget: usize,
    work_budget: usize,
    frontier_budget: usize,
    mut record: impl FnMut(usize, [D; 2]),
) -> bool {
    let initial = PhaseNode {
        state: 0,
        scan: 0,
        sides: [D::BLANK; 2],
    };
    let mut indices = Dict::new();
    indices.insert(
        PhaseNode {
            sides: initial.sides.map(D::merge_key),
            ..initial
        },
        0,
    );
    let mut configs = vec![initial];
    let mut queued = vec![true];
    let mut pending = std::collections::VecDeque::from([0]);
    let mut expansions = 0;
    while let Some(index) = if D::STACK {
        pending.pop_back()
    } else {
        pending.pop_front()
    } {
        // The current item has already been popped from the queue.
        if expansions == work_budget || pending.len() >= frontier_budget
        {
            return false;
        }
        expansions += 1;
        queued[index] = false;
        let config = configs[index];
        let Some((print, right, state)) =
            instrs.get(config.state, D::read_phase(config.scan))
        else {
            continue;
        };
        let pull_side = usize::from(right);
        let push_side = 1 - pull_side;
        let print = D::write_phase(
            config.state,
            D::read_phase(config.scan),
            Color::try_from(print)
                .expect("instruction color fits Color"),
        );
        let Some(pushed) =
            config.sides[push_side].push_phase(print, modulus)
        else {
            return false;
        };
        let mut exhausted = false;
        config.sides[pull_side].pull_phase(
            modulus,
            |scan, remainder| {
                if exhausted {
                    return;
                }
                let mut sides = config.sides;
                sides[pull_side] = remainder;
                sides[push_side] = pushed;
                let next = PhaseNode {
                    state,
                    scan: usize::from(scan),
                    sides,
                };
                let key = PhaseNode {
                    sides: next.sides.map(D::merge_key),
                    ..next
                };
                if let Some(&index) = indices.get(&key) {
                    let old = configs[index].sides;
                    for (target, source) in
                        configs[index].sides.iter_mut().zip(sides)
                    {
                        target.merge_phase(source);
                    }
                    if configs[index].sides != old && !queued[index] {
                        pending.push_back(index);
                        queued[index] = true;
                    }
                } else if configs.len() == budget {
                    exhausted = true;
                } else {
                    let index = configs.len();
                    indices.insert(key, index);
                    configs.push(next);
                    queued.push(true);
                    pending.push_back(index);
                }
            },
        );
        if exhausted {
            return false;
        }
    }
    // Only publish a closed fixed point. Reaching either bound disables
    // the whole refinement, never just the unprocessed successors.
    for config in configs {
        record(
            config.state * C + D::read_phase(config.scan),
            config.sides,
        );
    }
    true
}

impl<const S: usize, const C: usize> QuadPhasePossible<S, C> {
    fn intersect(mut self, other: Self) -> Self {
        let Some(other_slots) = other.slots else {
            return self;
        };
        let Some(slots) = &mut self.slots else {
            return Self {
                slots: Some(other_slots),
                prefixes: other.prefixes,
            };
        };
        for (left, right) in slots.iter_mut().zip(other_slots) {
            for (mask, other_mask) in left.iter_mut().zip(right) {
                *mask &= other_mask;
            }
        }
        match (&mut self.prefixes, other.prefixes) {
            (Some(prefixes), Some(other_prefixes)) => {
                for ((left, right), masks) in
                    prefixes.iter_mut().zip(other_prefixes).zip(slots)
                {
                    // Both sorted tables describe the same concrete prefix
                    // and actual blank flags. Keep a common witness, rather
                    // than matching two unrelated witnesses during search.
                    let mut next = 0;
                    left.retain(|packed| {
                        while next < right.len()
                            && right[next] < *packed
                        {
                            next += 1;
                        }
                        next < right.len() && right[next] == *packed
                    });
                    let mut common = [0_u16; 4];
                    for &packed in left.iter() {
                        let blanks = usize::from(packed >> 12);
                        let neighbors = 4 * ((packed >> 4) & 3)
                            + ((packed >> 10) & 3);
                        for (required, mask) in
                            common.iter_mut().enumerate()
                        {
                            if required & blanks == required {
                                *mask |= 1 << neighbors;
                            }
                        }
                    }
                    for (mask, common_mask) in
                        masks.iter_mut().zip(common)
                    {
                        *mask &= common_mask;
                    }
                }
            },
            (prefixes @ None, other_prefixes) => {
                *prefixes = other_prefixes;
            },
            _ => (),
        }
        self
    }

    fn record_prefixes(
        slots: &mut [[u16; 4]],
        prefixes: &mut [Vec<u16>],
        slot: usize,
        heads: [[Color; 3]; 2],
        blanks: u8,
    ) {
        let codes = heads.map(|prefix| {
            prefix.into_iter().fold(0_usize, |code, color| {
                QUAD_PHASE_COLORS * code + usize::from(color)
            })
        });
        let packed = codes[LEFT_SIDE]
            | (codes[RIGHT_SIDE] << 6)
            | (usize::from(blanks) << 12);
        prefixes[slot].push(
            u16::try_from(packed).expect("quad prefix pair fits u16"),
        );
        let neighbors = QUAD_PHASE_COLORS
            * usize::from(heads[LEFT_SIDE][0])
            + usize::from(heads[RIGHT_SIDE][0]);
        for required in 0..4_u8 {
            if required & blanks == required {
                slots[slot][usize::from(required)] |= 1 << neighbors;
            }
        }
    }

    fn from_write_tags<const P: usize, const INITIAL: bool>(
        instrs: &BkwInstrs<S, C>,
        budget: usize,
        work_budget: usize,
        frontier_budget: usize,
    ) -> Self {
        // Check actual instructions, not padded generic dimensions. Tag 2
        // must never alias a real symbol, even in an unreachable instruction.
        #[expect(clippy::disallowed_names)]
        if instrs.instrs.iter().any(|row| {
            row.iter().enumerate().any(|(read, instr)| {
                instr.is_some_and(|(print, _, _)| {
                    read >= 2 || print >= 2
                })
            })
        }) {
            return Self {
                slots: None,
                prefixes: None,
            };
        }
        let mut slots = vec![[0; 4]; S * C];
        let mut prefixes = vec![Vec::new(); S * C];
        let modulus =
            u8::try_from(P).expect("word phase period fits u8");
        if !explore_merged_phase(
            instrs,
            modulus,
            budget,
            work_budget,
            frontier_budget,
            |slot: usize, sides: [WriteTagSide<P, INITIAL>; 2]| {
                let blanks = u8::from(sides[LEFT_SIDE].0.len == 0)
                    | (u8::from(sides[RIGHT_SIDE].0.len == 0) << 1);
                Self::record_prefixes(
                    &mut slots,
                    &mut prefixes,
                    slot,
                    sides.map(|side| {
                        side.0.prefix.map(|color| {
                            if color == 2 { 1 } else { color }
                        })
                    }),
                    blanks,
                );
            },
        ) {
            return Self {
                slots: None,
                prefixes: None,
            };
        }
        for alternatives in &mut prefixes {
            alternatives.sort_unstable();
            alternatives.dedup();
        }
        Self {
            slots: Some(slots),
            prefixes: Some(prefixes),
        }
    }

    fn from_run_order(instrs: &BkwInstrs<S, C>) -> Self {
        let mut slots = vec![[0; 4]; S * C];
        let mut prefixes = vec![Vec::new(); S * C];
        if !explore_merged_phase(
            instrs,
            0,
            512,
            0x0500,
            128,
            |slot: usize, sides: [RunOrderSide; 2]| {
                let blanks = u8::from(sides[LEFT_SIDE].len == 0)
                    | (u8::from(sides[RIGHT_SIDE].len == 0) << 1);
                sides[LEFT_SIDE].prefixes(|left| {
                    sides[RIGHT_SIDE].prefixes(|right| {
                        Self::record_prefixes(
                            &mut slots,
                            &mut prefixes,
                            slot,
                            [left, right],
                            blanks,
                        );
                    });
                });
            },
        ) {
            return Self {
                slots: None,
                prefixes: None,
            };
        }
        for alternatives in &mut prefixes {
            alternatives.sort_unstable();
            alternatives.dedup();
        }
        Self {
            slots: Some(slots),
            prefixes: Some(prefixes),
        }
    }

    fn from_block_runs(instrs: &BkwInstrs<S, C>) -> Self {
        let mut slots = vec![[0; 4]; S * C];
        let mut prefixes = vec![Vec::new(); S * C];
        let complete = explore_phase(
            instrs,
            256,
            0,
            |slot, sides: [BlockRunSide; 2]| {
                let blanks = u8::from(sides[LEFT_SIDE].blank())
                    | (u8::from(sides[RIGHT_SIDE].blank()) << 1);
                Self::record_prefixes(
                    &mut slots,
                    &mut prefixes,
                    slot,
                    sides.map(BlockRunSide::prefix),
                    blanks,
                );
            },
        );
        if !complete {
            return Self {
                slots: None,
                prefixes: None,
            };
        }
        for alternatives in &mut prefixes {
            alternatives.sort_unstable();
            alternatives.dedup();
        }
        Self {
            slots: Some(slots),
            prefixes: Some(prefixes),
        }
    }

    fn from_blank(instrs: &BkwInstrs<S, C>) -> Self {
        Self::with_budget(instrs, QUAD_PHASE_MAX_CONFIGS)
    }

    fn with_parity(instrs: &BkwInstrs<S, C>) -> Self {
        Self::with_settings(instrs, QUAD_PHASE_MAX_CONFIGS, 2)
    }

    fn with_budget(instrs: &BkwInstrs<S, C>, budget: usize) -> Self {
        Self::with_settings(instrs, budget, 4)
    }

    fn with_settings(
        instrs: &BkwInstrs<S, C>,
        budget: usize,
        modulus: u8,
    ) -> Self {
        Self::with_mode(instrs, budget, modulus, false)
    }

    fn with_mode(
        instrs: &BkwInstrs<S, C>,
        budget: usize,
        modulus: u8,
        merged: bool,
    ) -> Self {
        Self::with_phases::<2>(
            instrs, budget, modulus, merged, 0x0400, budget,
        )
    }

    fn with_phases<const P: usize>(
        instrs: &BkwInstrs<S, C>,
        budget: usize,
        modulus: u8,
        merged: bool,
        work_budget: usize,
        frontier_budget: usize,
    ) -> Self {
        assert!(matches!(P, 1..=3 | 5));
        assert!((1..=5).contains(&modulus));
        let mut slots = vec![[0; 4]; S * C];
        let mut prefixes = vec![Vec::new(); S * C];
        let record = |slot: usize, sides: [QuadPhaseSide<P>; 2]| {
            let blanks = u8::from(sides[LEFT_SIDE].len == 0)
                | (u8::from(sides[RIGHT_SIDE].len == 0) << 1);
            Self::record_prefixes(
                &mut slots,
                &mut prefixes,
                slot,
                sides.map(|side| side.prefix),
                blanks,
            );
        };
        let complete = if merged {
            explore_merged_phase(
                instrs,
                modulus,
                budget,
                work_budget,
                frontier_budget,
                record,
            )
        } else {
            explore_phase(instrs, budget, modulus, record)
        };
        if !complete {
            return Self {
                slots: None,
                prefixes: None,
            };
        }
        for alternatives in &mut prefixes {
            alternatives.sort_unstable();
            alternatives.dedup();
        }
        Self {
            slots: Some(slots),
            prefixes: Some(prefixes),
        }
    }

    fn compatible(&self, state: State, tape: &Tape) -> bool {
        let Some(slots) = &self.slots else {
            return true;
        };
        let required = u8::from(
            tape.lspan.end == TapeEnd::Blanks && tape.lspan.blank(),
        ) | (u8::from(
            tape.rspan.end == TapeEnd::Blanks && tape.rspan.blank(),
        ) << 1);
        let neighbors = slots
            [usize::from(state) * C + usize::from(tape.scan)]
            [usize::from(required)];
        if neighbors == 0 {
            return false;
        }
        let left = quad_phase_neighbor_colors(&tape.lspan);
        let right = u16::from(quad_phase_neighbor_colors(&tape.rspan));
        if !(0..QUAD_PHASE_COLORS).any(|color| {
            left & (1 << color) != 0
                && neighbors & (right << (QUAD_PHASE_COLORS * color))
                    != 0
        }) {
            return false;
        }
        let Some(prefixes) = &self.prefixes else {
            return true;
        };
        let left_prefixes = quad_phase_prefix_mask(&tape.lspan);
        let right_prefixes = quad_phase_prefix_mask(&tape.rspan);
        if left_prefixes == 0 || right_prefixes == 0 {
            return false;
        }
        // Neighbor-only and blank-only constraints are already decided by
        // the small table above. Avoid scanning alternatives in those cases.
        if (required & 1 != 0
            || left_prefixes == quad_phase_prefix_heads(left))
            && (required & 2 != 0
                || right_prefixes
                    == quad_phase_prefix_heads(
                        quad_phase_neighbor_colors(&tape.rspan),
                    ))
        {
            return true;
        }
        prefixes[usize::from(state) * C + usize::from(tape.scan)]
            .iter()
            .any(|&packed| {
                let flags = u8::try_from(packed >> 12)
                    .expect("quad blank flags fit u8");
                flags & required == required
                    && left_prefixes & (1_u64 << (packed & 63)) != 0
                    && right_prefixes & (1_u64 << ((packed >> 6) & 63))
                        != 0
            })
    }
}

fn quad_phase_neighbor_colors(span: &Span) -> u8 {
    if let Some(block) = span.span.first() {
        let color = usize::from(block.first_color());
        return if color < QUAD_PHASE_COLORS {
            1 << color
        } else {
            0
        };
    }
    if span.end == TapeEnd::Blanks { 1 } else { 0xf }
}

// Enumerate only the first three concrete cells. Indefinite counts need at
// most three short alternatives plus one truncated continuation; no full
// block, tape, or automaton intersection is constructed.
fn quad_phase_prefix_mask(span: &Span) -> u64 {
    let mut states = [1_u64, 0, 0, 0];
    for block in span.span.iter() {
        if states[..3].iter().all(|&mask| mask == 0) {
            break;
        }
        let color = usize::from(block.color);
        let mut next = [0, 0, 0, states[3]];
        if color >= QUAD_PHASE_COLORS {
            return states[3];
        }
        for depth in 0..3 {
            let remaining = 3 - depth;
            let minimum =
                usize::from(block.count.minimum()).min(remaining);
            let limit = if block.count.is_indef() {
                remaining
            } else {
                minimum
            };
            let mut prefixes = states[depth];
            while prefixes != 0 {
                let mut code =
                    usize::try_from(prefixes.trailing_zeros())
                        .expect("quad prefix fits usize");
                prefixes &= prefixes - 1;
                for take in 1..=limit {
                    code = QUAD_PHASE_COLORS * code + color;
                    if take >= minimum {
                        next[depth + take] |= 1_u64 << code;
                    }
                }
            }
        }
        states = next;
    }
    let mut result = states[3];
    for depth in 0..3 {
        let suffixes = 1_usize << (2 * (3 - depth));
        let mut prefixes = states[depth];
        while prefixes != 0 {
            let prefix = usize::try_from(prefixes.trailing_zeros())
                .expect("quad prefix fits usize");
            prefixes &= prefixes - 1;
            let start = prefix * suffixes;
            if span.end == TapeEnd::Blanks {
                result |= 1_u64 << start;
            } else {
                for suffix in 0..suffixes {
                    result |= 1_u64 << (start + suffix);
                }
            }
        }
    }
    result
}

fn quad_phase_prefix_heads(colors: u8) -> u64 {
    let mut mask = 0;
    for color in 0..QUAD_PHASE_COLORS {
        if colors & (1 << color) != 0 {
            mask |= 0xffff_u64 << (16 * color);
        }
    }
    mask
}

fn visit_window_successors<const S: usize, const C: usize>(
    windows: &WinPossible<S, C>,
    source: &WindowSideSummary<C>,
    [left, right]: [usize; 2],
    (print, shift, next): (usize, Shift, usize),
    mut visit: impl FnMut(usize, usize, usize, usize, usize),
) {
    let step = WindowMove::new(shift, left, right, print);
    let pushed = if shift { LEFT_SIDE } else { RIGHT_SIDE };
    for color in set_bits(step.exposed(windows, next, source)) {
        let [left, right] = step.neighbors(color);
        visit(left, step.scan, right, pushed, step.buried);
    }
}

fn any_matching_window<const C: usize>(
    known_left: Option<usize>,
    known_right: Option<usize>,
    mut matches_window: impl FnMut(usize, usize) -> bool,
) -> bool {
    match (known_left, known_right) {
        (Some(left), Some(right)) => matches_window(left, right),
        (Some(left), None) => {
            (0..C).any(|right| matches_window(left, right))
        },
        (None, Some(right)) => {
            (0..C).any(|left| matches_window(left, right))
        },
        (None, None) => (0..C).any(|left| {
            (0..C).any(|right| matches_window(left, right))
        }),
    }
}

fn window_side_allows<const S: usize, const C: usize>(
    state: State,
    tape: &Tape,
    windows: &WinPossible<S, C>,
    sides: &SidePossible<S, C>,
    radius2: &Radius2Possible<S, C>,
    required_parity: u16,
) -> bool {
    window_side_nonblank_parity_possible(
        state,
        tape,
        windows,
        required_parity,
    ) && window_side_nonblank_mod3_possible(state, tape, windows)
        && window_color_parity_possible(state, tape, windows)
        && tape.obeys_state_side(state, windows, sides)
        && window_radius2_possible(state, tape, radius2)
}

fn tails_allow<const S: usize, const C: usize>(
    state: State,
    tape: &Tape,
    blanks: &BlankSidePossible<S, C>,
    counts: &ColorTailCountPossible<S, C>,
    pairs: &PairTailPresencePossible<S, C>,
) -> bool {
    tape.obeys_blank_side_possible(state, blanks)
        && tape.obeys_tail_presence(state, counts, pairs)
}

fn prepare_bkw<const s: usize, const c: usize, T: Ord, F>(
    instrs: &BkwInstrs<s, c>,
    slots: &Set<(State, T)>,
    get_configs: &F,
    window_seed: Option<BkwWindowSeed<s, c>>,
) -> Option<BkwPrepared<s, c>>
where
    F: Fn(&Set<(State, T)>) -> Configs,
{
    // Shift-side analysis:
    // For some colors, the transition table itself proves they can
    // never appear on one side of the head in any run from the blank
    // tape. (Example: if a color is never written on an L-move, it
    // cannot persist to the right of the head.) We use this as a
    // *sound* pruning filter to avoid spurious backward
    // configurations.
    let forbid_left = instrs.forbid_left;
    let forbid_right = instrs.forbid_right;

    // If shift-side analysis proves that *no non-blank* symbol can ever
    // appear on a given side of the head in any run from the blank
    // tape, then that entire side is forced to be blank.
    //
    // This remains sound even if the program *can* print blank: the
    // invariant is about which symbols can occur on each side, not
    // about whether a cell has been visited.
    let left_forced_blank = (1..c).all(|k| forbid_left[k]);
    let right_forced_blank = (1..c).all(|k| forbid_right[k]);

    // One-sided blank-write analysis (strictly stronger than the global
    // "never writes blank" special case).
    //
    // For a cell to contain blank (0) *within the visited region* on the
    // left of the head, the last time that cell was visited the head must
    // have moved Right after writing 0 there. Therefore, if the program
    // never writes 0 on a Right move, any 0 appearing to the *left* of the
    // head must be unvisited, and thus all cells farther left must also be
    // unvisited blanks. Symmetrically for the right side and Left moves.
    let left_fresh_zero = !instrs.writes_blank_on_r;
    let right_fresh_zero = !instrs.writes_blank_on_l;

    let mut configs = get_configs(slots);

    // Apply the cheap static side filters before constructing the window
    // fixed point. This preserves the old short-circuit order while avoiding
    // window construction when every target is already impossible.
    configs.retain_mut(|Config { tape, .. }| {
        tape.obeys_shift_side(&forbid_left, &forbid_right)
            && tape.tighten_forced_blank_ends(
                left_forced_blank,
                right_forced_blank,
            )
            && tape.enforce_fresh_zero_side_invariants(
                left_fresh_zero,
                right_fresh_zero,
            )
    });

    // The cheap state-only parity filter can avoid all forward-domain work.
    // Later checks use the stronger window-conditioned side-parity pairs.
    {
        let nonblank_parity =
            Prog::<s, c>::nonblank_parity_from_blank(instrs);
        configs.retain(|Config { state, tape }| {
            nonblank_parity_possible(*state, tape, &nonblank_parity)
        });
    }

    if configs.is_empty() {
        return None;
    }

    let mut pair_search = BlockWindowSearch::<2>::new(0);
    if pair_search.refutes(instrs, &configs, true, 512) {
        return None;
    }

    let mut early_probe_count = 0;
    let halt = configs.iter().all(|cfg| {
        instrs
            .get(usize::from(cfg.state), usize::from(cfg.tape.scan))
            .is_none()
    });
    if (halt
        || configs.iter().all(|cfg| {
            BlockTarget::blank_sides(&cfg.tape) == [true; 2]
        }))
        && let Some((search, _)) =
            RunCrossings::from_configs(instrs, &configs)
    {
        if search.early_probe(instrs, halt) {
            return None;
        }
        early_probe_count = configs.len();
    }

    let phase_filters = PhaseFilters::prepare(instrs, &mut configs)?;

    // Optional *sound* adjacency reachability filter.
    //
    // We over-approximate the set of 3-cell windows (L,scan,R) that
    // can appear around the head in each state when starting from the
    // blank tape. If a generated predecessor configuration demands an
    // immediate neighbor color that is impossible in this
    // over-approximation, we can safely prune it.
    let (mut win_possible, mut initial_crossings, mut initial_any) =
        match window_seed {
            Some(seed) => {
                (seed.windows, seed.crossings, seed.initial_any)
            },
            None => (
                Prog::<s, c>::win_possible_from_blank(
                    instrs,
                    &forbid_left,
                    &forbid_right,
                ),
                None,
                None,
            ),
        };

    #[expect(clippy::useless_let_if_seq)]
    let mut regular_crossings = None;
    if let Some((contexts, ..)) =
        CrossingContexts::build::<2, false, s, c>(
            instrs,
            1,
            &win_possible,
            640,
            0x0800,
        )
    {
        configs.retain(|cfg| contexts.allows(cfg.state, &cfg.tape));
        if configs.is_empty() {
            return None;
        }
        if contexts.refine_parities(&mut win_possible) {
            // Cached excursions were computed on the larger window relation.
            initial_crossings = None;
            initial_any = None;
        }
        regular_crossings = Some(contexts);
    }

    if let Some((contexts, ..)) =
        CrossingContexts::build::<3, false, s, c>(
            instrs,
            1,
            &win_possible,
            640,
            0x0800,
        )
    {
        configs.retain(|cfg| contexts.allows(cfg.state, &cfg.tape));
        if configs.is_empty() {
            return None;
        }
        if contexts.refine_mod3(&mut win_possible) {
            initial_crossings = None;
            initial_any = None;
        }
        regular_crossings = Some(contexts);
    } else if let Some((contexts, ..)) =
        CrossingContexts::build::<
            { CrossingContexts::WRITER_ONLY },
            false,
            s,
            c,
        >(instrs, 1, &win_possible, 0x80, 0x200)
    {
        // Dropping the residue splits can let the writer graph close
        // within budget. Only a complete graph can exclude a target.
        configs.retain(|cfg| contexts.allows(cfg.state, &cfg.tape));
        if configs.is_empty() {
            return None;
        }
        regular_crossings = Some(contexts);
    }

    // Reduce the exact local-window relation jointly with whole-side
    // reachability.  Each time `SidePossible` removes a window, the exact-front
    // excursion grammar may lose recursive continuations and remove more; each
    // crossing shrink can in turn sharpen `SidePossible`.  Keep the cheap
    // window-only tables during these rounds, then rebuild all parity/residue
    // aggregates once at the shared fixed point.
    let (
        mut side_possible,
        mut crossing_left_any,
        mut crossing_right_any,
        mut radius2_possible,
    ) = refine_windows_by_crossings_and_sides(
        instrs,
        &mut win_possible,
        initial_crossings,
        initial_any,
    );
    win_possible.refine_reachability(&side_possible);

    // Preserve the original lazy ordering: build/check every cheaper forward
    // summary before paying for ordered-prefix propagation.  Easy targets that
    // these summaries already refute never enter the expensive prefix/window
    // feedback fixed point.
    let mut color_tail_count =
        color_tail_count_from_blank(instrs, &win_possible);
    side_possible.refine_zero_tail_pairs(&color_tail_count);

    let mut blank_side_possible =
        blank_side_possible_from_blank_with_any(
            instrs,
            &win_possible,
            &crossing_left_any,
            &crossing_right_any,
        );
    let mut pair_tail_presence =
        pair_tail_presence_from_blank(instrs, &win_possible);

    // Halt targets begin with two unknown neighbors, so the
    // `(state, scanned color)` pair must still occur in at least one reachable
    // window after the cheaper side filters above have canonicalized the tape.
    configs.retain(|Config { state, tape }| {
        window_side_allows(
            *state,
            tape,
            &win_possible,
            &side_possible,
            &radius2_possible,
            tape.required_side_parities(),
        ) && tails_allow(
            *state,
            tape,
            &blank_side_possible,
            &color_tail_count,
            &pair_tail_presence,
        )
    });

    if configs.is_empty() {
        return None;
    }

    // Ordered-prefix propagation can prove additional exact windows
    // unreachable.  Intermediate rounds now shrink only the compact exact
    // window relation; parity/count aggregates are intentionally stale during
    // these rounds because SidePossible/SidePrefixPossible consult only
    // `right/left/any`.  If the relation actually shrinks, rebuild all
    // aggregates and cheap summaries exactly once at the final fixed point.
    let crossing_contexts = OnceCell::new();
    let mut windows_refined = false;
    // Same-witness whole-side parity is enabled only when the initial target
    // frontier contains an unknown tape end.  Fully finite blank targets use
    // the original shape-only joint domain, where this refinement has not added
    // decisions but does add forward fixed-point work.
    let track_joint_run_parity = configs.iter().any(|config| {
        config.tape.lspan.end == TapeEnd::Unknown
            || config.tape.rspan.end == TapeEnd::Unknown
    });
    let (
        side_prefix_possible,
        joint_short_possible,
        joint_side_prefix_possible,
        joint_side_word_prefix_possible,
    ) = loop {
        if windows_refined {
            let (sides, next_left_any, next_right_any, next_radius2) =
                refine_windows_by_crossings_and_sides(
                    instrs,
                    &mut win_possible,
                    None,
                    None,
                );
            side_possible = sides;
            crossing_left_any = next_left_any;
            crossing_right_any = next_right_any;
            radius2_possible = next_radius2;
            color_tail_count =
                color_tail_count_from_blank(instrs, &win_possible);
            side_possible.refine_zero_tail_pairs(&color_tail_count);
        }

        let (mut prefixes, prefix_exposed) =
            Prog::<s, c>::side_run_prefix_possible_from_blank(
                instrs,
                &win_possible,
                &side_possible,
            );

        // First feed back only the cheap run-prefix projection. If that already
        // removes a window, restart immediately and avoid constructing the much
        // richer ordered word-prefix fixed point for this round.
        if win_possible
            .refine_run_prefix_reachability_relation(&prefixes)
        {
            windows_refined = true;
            continue;
        }

        Prog::<s, c>::populate_side_word_prefix_possible_from_blank(
            &win_possible,
            &instrs.instrs,
            &prefix_exposed,
            &mut prefixes,
        );

        if win_possible
            .refine_word_prefix_reachability_relation(&prefixes)
        {
            windows_refined = true;
            continue;
        }

        // Both independent prefix projections are now at the current window
        // fixed point. Reject targets before paying for stronger joint domains.
        configs.retain(|Config { state, tape }| {
            TapeFacts::new(*state, tape)
                .obeys_side_prefix_possible(&prefixes)
        });
        if configs.is_empty() {
            return None;
        }

        let joint = Prog::<s, c>::joint_short_possible_from_blank(
            instrs,
            &win_possible,
            &radius2_possible,
        );
        if win_possible.refine_joint_windows(&joint.windows) {
            windows_refined = true;
            continue;
        }

        configs.retain(|Config { state, tape }| {
            TapeFacts::new(*state, tape)
                .obeys_joint_short_possible(&joint)
        });
        if configs.is_empty() {
            return None;
        }

        // Feed the stronger parity-aware reduced product back into the local
        // window relation too.  This is deliberately after the cheaper two
        // projections so most impossible windows are gone before paying for
        // the larger joint worklist.
        let joint_side =
            Prog::<s, c>::joint_side_prefix_possible_from_blank(
                instrs,
                &win_possible,
                track_joint_run_parity,
            );
        if win_possible.refine_joint_windows(&joint_side.windows) {
            windows_refined = true;
            continue;
        }

        configs.retain(|Config { state, tape }| {
            TapeFacts::new(*state, tape)
                .obeys_joint_side_prefix_possible(&joint_side, None)
        });
        if configs.is_empty() {
            return None;
        }

        let joint_word =
            Prog::<s, c>::joint_side_word_prefix_possible_from_blank(
                instrs,
                &win_possible,
            );
        if win_possible.refine_joint_windows(&joint_word.windows) {
            windows_refined = true;
            continue;
        }

        configs.retain(|Config { state, tape }| {
            TapeFacts::new(*state, tape)
                .obeys_joint_side_word_prefix_possible(&joint_word)
        });
        if configs.is_empty() {
            return None;
        }

        // Easy targets have already passed through the cheaper domains.
        // Build once and feed the completed projection back into their
        // shared fixed point. A budget miss supplies no constraints.
        if crossing_contexts.get().is_none()
            && let Some(contexts) =
                crossing_contexts.get_or_init(|| {
                    CrossingContexts::wide(
                        instrs,
                        &win_possible,
                        &configs,
                    )
                })
        {
            configs.retain(|cfg| contexts.allows(cfg.state, &cfg.tape));
            if configs.is_empty() {
                return None;
            }
            if contexts.refine(&mut win_possible) {
                windows_refined = true;
                continue;
            }
        }

        break (prefixes, joint, joint_side, joint_word);
    };

    if windows_refined {
        // Finalize every exact/aggregate table once.  `side_possible` was
        // computed on the already-prefix-refined relation, so this cannot
        // resurrect a removed exact window.
        win_possible.refine_reachability(&side_possible);

        blank_side_possible = blank_side_possible_from_blank_with_any(
            instrs,
            &win_possible,
            &crossing_left_any,
            &crossing_right_any,
        );
        // `color_tail_count` is already computed for this final window graph
        // at the beginning of the iteration, and was already used to refine
        // `side_possible`'s zero-tail pairs. Do not rerun its fixed point.
        pair_tail_presence =
            pair_tail_presence_from_blank(instrs, &win_possible);

        // The smaller final window graph can sharpen all of the cheap filters
        // too, so recheck only the targets that survived their first pass.
        configs.retain(|Config { state, tape }| {
            window_side_allows(
                *state,
                tape,
                &win_possible,
                &side_possible,
                &radius2_possible,
                tape.required_side_parities(),
            ) && tails_allow(
                *state,
                tape,
                &blank_side_possible,
                &color_tail_count,
                &pair_tail_presence,
            )
        });

        if configs.is_empty() {
            return None;
        }
    }

    let side_triple_possible =
        Prog::<s, c>::side_triple_possible_from_blank(
            instrs,
            &win_possible,
            &side_possible,
        );

    // Check the cheaper independent triple domain before constructing the
    // cross-side product. If it already rejects every target, the joint
    // triple fixed point is pure overhead.
    configs.retain(|Config { state, tape }| {
        TapeFacts::new(*state, tape)
            .obeys_state_triples(&side_triple_possible)
    });

    if configs.is_empty() {
        return None;
    }

    let joint_side_triple_possible =
        Prog::<s, c>::joint_side_triple_possible_from_blank(
            instrs,
            &win_possible,
            &side_possible,
        );

    // Prefix/joint domains were already checked as soon as each reached the
    // final window fixed point above. The final cheap-summary rebuild only
    // removes configs and does not mutate their tapes, so repeating those hot
    // matchers here would be redundant. Only the newly constructed joint
    // triple domain remains to check.
    configs.retain(|Config { state, tape }| {
        TapeFacts::new(*state, tape)
            .obeys_joint_state_triples(&joint_side_triple_possible)
    });

    if configs.is_empty() {
        return None;
    }

    let crossing_contexts = crossing_contexts.into_inner().flatten();
    if crossing_contexts.is_some() {
        regular_crossings = None;
    }
    Some(BkwPrepared {
        early_probe_count,
        pair_search,
        regular_result: OnceCell::new(),
        wide_windows: OnceCell::new(),
        run_windows: OnceCell::new(),
        crossing_contexts,
        regular_crossings,
        configs,
        phase_filters,
        win_possible,
        radius2_possible,
        side_possible,
        side_triple_possible,
        joint_side_triple_possible,
        side_prefix_possible,
        joint_short_possible,
        joint_side_prefix_possible,
        joint_side_word_prefix_possible,
        blank_side_possible,
        color_tail_count,
        pair_tail_presence,
        forbid_left,
        forbid_right,
        left_fresh_zero,
        right_fresh_zero,
        left_forced_blank,
        right_forced_blank,
    })
}

fn remember_tape(
    seen: &mut Dict<(State, u64), Vec<Tape>>,
    state: State,
    tape: &Tape,
) -> bool {
    let bucket = seen.entry((state, tape.hash())).or_default();
    if bucket.contains(tape) {
        return false;
    }
    bucket.push(tape.clone());
    true
}

fn build_windows<const S: usize, const C: usize>(
    prepared: &BkwPrepared<S, C>,
    instrs: &BkwInstrs<S, C>,
    large: bool,
) -> Option<FiveCellWindows> {
    FiveCellWindows::from_blank(
        instrs,
        if large { 0x0001_0000 } else { 0x0400 },
        if large { 0x0008_0000 } else { 0x2000 },
        |node| {
            let [left, right] = &node.sides;
            let near_left = usize::from(left[0]);
            let near_right = usize::from(right[0]);
            let rights = prepared.win_possible.right[node.state]
                [node.scan][near_left];
            (near_right >= 64 || rights & (1_u64 << near_right) != 0)
                && prepared.radius2_possible.compatible(
                    node.state,
                    node.scan,
                    near_left,
                    near_right,
                    Some(usize::from(left[1])),
                    Some(usize::from(right[1])),
                )
        },
    )
}

fn cant_reach_once<const s: usize, const c: usize>(
    prepared: &BkwPrepared<s, c>,
    steps: Steps,
    entrypoints: &Entrypoints,
    instrs: &BkwInstrs<s, c>,
    use_exact_seen: bool,
) -> BackwardResult {
    let mut configs = prepared.configs.clone();
    let mut blanks = get_blanks(&configs);
    let paths = prepared
        .crossing_contexts
        .as_ref()
        .or(prepared.regular_crossings.as_ref())
        .and_then(|table| table.paths.as_deref());
    let mut path_filter = None;
    let mut path_fuel = 0x0001_0000_usize;

    // Optional exact historical repeat filter, enabled only for `twostep`.
    // Exact Tape equality resolves hash collisions without relying on hash
    // uniqueness.  Absolute head position is intentionally not tracked: the
    // infinite tape is translation-invariant.
    let mut exact_seen: Option<Dict<(State, u64), Vec<Tape>>> =
        use_exact_seen.then(Dict::new);

    let mut seen: Set<(State, u64)> = Set::new();

    for step in 1..=steps {
        configs.retain(|Config { state, tape }| {
            let blank_ends = tape.lspan.end == TapeEnd::Blanks
                && tape.rspan.end == TapeEnd::Blanks;
            !blank_ends || seen.insert((*state, tape.hash()))
        });

        // A narrow frontier can still accumulate unbounded stacks.
        // Try saturation once per preparation, including across restarts.
        let growing = prepared.regular_result.get().is_none()
            && (configs.len() >= 32
                || configs.iter().any(|config| {
                    [&config.tape.lspan, &config.tape.rspan]
                        .into_iter()
                        .any(Span::needs_saturation)
                }));
        let large = prepared.run_windows.get().is_some()
            || (growing
                && !matches!(
                    prepared.wide_windows.get(),
                    Some(Some(_))
                ));
        let cache = if large {
            &prepared.run_windows
        } else {
            &prepared.wide_windows
        };
        let activate =
            (large || configs.len() >= 8) && cache.get().is_none();
        let cached =
            if activate {
                Some(cache.get_or_init(|| {
                    build_windows(prepared, instrs, large)
                }))
            } else {
                cache.get()
            };
        if growing
            && let Some(size) =
                prepared.regular_result.get_or_init(|| {
                    regular_closure(
                        instrs,
                        prepared,
                        cached.and_then(Option::as_ref),
                    )
                })
        {
            if cfg!(debug_assertions) {
                println!("regular-closure | {step} | {size} nodes");
            }
            return Refuted(step);
        }
        // A local check cannot recover constraints on ancestors that were
        // discarded before the table existed. Restart at the original targets
        // with a fresh repeat history so those branches are
        // rejected at their first incompatible configuration.
        //
        // The completed table is cached before this call. Consequently this
        // recursion happens at most once.
        if activate && matches!(cached, Some(Some(_))) {
            return cant_reach_once::<s, c>(
                prepared,
                steps,
                entrypoints,
                instrs,
                use_exact_seen,
            );
        }
        // Children are filtered during backstepping. The initial frontier
        // also needs a sweep when a completed table is already cached.
        if step == 1
            && let Some(Some(windows)) = cached
        {
            configs.retain_mut(|config| {
                windows.refine(config.state, &mut config.tape)
            });
        }

        // Use complete crossing paths on persistent or broad frontiers.
        // Missing tables and exhausted resources leave the branch live.
        if path_fuel != 0
            && (step >= 16 || configs.len() >= 8)
            && let Some(paths) = paths
        {
            let index = path_filter
                .get_or_insert_with(|| CrossingProduct::new(paths));
            configs.retain(|cfg| {
                if path_fuel == 0 {
                    return true;
                }
                if let Some(allowed) =
                    index.allows_config(cfg, &mut path_fuel)
                {
                    return allowed;
                }
                path_fuel = 0;
                true
            });
        }

        #[cfg(debug_assertions)]
        {
            for config in &configs {
                println!("{step} | {config}");
            }
            println!();
        };

        let valid_steps =
            match get_valid_steps(&mut configs, entrypoints) {
                Err(err) => return err,
                Ok(valid_steps) => valid_steps,
            };

        match valid_steps.len() {
            0 => return Refuted(step),
            n if MAX_STACK_DEPTH < n => return DepthLimit,
            _ => {},
        }

        let mut stepped = match step_configs::<s, c>(
            valid_steps,
            &mut blanks,
            prepared,
        ) {
            Err(err) => return err,
            Ok(stepped) => stepped,
        };

        if let Some(exact_seen) = &mut exact_seen {
            stepped.retain(|config| {
                remember_tape(exact_seen, config.state, &config.tape)
            });
        }
        configs = stepped;
    }

    // BKW has already checked shorter paths for the initial tape.
    // The complete surviving frontier is a necessary cut for any
    // remaining witness. Never seed from a partially expanded layer.
    if steps >= 8
        && !configs.is_empty()
        && configs.len() <= MAX_STACK_DEPTH
    {
        let crossings = prepared
            .crossing_contexts
            .as_ref()
            .or(prepared.regular_crossings.as_ref());
        let windows = prepared
            .run_windows
            .get()
            .and_then(Option::as_ref)
            .or_else(|| {
                prepared.wide_windows.get().and_then(Option::as_ref)
            });
        if let Some(size) =
            regular_pass(instrs, &configs, windows, crossings, None)
        {
            if cfg!(debug_assertions) {
                println!("frontier-closure | {steps} | {size} nodes");
            }
            return Refuted(steps);
        }
    }
    StepLimit
}

type ValidatedSteps = Vec<(Vec<Instr>, Config)>;

fn get_valid_steps(
    configs: &mut Configs,
    entrypoints: &Entrypoints,
) -> Result<ValidatedSteps, BackwardResult> {
    let mut checked = ValidatedSteps::with_capacity(configs.len());

    for config in configs.drain(..) {
        let Config { state, tape } = &config;

        let Some((same, diff)) = entrypoints.get(state) else {
            assert_eq!(*state, 0);
            continue;
        };

        let mut steps = Vec::with_capacity(same.len() + diff.len());

        for &((next_state, color), (print, shift)) in diff {
            if !tape.is_valid_step(shift, print) {
                continue;
            }

            steps.push((color, shift, next_state));
        }

        for &((_, color), (print, shift)) in same {
            if !tape.is_valid_step(shift, print) {
                continue;
            }

            if !tape.is_spinout(shift, color) {
                steps.push((color, shift, *state));
                continue;
            }

            if let Some(indef) = get_indef(shift, &config, diff, same)?
            {
                checked.push(indef);
            }
        }

        if steps.is_empty() {
            continue;
        }

        checked.push((steps, config));
    }

    Ok(checked)
}

fn get_indef(
    push: Shift,
    config: &Config,
    diff: &Entries,
    same: &Entries,
) -> Result<Option<(Vec<Instr>, Config)>, BackwardResult> {
    let mut tape = config.tape.clone();
    tape.push_indef(push)?;

    // Extending an already-known blank tail with an indefinite run of 0s is
    // canonicalized away by `push_indef`. In that case this branch is exactly
    // the ordinary non-spinout branch: same tape and, because the spinout edge
    // itself is excluded below, the same eligible predecessor instructions.
    // Returning it again only duplicates the whole subsequent frontier.
    if tape == config.tape {
        return Ok(None);
    }

    // Avoid cloning `diff` and constructing a temporary combined entry list.
    // Preserve the original order: different-state entries first, followed by
    // eligible same-state entries.
    let same_entries =
        same.iter().copied().filter(|&((_, color), (_, shift))| {
            shift != push || color != config.tape.scan
        });
    let mut steps = Vec::with_capacity(diff.len() + same.len());

    for ((state, color), (print, shift)) in
        diff.iter().copied().chain(same_entries)
    {
        if tape.is_valid_step(shift, print) {
            steps.push((color, shift, state));
        }
    }

    if steps.is_empty() {
        return Ok(None);
    }

    let next_config = Config::new(config.state, tape);

    #[cfg(debug_assertions)]
    println!("~ | {next_config}");

    Ok(Some((steps, next_config)))
}

fn window_radius2_possible<const S: usize, const C: usize>(
    state: State,
    tape: &Tape,
    possible: &Radius2Possible<S, C>,
) -> bool {
    if !possible.enabled {
        return true;
    }

    let left2 = tape.left_second_neighbor_color().map(usize::from);
    let right2 = tape.right_second_neighbor_color().map(usize::from);

    // With neither second neighbor fixed, radius-2 adds nothing beyond the
    // ordinary local-window test inside `obeys_state_side`.
    if left2.is_none() && right2.is_none() {
        return true;
    }

    let st = usize::from(state);
    let scan = usize::from(tape.scan);
    let left = tape.left_neighbor_color().map(usize::from);
    let right = tape.right_neighbor_color().map(usize::from);

    let left_start = left.unwrap_or(0);
    let left_end = left.map_or(C, |left| left + 1);
    let right_start = right.unwrap_or(0);
    let right_end = right.map_or(C, |right| right + 1);

    for left in left_start..left_end {
        for right in right_start..right_end {
            if possible.compatible(st, scan, left, right, left2, right2)
            {
                return true;
            }
        }
    }

    false
}

fn window_neighbor_mask<const S: usize, const C: usize>(
    state: usize,
    scan: usize,
    shift: Shift,
    possible: &WinPossible<S, C>,
) -> u64 {
    if shift {
        possible.right[state][scan]
            .iter()
            .copied()
            .fold(0, |mask, colors| mask | colors)
    } else {
        possible.left[state][scan]
            .iter()
            .copied()
            .fold(0, |mask, colors| mask | colors)
    }
}

fn nonblank_parity_possible<const s: usize>(
    state: State,
    tape: &Tape,
    parity: &NonblankParity<s>,
) -> bool {
    let st = state as usize;

    (parity.possible[st] & tape.nonblank_parity_mask()) != 0
}

fn residue_pairs<const MOD: u32>(left: u8, right: u8) -> u16 {
    let mut pairs = 0;
    for r in 0..MOD {
        if right & (1 << r) != 0 {
            pairs |= u16::from(left) << (MOD * r);
        }
    }
    pairs
}

fn window_side_nonblank_parity_possible<
    const S: usize,
    const C: usize,
>(
    state: State,
    tape: &Tape,
    possible: &WinPossible<S, C>,
    required_pairs: u16,
) -> bool {
    if required_pairs == 0b1111 {
        return true;
    }

    let st = state as usize;
    let sc = tape.scan as usize;
    let left = tape.left_neighbor_color().map(usize::from);
    let right = tape.right_neighbor_color().map(usize::from);

    let possible_pairs = match (left, right) {
        (Some(left), Some(right)) => {
            possible.exact_side_parity_mask(st, sc, left, right)
        },
        (Some(left), None) => possible.side_parity_right[st][sc][left],
        (None, Some(right)) => possible.side_parity_left[st][sc][right],
        (None, None) => possible.side_parity_any[st][sc],
    };

    u16::from(possible_pairs) & required_pairs != 0
}

fn window_side_nonblank_mod3_possible<
    const S: usize,
    const C: usize,
>(
    state: State,
    tape: &Tape,
    possible: &WinPossible<S, C>,
) -> bool {
    let (left_required, right_required) =
        tape.side_nonblank_residue_masks::<3>();

    // Unknown ends or indefinite nonblank runs allow every residue.
    if left_required == 0b111 && right_required == 0b111 {
        return true;
    }

    let required_pairs =
        residue_pairs::<3>(left_required, right_required);

    let st = state as usize;
    let sc = tape.scan as usize;
    let left = tape.left_neighbor_color().map(usize::from);
    let right = tape.right_neighbor_color().map(usize::from);

    let possible_pairs = match (left, right) {
        (Some(left), Some(right)) => {
            possible.exact_side_mod3_mask(st, sc, left, right)
        },
        (Some(left), None) => possible.side_mod3_right[st][sc][left],
        (None, Some(right)) => possible.side_mod3_left[st][sc][right],
        (None, None) => possible.side_mod3_any[st][sc],
    };

    possible_pairs & required_pairs != 0
}

fn window_color_parity_possible<const S: usize, const C: usize>(
    state: State,
    tape: &Tape,
    possible: &WinPossible<S, C>,
) -> bool {
    if !WinPossible::<S, C>::color_parity_enabled() {
        return true;
    }

    let required = tape.color_parity_mask::<C>();
    if required == WinPossible::<S, C>::all_color_parity_vectors() {
        return true;
    }

    let st = state as usize;
    let sc = tape.scan as usize;
    let left = tape.left_neighbor_color().map(usize::from);
    let right = tape.right_neighbor_color().map(usize::from);

    let possible_vectors = match (left, right) {
        (Some(left), Some(right)) => {
            possible.exact_color_parity_mask(st, sc, left, right)
        },
        (Some(left), None) => possible.color_parity_right[st][sc][left],
        (None, Some(right)) => {
            possible.color_parity_left[st][sc][right]
        },
        (None, None) => possible.color_parity_any[st][sc],
    };

    possible_vectors & required != 0
}

fn step_instrs<const s: usize, const c: usize>(
    instrs: impl IntoIterator<Item = Instr>,
    config: &Config,
    blanks: &mut BlankStates,
    prepared: &BkwPrepared<s, c>,
    stepped: &mut Configs,
) -> Result<(), BackwardResult> {
    let wide_windows = prepared
        .run_windows
        .get()
        .or_else(|| prepared.wide_windows.get())
        .and_then(Option::as_ref);
    for (color, shift, state) in instrs {
        let mut tape = config.tape.clone();
        tape.backstep(shift, color)?;

        // Check this predecessor before it can affect blank-state history.
        if prepared
            .crossing_contexts
            .as_ref()
            .is_some_and(|contexts| !contexts.allows(state, &tape))
        {
            continue;
        }

        if tape.blank() {
            if state == 0 {
                return Err(Init);
            }

            if !blanks.insert(state) {
                continue;
            }
        }

        // Retain the original full-span static checks. This helper only avoids
        // the temporary `branch_indef` frontier and its instruction vectors.
        if !tape.obeys_shift_side(
            &prepared.forbid_left,
            &prepared.forbid_right,
        ) {
            continue;
        }

        if !tape.tighten_forced_blank_ends(
            prepared.left_forced_blank,
            prepared.right_forced_blank,
        ) {
            continue;
        }

        if (prepared.left_fresh_zero || prepared.right_fresh_zero)
            && !tape.enforce_fresh_zero_side_invariants(
                prepared.left_fresh_zero,
                prepared.right_fresh_zero,
            )
        {
            continue;
        }

        if wide_windows
            .is_some_and(|windows| !windows.refine(state, &mut tape))
        {
            continue;
        }

        if !prepared.phase_filters.compatible(state, &tape) {
            continue;
        }

        let required_parity = tape.required_side_parities();
        if !window_side_allows(
            state,
            &tape,
            &prepared.win_possible,
            &prepared.side_possible,
            &prepared.radius2_possible,
            required_parity,
        ) {
            continue;
        }
        let facts = TapeFacts::new(state, &tape);
        if !facts.obeys_state_triples(&prepared.side_triple_possible)
            || !facts.obeys_joint_state_triples(
                &prepared.joint_side_triple_possible,
            )
            || !tails_allow(
                state,
                &tape,
                &prepared.blank_side_possible,
                &prepared.color_tail_count,
                &prepared.pair_tail_presence,
            )
        {
            continue;
        }

        // Let the short prefix reject before compiling run and word requirements.
        if !facts
            .obeys_joint_short_possible(&prepared.joint_short_possible)
            || !facts.obeys_side_prefix_possible(
                &prepared.side_prefix_possible,
            )
            || !facts.obeys_joint_side_prefix_possible(
                &prepared.joint_side_prefix_possible,
                Some(required_parity),
            )
            || !facts.obeys_joint_side_word_prefix_possible(
                &prepared.joint_side_word_prefix_possible,
            )
        {
            continue;
        }

        stepped.push(Config::new(state, tape));
    }

    Ok(())
}

fn step_configs<const s: usize, const c: usize>(
    configs: ValidatedSteps,
    blanks: &mut BlankStates,
    prepared: &BkwPrepared<s, c>,
) -> Result<Configs, BackwardResult> {
    let mut stepped = Configs::new();

    for (instrs, config) in configs {
        // Fuse `branch_indef` into stepping. The old processing order is
        // preserved: left count-one branch, right count-one branch, original.
        let split_left = config.tape.pull_needs_count_one_split(true);
        let split_right = config.tape.pull_needs_count_one_split(false);

        if split_left && instrs.iter().any(|&(_, shift, _)| shift) {
            let mut count_1 = config.clone();
            count_1.tape.lspan.set_head_to_one();

            step_instrs::<s, c>(
                instrs.iter().copied().filter(|&(_, shift, _)| shift),
                &count_1,
                blanks,
                prepared,
                &mut stepped,
            )?;
        }

        if split_right && instrs.iter().any(|&(_, shift, _)| !shift) {
            let mut count_1 = config.clone();
            count_1.tape.rspan.set_head_to_one();

            step_instrs::<s, c>(
                instrs.iter().copied().filter(|&(_, shift, _)| !shift),
                &count_1,
                blanks,
                prepared,
                &mut stepped,
            )?;
        }

        step_instrs::<s, c>(
            instrs,
            &config,
            blanks,
            prepared,
            &mut stepped,
        )?;
    }

    Ok(stepped)
}

/**************************************/

fn halt_configs(halt_slots: &Set<Slot>) -> Configs {
    halt_slots
        .iter()
        .map(|&(state, color)| Config::init_halt(state, color))
        .collect()
}

fn erase_configs(erase_slots: &Set<Slot>) -> Configs {
    erase_slots
        .iter()
        .map(|&(state, color)| Config::init_blank(state, color))
        .collect()
}

fn zr_configs(zr_shifts: &Set<(State, Shift)>) -> Configs {
    zr_shifts
        .iter()
        .map(|&(state, shift)| Config::init_spinout(state, shift))
        .collect()
}

fn twostep_configs(twosteps: &Set<(State, (Color, Color))>) -> Configs {
    twosteps
        .iter()
        .map(|&(st, (l_co, r_co))| Config::init_twostep(st, l_co, r_co))
        .collect()
}

fn get_blanks(configs: &Configs) -> BlankStates {
    configs
        .iter()
        .filter_map(|cfg| cfg.tape.blank().then_some(cfg.state))
        .collect()
}

/**************************************/

#[expect(clippy::multiple_inherent_impl)]
impl<const s: usize, const c: usize> Prog<s, c> {
    /// Compute a sound over-approximation of the parity of the number of
    /// nonblank tape cells in each state, starting from the blank tape.
    ///
    /// A transition changes this parity exactly when one of `read` and
    /// `print` is blank and the other is nonblank. We retain only the state
    /// and this one parity bit, so every concrete run maps to a path in this
    /// finite abstract graph. Consequently, any absent parity bit is a valid
    /// invariant for backward pruning.
    fn nonblank_parity_from_blank(
        instrs: &BkwInstrs<s, c>,
    ) -> NonblankParity<s> {
        let mut possible = [0_u8; s];
        possible[0] = 0b01; // initial state, entirely blank tape

        loop {
            let mut changed = false;

            #[expect(clippy::disallowed_names)]
            for (state, row) in instrs.instrs.iter().enumerate() {
                for (read, &instruction) in row.iter().enumerate() {
                    let Some((print, _, next_state)) = instruction
                    else {
                        continue;
                    };
                    let source = possible[state];
                    if source == 0 {
                        continue;
                    }

                    let flips = (read == 0) != (print == 0);
                    let reached = if flips {
                        ((source & 0b01) << 1) | ((source & 0b10) >> 1)
                    } else {
                        source
                    };

                    let old = possible[next_state];
                    possible[next_state] |= reached;
                    changed |= possible[next_state] != old;
                }
            }

            if !changed {
                break;
            }
        }

        NonblankParity { possible }
    }

    /// Compute a sound over-approximation of which *immediate neighbor
    /// colors* can appear next to the head in each (state, scanned
    /// color), starting from the blank tape.
    ///
    /// We explore the abstract state space (q, L, S, R) where L and R
    /// are the colors immediately to the left/right of the head, and S
    /// is the scanned color. When the head moves off the 3-cell
    /// window, a known-blank outside tail exposes an exact zero;
    /// otherwise we conservatively treat the newly exposed cell as
    /// *unknown* (any color 0..c-1). This makes the analysis an
    /// over-approximation, and therefore safe for pruning: if a
    /// neighbor color is *not* possible here, it is not possible in any
    /// concrete run from blank.
    #[expect(clippy::cast_possible_truncation)]
    fn win_possible_from_blank(
        instrs: &BkwInstrs<s, c>,
        forbid_left: &[bool; c],
        forbid_right: &[bool; c],
    ) -> WinPossible<s, c> {
        // Abstract state: (st, lb, l, sc, r, rb).
        // lb/rb = whether the whole tail immediately outside the 3-cell
        // window on that side is known blank.  The cells need not be
        // unvisited: only their current colors matter to this abstraction.
        fn idx<const C: usize, const S: usize>(
            st: usize,
            lb: usize,
            l: usize,
            sc: usize,
            r: usize,
            rb: usize,
        ) -> usize {
            // st * 2 * C^3 * 2 + ...
            let mut x = st;
            x = x * 2 + lb;
            x = x * C + l;
            x = x * C + sc;
            x = x * C + r;
            x = x * 2 + rb;
            x
        }

        let total = s * 2 * c * c * c * 2;

        // All three residue projections have the same abstract control graph.
        // Keep their bitsets independent, but schedule one shared worklist.
        #[derive(Clone, Copy, Default)]
        struct Residues {
            parity: u8,
            mod3: u16,
            colors: u64,
        }

        const fn xor_side_parity_mask(side_mask: u8, xor: u8) -> u8 {
            let mut bits = side_mask;
            let mut out = 0_u8;
            while bits != 0 {
                let code = bits.trailing_zeros() as u8;
                bits &= bits - 1;
                out |= 1_u8 << (code ^ xor);
            }
            out
        }

        const fn shift_mod3_mask(
            mask: u16,
            left_add: u8,
            right_add: u8,
        ) -> u16 {
            let mut bits = mask;
            let mut out = 0_u16;
            while bits != 0 {
                let code = bits.trailing_zeros() as u8;
                bits &= bits - 1;
                let left = code % 3;
                let right = code / 3;
                let next_left = (left + left_add) % 3;
                let next_right = (right + right_add) % 3;
                let next = next_left + 3 * next_right;
                out |= 1_u16 << next;
            }
            out
        }

        const fn xor_color_parity_mask(mask: u64, xor: u8) -> u64 {
            let mut bits = mask;
            let mut out = 0_u64;
            while bits != 0 {
                let vector = bits.trailing_zeros() as u8;
                bits &= bits - 1;
                out |= 1_u64 << (vector ^ xor);
            }
            out
        }

        assert!(c <= 64, "window bitmasks support at most 64 colors");

        let mut possible = WinPossible {
            right: [[[0; c]; c]; s],
            left: [[[0; c]; c]; s],
            any: [[false; c]; s],
            side_parity: vec![0; s * c * c * c],
            side_parity_right: [[[0; c]; c]; s],
            side_parity_left: [[[0; c]; c]; s],
            side_parity_any: [[0; c]; s],
            side_mod3: vec![0; s * c * c * c],
            side_mod3_right: [[[0; c]; c]; s],
            side_mod3_left: [[[0; c]; c]; s],
            side_mod3_any: [[0; c]; s],
            color_parity: vec![0; s * c * c * c],
            color_parity_right: [[[0; c]; c]; s],
            color_parity_left: [[[0; c]; c]; s],
            color_parity_any: [[0; c]; s],
        };

        let mut visited = vec![Residues::default(); total];
        let mut processed = vec![Residues::default(); total];
        let mut queued = vec![false; total];
        let mut q = std::collections::VecDeque::new();
        let initial = idx::<c, s>(0, 1, 0, 0, 0, 1);
        visited[initial] = Residues {
            parity: 1,
            mod3: 1,
            colors: u64::from(
                WinPossible::<s, c>::color_parity_enabled(),
            ),
        };
        queued[initial] = true;
        q.push_back((0, 1, 0, 0, 0, 1));

        let push =
            |next: (usize, usize, usize, usize, usize, usize),
             mask: Residues,
             visited: &mut [Residues],
             queued: &mut [bool],
             q: &mut std::collections::VecDeque<_>| {
                let id = idx::<c, s>(
                    next.0, next.1, next.2, next.3, next.4, next.5,
                );
                let entry = &mut visited[id];
                let changed = mask.parity & !entry.parity != 0
                    || mask.mod3 & !entry.mod3 != 0
                    || mask.colors & !entry.colors != 0;
                if changed {
                    entry.parity |= mask.parity;
                    entry.mod3 |= mask.mod3;
                    entry.colors |= mask.colors;
                    if !queued[id] {
                        queued[id] = true;
                        q.push_back(next);
                    }
                }
            };

        while let Some((st, lb, l, sc, r, rb)) = q.pop_front() {
            let id = idx::<c, s>(st, lb, l, sc, r, rb);
            queued[id] = false;
            let fresh = Residues {
                parity: visited[id].parity & !processed[id].parity,
                mod3: visited[id].mod3 & !processed[id].mod3,
                colors: visited[id].colors & !processed[id].colors,
            };
            if fresh.parity == 0 && fresh.mod3 == 0 && fresh.colors == 0
            {
                continue;
            }
            processed[id].parity |= fresh.parity;
            processed[id].mod3 |= fresh.mod3;
            processed[id].colors |= fresh.colors;

            possible.right[st][sc][l] |= 1_u64 << r;
            possible.left[st][sc][r] |= 1_u64 << l;
            possible.any[st][sc] = true;
            let window = bkw_window_index::<c>(st, sc, l, r);
            possible.side_parity[window] |= fresh.parity;
            possible.side_parity_right[st][sc][l] |= fresh.parity;
            possible.side_parity_left[st][sc][r] |= fresh.parity;
            possible.side_parity_any[st][sc] |= fresh.parity;
            possible.side_mod3[window] |= fresh.mod3;
            possible.side_mod3_right[st][sc][l] |= fresh.mod3;
            possible.side_mod3_left[st][sc][r] |= fresh.mod3;
            possible.side_mod3_any[st][sc] |= fresh.mod3;
            possible.color_parity[window] |= fresh.colors;
            possible.color_parity_right[st][sc][l] |= fresh.colors;
            possible.color_parity_left[st][sc][r] |= fresh.colors;
            possible.color_parity_any[st][sc] |= fresh.colors;

            let Some((print, shift, next_state)) = instrs.get(st, sc)
            else {
                continue;
            };
            let mut color_xor = 0_u8;
            if WinPossible::<s, c>::color_parity_enabled() {
                if sc != 0 {
                    color_xor ^= 1_u8 << (sc - 1);
                }
                if print != 0 {
                    color_xor ^= 1_u8 << (print - 1);
                }
            }
            if shift {
                let next = Residues {
                    parity: xor_side_parity_mask(
                        fresh.parity,
                        u8::from(print != 0) | (u8::from(r != 0) << 1),
                    ),
                    mod3: shift_mod3_mask(
                        fresh.mod3,
                        u8::from(print != 0),
                        2 * u8::from(r != 0),
                    ),
                    colors: xor_color_parity_mask(
                        fresh.colors,
                        color_xor,
                    ),
                };
                let new_lb = usize::from(lb == 1 && l == 0);
                if rb == 1 {
                    push(
                        (next_state, new_lb, print, r, 0, 1),
                        next,
                        &mut visited,
                        &mut queued,
                        &mut q,
                    );
                } else {
                    for new_right in 0..c {
                        if !forbid_right[new_right] {
                            push(
                                (
                                    next_state, new_lb, print, r,
                                    new_right, 0,
                                ),
                                next,
                                &mut visited,
                                &mut queued,
                                &mut q,
                            );
                        }
                    }
                }
            } else {
                let next = Residues {
                    parity: xor_side_parity_mask(
                        fresh.parity,
                        u8::from(l != 0) | (u8::from(print != 0) << 1),
                    ),
                    mod3: shift_mod3_mask(
                        fresh.mod3,
                        2 * u8::from(l != 0),
                        u8::from(print != 0),
                    ),
                    colors: xor_color_parity_mask(
                        fresh.colors,
                        color_xor,
                    ),
                };
                let new_rb = usize::from(rb == 1 && r == 0);
                if lb == 1 {
                    push(
                        (next_state, 1, 0, l, print, new_rb),
                        next,
                        &mut visited,
                        &mut queued,
                        &mut q,
                    );
                } else {
                    for new_left in 0..c {
                        if !forbid_left[new_left] {
                            push(
                                (
                                    next_state, 0, new_left, l, print,
                                    new_rb,
                                ),
                                next,
                                &mut visited,
                                &mut queued,
                                &mut q,
                            );
                        }
                    }
                }
            }
        }

        possible
    }

    /// Compute a sound over-approximation of whole-side colors and adjacent
    /// pairs for each exact local window `(left, scan, right)`.
    ///
    /// The fixed point starts at the true blank window `(A, 0, 0, 0)`.  For a
    /// reachable source window, the summary itself over-approximates the color
    /// immediately beyond each known neighbor: if the right neighbor is `r`,
    /// `pairs[RIGHT][r]` contains every color that may follow it.  On an
    /// R-move we intersect that mask with the already-sound target
    /// `WinPossible` mask and propagate separately to each resulting exact
    /// target window `(print, r, new_right)`.  L-moves are symmetric.
    ///
    /// This retains local-window/whole-side correlation without increasing the
    /// forward window radius.  Copying the complete source side summaries is
    /// conservative (the moved-over neighbor may remain in the summary), while
    /// the newly pushed boundary pair is exact for the source window.
    fn side_possible_from_blank(
        instrs: &BkwInstrs<s, c>,
        win_possible: &WinPossible<s, c>,
    ) -> SidePossible<s, c> {
        assert!(c <= 64, "side bitmasks support at most 64 colors");

        let mut possible = SidePossible::new();

        {
            let mut initial = WindowSideSummary::empty();
            initial.reachable = true;
            for side in [LEFT_SIDE, RIGHT_SIDE] {
                initial.colors[side] = 1;
                initial.pairs[side][0] = 1;
            }
            let index = bkw_window_index::<c>(0, 0, 0, 0);
            possible.insert_window_by_index(index, initial);
        }

        fn merge<const S: usize, const C: usize>(
            possible: &mut SidePossible<S, C>,
            target_index: usize,
            source: WindowSideSummary<C>,
            push_side: usize,
            print: usize,
            old_neighbor: usize,
            target_left: usize,
            target_right: usize,
        ) -> bool {
            let compact = possible.lookup[target_index];

            // First reach: construct the target directly from the source
            // instead of initializing a zero summary and OR-ing every field
            // into it.
            if compact == usize::MAX {
                let mut target = source;
                target.reachable = true;
                target.colors[LEFT_SIDE] |= 1_u64 << target_left;
                target.colors[RIGHT_SIDE] |= 1_u64 << target_right;
                target.colors[push_side] |= 1_u64 << print;
                target.pairs[push_side][print] |= 1_u64 << old_neighbor;
                possible.insert_window_by_index(target_index, target);
                return true;
            }

            let target = &mut possible.windows[compact];
            let mut changed = false;

            debug_assert!(target.reachable);

            for side in [LEFT_SIDE, RIGHT_SIDE] {
                let old_colors = target.colors[side];
                target.colors[side] |= source.colors[side];
                changed |= target.colors[side] != old_colors;

                for near in 0..C {
                    let old_pairs = target.pairs[side][near];
                    target.pairs[side][near] |=
                        source.pairs[side][near];
                    changed |= target.pairs[side][near] != old_pairs;
                }
            }

            // Both exact target neighbors must occur on their respective
            // sides. Usually these bits are already inherited, but setting
            // them explicitly keeps the representation self-contained.
            let old_left_colors = target.colors[LEFT_SIDE];
            target.colors[LEFT_SIDE] |= 1_u64 << target_left;
            changed |= target.colors[LEFT_SIDE] != old_left_colors;

            let old_right_colors = target.colors[RIGHT_SIDE];
            target.colors[RIGHT_SIDE] |= 1_u64 << target_right;
            changed |= target.colors[RIGHT_SIDE] != old_right_colors;

            let old_colors = target.colors[push_side];
            target.colors[push_side] |= 1_u64 << print;
            changed |= target.colors[push_side] != old_colors;

            let old_pairs = target.pairs[push_side][print];
            target.pairs[push_side][print] |= 1_u64 << old_neighbor;
            changed |= target.pairs[push_side][print] != old_pairs;

            changed
        }

        let trans = &instrs.instrs;

        // Worklist fixed point: only revisit an exact local window when its
        // whole-side summary actually gains information. The previous
        // implementation rescanned every transition and every C^2 source
        // window after any merge anywhere in the lattice.
        let initial_index = bkw_window_index::<c>(0, 0, 0, 0);
        let mut queued = vec![false; possible.slot_count()];
        let mut q = VecDeque::new();
        queued[initial_index] = true;
        q.push_back((0_usize, 0_usize, 0_usize, 0_usize));

        while let Some((st, sc, left, right)) = q.pop_front() {
            let index = bkw_window_index::<c>(st, sc, left, right);
            queued[index] = false;

            let source = *possible.window_by_index(index);
            debug_assert!(source.reachable);

            let Some((pr, shift, ns)) = trans[st][sc] else {
                continue;
            };

            visit_window_successors(
                win_possible,
                &source,
                [left, right],
                (pr, shift, ns),
                |left, scan, right, push_side, old_neighbor| {
                    let target =
                        bkw_window_index::<c>(ns, scan, left, right);
                    if merge(
                        &mut possible,
                        target,
                        source,
                        push_side,
                        pr,
                        old_neighbor,
                        left,
                        right,
                    ) && !queued[target]
                    {
                        queued[target] = true;
                        q.push_back((ns, scan, left, right));
                    }
                },
            );
        }

        possible
    }

    /// Compute ordered whole-side triples `(a,b,c)` for every exact reachable
    /// local window.  This is the length-3 companion to `SidePossible::pairs`.
    ///
    /// Existing source triples are copied conservatively across a head move.
    /// On the side the head moves away from, the newly written cell creates an
    /// exact new boundary prefix `print, old_neighbor`; every color already
    /// allowed to follow `old_neighbor` by the source pair summary therefore
    /// supplies a sound third cell.  Pulling from the opposite side needs no
    /// special deletion: retaining triples that involved the consumed nearest
    /// cell is an over-approximation and cannot make the backward proof unsound.
    fn side_triple_possible_from_blank(
        instrs: &BkwInstrs<s, c>,
        windows: &WinPossible<s, c>,
        sides: &SidePossible<s, c>,
    ) -> SideTriplePossible<s, c> {
        let mut possible = SideTriplePossible::new();
        if !possible.enabled {
            return possible;
        }

        let trans = &instrs.instrs;

        // On the true blank tape, both oriented sides contain 000 everywhere.
        for side in [LEFT_SIDE, RIGHT_SIDE] {
            let index = SideTriplePossible::<s, c>::index(
                0, 0, 0, 0, side, 0, 0,
            );
            possible.masks[index] |= 1;
        }

        let slot_count = s * c * c * c;
        let mut queued = vec![false; slot_count];
        let mut q = VecDeque::new();
        let initial = bkw_window_index::<c>(0, 0, 0, 0);
        queued[initial] = true;
        q.push_back((0_usize, 0_usize, 0_usize, 0_usize));

        while let Some((st, scan, left, right)) = q.pop_front() {
            let source_window =
                bkw_window_index::<c>(st, scan, left, right);
            queued[source_window] = false;

            let source_side = sides.window(st, scan, left, right);
            if !source_side.reachable {
                continue;
            }

            let Some((print, shift, next_state)) = trans[st][scan]
            else {
                continue;
            };

            let merge_target =
                |target_left: usize,
                 target_scan: usize,
                 target_right: usize,
                 push_side: usize,
                 old_neighbor: usize| {
                    let target_window = bkw_window_index::<c>(
                        next_state,
                        target_scan,
                        target_left,
                        target_right,
                    );
                    let mut changed = false;

                    // Every triple wholly inside an old side remains a sound
                    // possible triple after the move.  Some copied triples on
                    // the pulled side may have involved its consumed nearest
                    // cell; keeping them is conservative.
                    for side in [LEFT_SIDE, RIGHT_SIDE] {
                        for near in 0..c {
                            for middle in 0..c {
                                let source_index =
                                    SideTriplePossible::<s, c>::index(
                                        st, scan, left, right, side,
                                        near, middle,
                                    );
                                let target_index =
                                    SideTriplePossible::<s, c>::index(
                                        next_state,
                                        target_scan,
                                        target_left,
                                        target_right,
                                        side,
                                        near,
                                        middle,
                                    );
                                let source_mask =
                                    possible.masks[source_index];
                                let old = possible.masks[target_index];
                                possible.masks[target_index] |=
                                    source_mask;
                                changed |=
                                    possible.masks[target_index] != old;
                            }
                        }
                    }

                    // The pushed side begins `print, old_neighbor, ...`.
                    // `SidePossible` already over-approximates every possible
                    // third color following that exact old neighbor.
                    let boundary =
                        source_side.pairs[push_side][old_neighbor];
                    let target_index =
                        SideTriplePossible::<s, c>::index(
                            next_state,
                            target_scan,
                            target_left,
                            target_right,
                            push_side,
                            print,
                            old_neighbor,
                        );
                    let old = possible.masks[target_index];
                    possible.masks[target_index] |= boundary;
                    changed |= possible.masks[target_index] != old;

                    if changed && !queued[target_window] {
                        queued[target_window] = true;
                        q.push_back((
                            next_state,
                            target_scan,
                            target_left,
                            target_right,
                        ));
                    }
                };

            visit_window_successors(
                windows,
                source_side,
                [left, right],
                (print, shift, next_state),
                merge_target,
            );
        }

        possible
    }

    /// Compute cross-side co-occurrence of whole-side triples for every exact
    /// reachable local window. Existing joint pairs are copied across each
    /// head move. When a new boundary triple is created on the pushed side, it
    /// is paired only with triples projected from the opposite side of the same
    /// source joint relation, rather than with the global Cartesian product of
    /// the independent side summaries.
    fn joint_side_triple_possible_from_blank(
        instrs: &BkwInstrs<s, c>,
        windows: &WinPossible<s, c>,
        sides: &SidePossible<s, c>,
    ) -> JointSideTriplePossible<s, c> {
        let mut possible = JointSideTriplePossible::new();
        if !possible.enabled {
            return possible;
        }

        let trans = &instrs.instrs;

        let blank = JointSideTriplePossible::<s, c>::triple_id(0, 0, 0);
        possible.insert_ids(0, 0, 0, 0, blank, blank);

        let slot_count = s * c * c * c;
        let mut queued = vec![false; slot_count];
        let mut q = VecDeque::new();
        let initial = bkw_window_index::<c>(0, 0, 0, 0);
        queued[initial] = true;
        q.push_back((0_usize, 0_usize, 0_usize, 0_usize));

        while let Some((st, scan, left, right)) = q.pop_front() {
            let source_window =
                bkw_window_index::<c>(st, scan, left, right);
            queued[source_window] = false;

            let source_side = sides.window(st, scan, left, right);
            if !source_side.reachable {
                continue;
            }

            let Some((print, shift, next_state)) = trans[st][scan]
            else {
                continue;
            };

            // Capture these before mutating target windows. If a transition
            // loops back to the same exact window, newly added target pairs
            // must be discovered by a later worklist iteration, not folded
            // recursively into this edge.
            let (source_left_triples, source_right_triples) =
                possible.projections(st, scan, left, right);

            let merge_target =
                |target_left: usize,
                 target_scan: usize,
                 target_right: usize,
                 push_side: usize,
                 old_neighbor: usize| {
                    let target_window = bkw_window_index::<c>(
                        next_state,
                        target_scan,
                        target_left,
                        target_right,
                    );
                    let mut changed = possible.copy_window(
                        st,
                        scan,
                        left,
                        right,
                        next_state,
                        target_scan,
                        target_left,
                        target_right,
                    );

                    for far in set_bits(
                        source_side.pairs[push_side][old_neighbor],
                    ) {
                        let new_id =
                            JointSideTriplePossible::<s, c>::triple_id(
                                print,
                                old_neighbor,
                                far,
                            );

                        let opposite = if push_side == LEFT_SIDE {
                            source_right_triples
                        } else {
                            source_left_triples
                        };
                        for other in set_bits(opposite) {
                            let (left_id, right_id) =
                                if push_side == LEFT_SIDE {
                                    (new_id, other)
                                } else {
                                    (other, new_id)
                                };
                            changed |= possible.insert_ids(
                                next_state,
                                target_scan,
                                target_left,
                                target_right,
                                left_id,
                                right_id,
                            );
                        }
                    }

                    if changed && !queued[target_window] {
                        queued[target_window] = true;
                        q.push_back((
                            next_state,
                            target_scan,
                            target_left,
                            target_right,
                        ));
                    }
                };

            visit_window_successors(
                windows,
                source_side,
                [left, right],
                (print, shift, next_state),
                merge_target,
            );
        }

        possible
    }

    /// Reachable two-run-plus-spill prefixes strictly beyond each immediate
    /// neighbor.
    ///
    /// The two sides are projected independently to keep the lattice small,
    /// but every alternative remains conditioned on the same exact
    /// `(state, left, scan, right)` window. Moving away from the tracked side
    /// prepends the old immediate neighbor; moving into it consumes one cell
    /// from the prefix. Once two complete runs have been retained, the next
    /// run is kept as a cheap color + 1/2+ spill before farther structure
    /// finally degrades to exact blank/dirty status.
    fn side_run_prefix_possible_from_blank(
        instrs: &BkwInstrs<s, c>,
        windows: &WinPossible<s, c>,
        sides: &SidePossible<s, c>,
    ) -> (SidePrefixPossible<s, c>, Vec<u64>) {
        let trans = &instrs.instrs;

        // The newly exposed opposite-side neighbor depends only on the exact
        // source window, not on which prefix alternative is being propagated.
        // Cache that intersection once per window instead of repeating the
        // SidePossible/WinPossible lookup for every worklist node.
        let mut exposed = vec![0_u64; s * c * c * c];
        for st in 0..s {
            for scan in 0..c {
                let Some((print, shift, tr)) = trans[st][scan] else {
                    continue;
                };
                for left in 0..c {
                    for right in 0..c {
                        if windows.right[st][scan][left]
                            & (1_u64 << right)
                            == 0
                        {
                            continue;
                        }

                        let source =
                            sides.window(st, scan, left, right);
                        let index = bkw_window_index::<c>(
                            st, scan, left, right,
                        );
                        exposed[index] =
                            WindowMove::new(shift, left, right, print)
                                .exposed(windows, tr, source);
                    }
                }
            }
        }

        let mut possible = SidePrefixPossible::new_run_only();
        let mut q = VecDeque::new();
        let mut seen_specific: Set<(usize, SidePrefix)> = Set::new();

        let mut push = |side: usize,
                        st: usize,
                        scan: usize,
                        left: usize,
                        right: usize,
                        prefix: SidePrefix,
                        possible: &mut SidePrefixPossible<s, c>,
                        q: &mut VecDeque<
            SidePrefixNode<SidePrefix>,
        >| {
            if windows.right[st][scan][left] & (1_u64 << right) == 0 {
                return;
            }

            // Keep the independent projection at the previous precision
            // level. Fourth-run color is reserved for the same-witness
            // joint product, where it can actually add correlation.
            let prefix = prefix.widen_far_color();

            let index = SidePrefixPossible::<s, c>::index(
                st, scan, left, right, side,
            );
            let flags = possible.flags[index];

            // Once both broad alternatives are present, this exact side is
            // universal and no later prefix can add information.
            if flags == SIDE_PREFIX_UNCONSTRAINED {
                return;
            }

            let blank = prefix == SidePrefix::blank();
            let dirty_unknown = prefix == SidePrefix::dirty_unknown();

            if blank {
                if flags & SIDE_PREFIX_HAS_BLANK != 0 {
                    return;
                }
                possible.flags[index] |= SIDE_PREFIX_HAS_BLANK;
            } else if dirty_unknown {
                if flags & SIDE_PREFIX_HAS_DIRTY_UNKNOWN != 0 {
                    return;
                }

                // `dirty_unknown()` subsumes every specific dirty prefix. The
                // only incomparable alternative is exact blank, so discard all
                // specifics in one pass and remember the broad state in a flag.
                possible.flags[index] |= SIDE_PREFIX_HAS_DIRTY_UNKNOWN;
                possible.windows[index]
                    .retain(|&old| old == SidePrefix::blank());
            } else {
                // Any specific nonblank prefix is already covered by the broad
                // dirty alternative. Otherwise only exact deduplication is
                // needed; there are no other subsumption relations.
                if flags & SIDE_PREFIX_HAS_DIRTY_UNKNOWN != 0
                    || !seen_specific.insert((index, prefix))
                {
                    return;
                }
            }

            possible.windows[index].push(prefix);

            q.push_back(SidePrefixNode {
                side,
                st,
                scan,
                left,
                right,
                prefix,
            });
        };

        for side in [LEFT_SIDE, RIGHT_SIDE] {
            push(
                side,
                0,
                0,
                0,
                0,
                SidePrefix::blank(),
                &mut possible,
                &mut q,
            );
        }

        while let Some(node) = q.pop_front() {
            let SidePrefixNode {
                side,
                st,
                scan,
                left,
                right,
                prefix,
            } = node;

            // The only event that can remove a queued specific prefix is
            // arrival of `dirty_unknown()`. Test that cached flag in O(1)
            // instead of rescanning the antichain for every popped node.
            let index = SidePrefixPossible::<s, c>::index(
                st, scan, left, right, side,
            );
            if prefix != SidePrefix::blank()
                && prefix != SidePrefix::dirty_unknown()
                && possible.has_dirty_unknown_index(index)
            {
                continue;
            }

            node.successors(
                trans,
                &exposed,
                |next, scan, left, right, prefix| {
                    push(
                        side,
                        next,
                        scan,
                        left,
                        right,
                        prefix,
                        &mut possible,
                        &mut q,
                    );
                },
            );
        }

        (possible, exposed)
    }

    #[expect(clippy::excessive_nesting)]
    fn populate_side_word_prefix_possible_from_blank(
        windows: &WinPossible<s, c>,
        trans: &Transitions<s, c>,
        exposed: &[u64],
        possible: &mut SidePrefixPossible<s, c>,
    ) {
        possible.init_word_storage();
        // A second worklist over the same exact windows retains ordered cell
        // prefixes and promotes repeated non-homogeneous words instead of
        // forgetting them after the run-prefix spill horizon. Keeping this
        // separate from the original run lattice preserves its cheap strong
        // homogeneous-run facts while adding periodic-order facts as a
        // conjunct.
        let mut word_q = VecDeque::new();

        let push_word = |side: usize,
                         st: usize,
                         scan: usize,
                         left: usize,
                         right: usize,
                         prefix: SideWordPrefix,
                         possible: &mut SidePrefixPossible<s, c>,
                         q: &mut VecDeque<
            SidePrefixNode<SideWordPrefix>,
        >| {
            if windows.right[st][scan][left] & (1_u64 << right) == 0 {
                return;
            }

            let index = SidePrefixPossible::<s, c>::index(
                st, scan, left, right, side,
            );
            let flags = possible.word_flags[index];

            // A fully unknown side is the top element of this word
            // projection; once reached, no more-specific alternative can
            // strengthen that exact window/side.
            if flags & 0b100 != 0 || flags & 0b011 == 0b011 {
                return;
            }

            if prefix.is_unconstrained() {
                possible.word_flags[index] |= 0b100;
                possible.word_windows[index].clear();
            } else if prefix.is_blank() {
                if flags & 0b001 != 0 {
                    return;
                }
                possible.word_flags[index] |= 0b001;
            } else if prefix.is_dirty_unknown() {
                if flags & 0b010 != 0 {
                    return;
                }
                possible.word_flags[index] |= 0b010;
                possible.word_windows[index].retain(|old| {
                    old.is_blank() || !old.definitely_dirty()
                });
            } else if flags & 0b010 != 0 && prefix.definitely_dirty() {
                return;
            } else {
                // The word lattice deliberately has no unbounded global
                // `seen`: a 24-cell exact literal domain can otherwise
                // explode combinatorially. Dedup in the small local
                // antichain instead.
                if possible.word_windows[index]
                    .iter()
                    .copied()
                    .any(|old| old.subsumes(prefix))
                {
                    return;
                }

                possible.word_windows[index]
                    .retain(|old| !prefix.subsumes(*old));

                if possible.word_windows[index].len()
                    >= SIDE_WORD_MAX_ALTS_PER_WINDOW
                {
                    // If a broad blank/dirty alternative is already
                    // present, joining it with another specific prefix
                    // yields full unknown immediately. Otherwise retain
                    // the longest cell prefix guaranteed by every exact
                    // alternative. `from_literal` can promote that common
                    // prefix straight back to a periodic word.
                    let joined = if flags != 0 {
                        SideWordPrefix::unknown()
                    } else {
                        let mut cells = [0; SIDE_WORD_LITERAL_CELLS];
                        let mut common = prefix
                            .guaranteed_len()
                            .min(SIDE_WORD_LITERAL_CELLS);

                        for old in &possible.word_windows[index] {
                            common = common.min(old.guaranteed_len());
                        }

                        let mut keep = 0_usize;
                        while keep < common {
                            let Some(color) =
                                prefix.guaranteed_cell(keep)
                            else {
                                break;
                            };
                            if possible.word_windows[index].iter().any(
                                |old| {
                                    old.guaranteed_cell(keep)
                                        != Some(color)
                                },
                            ) {
                                break;
                            }
                            cells[keep] = color;
                            keep += 1;
                        }

                        if keep == 0 {
                            SideWordPrefix::unknown()
                        } else {
                            SideWordPrefix::from_literal(
                                cells,
                                keep,
                                SideWordTail::Unknown,
                            )
                        }
                    };

                    possible.word_windows[index].clear();
                    if joined.is_unconstrained() {
                        possible.word_flags[index] |= 0b100;
                    }
                    possible.word_windows[index].push(joined);
                    q.push_back(SidePrefixNode {
                        side,
                        st,
                        scan,
                        left,
                        right,
                        prefix: joined,
                    });
                    return;
                }
            }

            possible.word_windows[index].push(prefix);
            q.push_back(SidePrefixNode {
                side,
                st,
                scan,
                left,
                right,
                prefix,
            });
        };

        for side in [LEFT_SIDE, RIGHT_SIDE] {
            push_word(
                side,
                0,
                0,
                0,
                0,
                SideWordPrefix::blank(),
                possible,
                &mut word_q,
            );
        }

        while let Some(node) = word_q.pop_front() {
            let SidePrefixNode {
                side,
                st,
                scan,
                left,
                right,
                prefix,
            } = node;

            let index = SidePrefixPossible::<s, c>::index(
                st, scan, left, right, side,
            );

            // A local join can remove many already-queued exact literals.
            // Do not keep propagating those stale nodes after their window has
            // been replaced by a broader common-prefix representative.
            if !possible.word_windows[index].contains(&prefix) {
                continue;
            }

            if !prefix.is_unconstrained()
                && possible.word_has_unknown_index(index)
            {
                continue;
            }
            if !prefix.is_blank()
                && !prefix.is_dirty_unknown()
                && prefix.definitely_dirty()
                && possible.word_flags[index] & 0b010 != 0
            {
                continue;
            }

            node.successors(
                trans,
                exposed,
                |next, scan, left, right, prefix| {
                    push_word(
                        side,
                        next,
                        scan,
                        left,
                        right,
                        prefix,
                        possible,
                        &mut word_q,
                    );
                },
            );
        }
    }
}

#[expect(clippy::multiple_inherent_impl)]
impl<const S: usize, const C: usize> Prog<S, C> {
    #[expect(clippy::cast_possible_truncation)]
    fn joint_short_possible_from_blank(
        instrs: &BkwInstrs<S, C>,
        windows: &WinPossible<S, C>,
        radius2: &Radius2Possible<S, C>,
    ) -> JointShortPossible<S, C> {
        let trans = &instrs.instrs;

        let mut possible = JointShortPossible::new();
        let mut q = VecDeque::new();
        let mut seen: Set<JointShortNode> = Set::new();

        let push =
            |node: JointShortNode,
             possible: &mut JointShortPossible<S, C>,
             seen: &mut Set<JointShortNode>,
             q: &mut VecDeque<JointShortNode>| {
                if windows.right[node.st][node.scan][node.left]
                    & (1_u64 << node.right)
                    == 0
                    || !radius2.joint_short_compatible(
                        node.st,
                        node.scan,
                        node.left,
                        node.right,
                        node.prefix,
                    )
                {
                    return;
                }
                if !seen.insert(node) {
                    return;
                }

                let index = bkw_window_index::<C>(
                    node.st, node.scan, node.left, node.right,
                );
                possible.windows[index].push(node.prefix);
                q.push_back(node);
            };

        push(
            JointShortNode {
                st: 0,
                scan: 0,
                left: 0,
                right: 0,
                prefix: JointShortPrefix::blank(),
            },
            &mut possible,
            &mut seen,
            &mut q,
        );

        while let Some(node) = q.pop_front() {
            let Some((print, shift, tr)) = trans[node.st][node.scan]
            else {
                continue;
            };

            let step =
                WindowMove::new(shift, node.left, node.right, print);
            let [pushed, pulled] =
                step.orient(node.prefix.left, node.prefix.right);
            let pushed = pushed.prepend(step.buried as Color);
            pulled.for_each_pull::<C>(|color, tail| {
                let [left, right] = step.neighbors(usize::from(color));
                let [l, r] = step.orient(pushed, tail);
                push(
                    JointShortNode {
                        st: tr,
                        scan: step.scan,
                        left,
                        right,
                        prefix: JointShortPrefix { left: l, right: r },
                    },
                    &mut possible,
                    &mut seen,
                    &mut q,
                );
            });
        }

        possible
    }

    #[expect(clippy::cast_possible_truncation)]
    fn joint_side_prefix_possible_from_blank(
        instrs: &BkwInstrs<S, C>,
        windows: &WinPossible<S, C>,
        track_parity: bool,
    ) -> JointSidePrefixPossible<S, C> {
        let trans = &instrs.instrs;

        let mut possible = JointSidePrefixPossible::new(track_parity);
        let mut q = VecDeque::new();

        let push =
            |mut node: JointSidePrefixNode,
             possible: &mut JointSidePrefixPossible<S, C>,
             q: &mut VecDeque<JointSidePrefixNode>| {
                if windows.right[node.st][node.scan][node.left]
                    & (1_u64 << node.right)
                    == 0
                {
                    return;
                }

                let index = bkw_window_index::<C>(
                    node.st, node.scan, node.left, node.right,
                );

                if possible.far_color_widened[index] {
                    node.prefix = node.prefix.widen_far_colors();
                }
                if possible.spill_widened[index] {
                    node.prefix = node.prefix.widen_spill_counts();
                }

                // A bucket that crossed the shape-antichain cap stays widened
                // forever, but its surviving whole-side parity relation can
                // still grow as more forward paths reach the same window.
                if possible.overflowed[index] {
                    let alts = &mut possible.windows[index];
                    debug_assert_eq!(alts.len(), 1);
                    let old_mask = alts[0].parity_mask();
                    let new_mask = old_mask | node.prefix.parity_mask();
                    if new_mask == old_mask {
                        return;
                    }

                    let widened = JointSidePrefix::Unknown {
                        parity_mask: new_mask,
                    };
                    alts[0] = widened;
                    q.push_back(JointSidePrefixNode {
                        prefix: widened,
                        ..node
                    });
                    return;
                }

                let alts = &mut possible.windows[index];
                let Some(inserted) =
                    insert_joint_side_prefix_alt(alts, node.prefix)
                else {
                    return;
                };
                node.prefix = inserted;

                if alts.len() <= JOINT_SIDE_PREFIX_MAX_ALTS_PER_WINDOW {
                    q.push_back(node);
                    return;
                }

                if !possible.far_color_widened[index] {
                    // Ordered fourth-run color is deliberately the cheapest
                    // precision layer. Drop its order first while retaining the
                    // color in the merged far-tail mask.
                    widen_joint_side_prefix_alts_in_place(
                        alts,
                        JointSidePrefix::widen_far_colors,
                    );
                    possible.far_color_widened[index] = true;

                    if alts.len()
                        <= JOINT_SIDE_PREFIX_MAX_ALTS_PER_WINDOW
                    {
                        for &prefix in alts.iter() {
                            q.push_back(JointSidePrefixNode {
                                prefix,
                                ..node
                            });
                        }
                        return;
                    }
                }

                if !possible.spill_widened[index] {
                    // If fourth-color widening was insufficient, recover the
                    // old 1/2+ spill-count quotient before giving up all shape.
                    widen_joint_side_prefix_alts_in_place(
                        alts,
                        JointSidePrefix::widen_spill_counts,
                    );
                    possible.spill_widened[index] = true;

                    if alts.len()
                        <= JOINT_SIDE_PREFIX_MAX_ALTS_PER_WINDOW
                    {
                        for &prefix in alts.iter() {
                            q.push_back(JointSidePrefixNode {
                                prefix,
                                ..node
                            });
                        }
                        return;
                    }
                }

                let parity_mask = if possible.track_parity {
                    alts.iter().copied().fold(0_u8, |mask, alt| {
                        mask | alt.parity_mask()
                    })
                } else {
                    0b1111
                };

                let widened = JointSidePrefix::Unknown { parity_mask };
                alts.clear();
                alts.push(widened);
                possible.overflowed[index] = true;
                q.push_back(JointSidePrefixNode {
                    prefix: widened,
                    ..node
                });
            };

        push(
            JointSidePrefixNode {
                st: 0,
                scan: 0,
                left: 0,
                right: 0,
                prefix: JointSidePrefix::blank(track_parity),
            },
            &mut possible,
            &mut q,
        );

        while let Some(node) = q.pop_front() {
            let index = bkw_window_index::<C>(
                node.st, node.scan, node.left, node.right,
            );
            if !possible.windows[index].contains(&node.prefix) {
                continue;
            }

            let Some((print, shift, tr)) = trans[node.st][node.scan]
            else {
                continue;
            };

            let next_parity = if possible.track_parity {
                advance_joint_side_parity(
                    node.prefix.parity_mask(),
                    shift,
                    print,
                    node.left,
                    node.right,
                )
            } else {
                0b1111
            };

            let step =
                WindowMove::new(shift, node.left, node.right, print);
            let allowed = step.allowed(windows, tr);
            let mut emit = |color, prefix| {
                let [left, right] = step.neighbors(color);
                push(
                    JointSidePrefixNode {
                        st: tr,
                        scan: step.scan,
                        left,
                        right,
                        prefix,
                    },
                    &mut possible,
                    &mut q,
                );
            };
            match node.prefix {
                JointSidePrefix::Unknown { .. } => {
                    for color in set_bits(allowed) {
                        emit(
                            color,
                            JointSidePrefix::Unknown {
                                parity_mask: next_parity,
                            },
                        );
                    }
                },
                JointSidePrefix::Specific {
                    left,
                    right,
                    far_colors,
                    ..
                } => {
                    let [pushed, pulled] = step.orient(left, right);
                    let [push_far, pull_far] =
                        step.orient(far_colors[0], far_colors[1]);
                    // Preserve pull-major order and keep the bounded fanout on the stack.
                    let mut alternatives =
                        [(SidePrefix::blank(), 0_u64);
                            SIDE_PREFIX_MAX_PREPEND_ALTS];
                    let mut len = 0;
                    let buried = step.buried as Color;
                    pushed.for_each_prepend(buried, |prefix| {
                        alternatives[len] = (
                            prefix,
                            pushed.far_colors_after_prepend(
                                buried, prefix, push_far,
                            ),
                        );
                        len += 1;
                    });
                    pulled.for_each_pull::<C>(|color, tail| {
                        if !pulled.unknown_pull_color_possible(
                            pull_far, color,
                        ) || allowed & (1_u64 << usize::from(color))
                            == 0
                        {
                            return;
                        }
                        let residual = pulled
                            .far_colors_after_pull(tail, pull_far);
                        for &(prefix, far) in &alternatives[..len] {
                            let [left, right] =
                                step.orient(prefix, tail);
                            emit(
                                usize::from(color),
                                JointSidePrefix::Specific {
                                    left,
                                    right,
                                    parity_mask: next_parity,
                                    far_colors: step
                                        .orient(far, residual),
                                },
                            );
                        }
                    });
                },
            }
        }

        possible
    }

    #[expect(clippy::cast_possible_truncation)]
    fn joint_side_word_prefix_possible_from_blank(
        instrs: &BkwInstrs<S, C>,
        windows: &WinPossible<S, C>,
    ) -> JointSideWordPrefixPossible<S, C> {
        let trans = &instrs.instrs;

        let mut possible = JointSideWordPrefixPossible::new();
        let mut q = VecDeque::new();

        let push =
            |node: JointSideWordPrefixNode,
             possible: &mut JointSideWordPrefixPossible<S, C>,
             q: &mut VecDeque<JointSideWordPrefixNode>| {
                if windows.right[node.st][node.scan][node.left]
                    & (1_u64 << node.right)
                    == 0
                {
                    return;
                }

                let index = bkw_window_index::<C>(
                    node.st, node.scan, node.left, node.right,
                );
                let alts = &mut possible.windows[index];

                if alts
                    .iter()
                    .copied()
                    .any(|old| old.subsumes(node.prefix))
                {
                    return;
                }
                alts.retain(|&old| !node.prefix.subsumes(old));

                if node.prefix != JointSideWordPrefix::Unknown
                    && alts.len() >= JOINT_SIDE_WORD_MAX_ALTS_PER_WINDOW
                {
                    alts.clear();
                    alts.push(JointSideWordPrefix::Unknown);
                    q.push_back(JointSideWordPrefixNode {
                        prefix: JointSideWordPrefix::Unknown,
                        ..node
                    });
                    return;
                }

                alts.push(node.prefix);
                q.push_back(node);
            };

        push(
            JointSideWordPrefixNode {
                st: 0,
                scan: 0,
                left: 0,
                right: 0,
                prefix: JointSideWordPrefix::blank(),
            },
            &mut possible,
            &mut q,
        );

        while let Some(node) = q.pop_front() {
            let index = bkw_window_index::<C>(
                node.st, node.scan, node.left, node.right,
            );
            if !possible.windows[index].contains(&node.prefix) {
                continue;
            }

            let Some((print, shift, tr)) = trans[node.st][node.scan]
            else {
                continue;
            };

            let step =
                WindowMove::new(shift, node.left, node.right, print);
            let allowed = step.allowed(windows, tr);
            let mut emit = |color, prefix| {
                let [left, right] = step.neighbors(color);
                push(
                    JointSideWordPrefixNode {
                        st: tr,
                        scan: step.scan,
                        left,
                        right,
                        prefix,
                    },
                    &mut possible,
                    &mut q,
                );
            };
            match node.prefix {
                JointSideWordPrefix::Unknown => {
                    for color in set_bits(allowed) {
                        emit(color, JointSideWordPrefix::Unknown);
                    }
                },
                JointSideWordPrefix::Specific { left, right } => {
                    let [pushed, pulled] = step.orient(left, right);
                    let pushed = pushed.prepend(step.buried as Color);
                    pulled.for_each_pull::<C>(|color, tail| {
                        if allowed & (1_u64 << usize::from(color)) != 0
                        {
                            let [left, right] =
                                step.orient(pushed, tail);
                            emit(
                                usize::from(color),
                                JointSideWordPrefix::Specific {
                                    left,
                                    right,
                                },
                            );
                        }
                    });
                },
            }
        }

        possible
    }
}

/**************************************/

#[derive(Clone)]
struct Config {
    state: State,
    tape: Tape,
}

impl Config {
    const fn new(state: State, tape: Tape) -> Self {
        Self { state, tape }
    }

    const fn init_halt(state: State, color: Color) -> Self {
        Self::new(state, Tape::init_halt(color))
    }

    const fn init_blank(state: State, color: Color) -> Self {
        Self::new(state, Tape::init_blank(color))
    }

    const fn init_spinout(state: State, shift: Shift) -> Self {
        Self::new(state, Tape::init_spinout(shift))
    }

    fn init_twostep(state: State, l_co: Color, r_co: Color) -> Self {
        Self::new(state, Tape::init_twostep(l_co, r_co))
    }
}

impl fmt::Display for Config {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let tape = &self.tape;
        let slot = (self.state, tape.scan).show();

        write!(f, "{slot} | {tape}")
    }
}

/**************************************/

#[derive(Clone, PartialEq, Eq, Hash)]
enum TapeEnd {
    Blanks,
    Unknown,
}

type Count = u8;

/// A run count used only by the backward prover.
///
/// `Exact(n)` denotes exactly `n` cells. `AtLeast(n)` denotes an arbitrary
/// finite run of at least `n` cells.  Keeping the lower bound allows a run
/// created as `c..` to become `c^2..`, `c^3..`, ... as definite cells are
/// prepended, rather than losing that information forever.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum BlockCount {
    Exact(Count),
    AtLeast(Count),
}

impl BlockCount {
    const fn exact(count: Count) -> Self {
        debug_assert!(count > 0);
        Self::Exact(count)
    }

    const fn at_least(count: Count) -> Self {
        debug_assert!(count > 0);
        Self::AtLeast(count)
    }

    const fn minimum(self) -> Count {
        match self {
            Self::Exact(count) | Self::AtLeast(count) => count,
        }
    }

    const fn is_single(self) -> bool {
        matches!(self, Self::Exact(1))
    }

    const fn is_indef(self) -> bool {
        matches!(self, Self::AtLeast(_))
    }

    const fn can_be_one(self) -> bool {
        matches!(self, Self::AtLeast(1))
    }

    fn add_exact(&mut self, add: Count) -> Result<(), BackwardResult> {
        debug_assert!(add > 0);
        *self = match *self {
            Self::Exact(count) => {
                Self::Exact(count.checked_add(add).ok_or(CountLimit)?)
            },
            Self::AtLeast(count) => {
                Self::AtLeast(count.checked_add(add).ok_or(CountLimit)?)
            },
        };
        Ok(())
    }

    fn add_at_least(
        &mut self,
        add: Count,
    ) -> Result<(), BackwardResult> {
        debug_assert!(add > 0);
        let count =
            self.minimum().checked_add(add).ok_or(CountLimit)?;
        *self = Self::AtLeast(count);
        Ok(())
    }

    /// Remove one definitely present cell.
    ///
    /// `AtLeast(1)` is used only on the residual branch where the concrete
    /// run had length at least two, so its residual is again `AtLeast(1)`.
    const fn decrement_after_pull(&mut self) {
        *self = match *self {
            Self::Exact(count) => {
                debug_assert!(count > 1);
                Self::Exact(count - 1)
            },
            Self::AtLeast(1) => Self::AtLeast(1),
            Self::AtLeast(count) => Self::AtLeast(count - 1),
        };
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Block {
    color: Color,
    count: BlockCount,
}

impl Block {
    const fn exact(color: Color, count: Count) -> Self {
        Self {
            color,
            count: BlockCount::exact(count),
        }
    }

    const fn at_least(color: Color, count: Count) -> Self {
        Self {
            color,
            count: BlockCount::at_least(count),
        }
    }

    const fn first_color(&self) -> Color {
        self.color
    }

    const fn blank(&self) -> bool {
        self.color == 0
    }

    const fn contains_nonblank(&self) -> bool {
        self.color != 0
    }
}

impl fmt::Display for Block {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let color = self.color;
        match self.count {
            BlockCount::Exact(1) => write!(f, "{color}"),
            BlockCount::Exact(n) => write!(f, "{color}^{n}"),
            BlockCount::AtLeast(1) => write!(f, "{color}.."),
            BlockCount::AtLeast(n) => write!(f, "{color}^{n}.."),
        }
    }
}

/// Consecutive runs have distinct colors. The nearest run is last.
#[derive(Clone, PartialEq, Eq, Hash)]
struct SpanT {
    blocks: Vec<Block>,
}

impl SpanT {
    const fn init_blank() -> Self {
        Self { blocks: vec![] }
    }

    const fn len(&self) -> usize {
        self.blocks.len()
    }

    const fn blank(&self) -> bool {
        self.blocks.is_empty()
    }

    fn iter(&self) -> impl DoubleEndedIterator<Item = &Block> {
        self.blocks.iter().rev()
    }

    fn first(&self) -> Option<&Block> {
        self.blocks.last()
    }

    fn first_mut(&mut self) -> Option<&mut Block> {
        self.blocks.last_mut()
    }

    fn push_exact(
        &mut self,
        color: Color,
        count: Count,
    ) -> Result<(), BackwardResult> {
        if let Some(Block {
            color: near_color,
            count: near_count,
        }) = self.first_mut()
            && *near_color == color
        {
            return near_count.add_exact(count);
        }

        self.blocks.push(Block::exact(color, count));
        Ok(())
    }

    fn push_at_least(
        &mut self,
        color: Color,
        count: Count,
    ) -> Result<(), BackwardResult> {
        if let Some(Block {
            color: near_color,
            count: near_count,
        }) = self.first_mut()
            && *near_color == color
        {
            return near_count.add_at_least(count);
        }

        self.blocks.push(Block::at_least(color, count));
        Ok(())
    }

    #[cfg(test)]
    fn push_block(
        &mut self,
        block: &Block,
    ) -> Result<(), BackwardResult> {
        match block.count {
            BlockCount::Exact(n) => self.push_exact(block.color, n),
            BlockCount::AtLeast(n) => {
                self.push_at_least(block.color, n)
            },
        }
    }

    fn pull_one(&mut self) {
        let Some(head) = self.first_mut() else {
            return;
        };
        if head.count.is_single() {
            self.blocks.pop();
        } else {
            head.count.decrement_after_pull();
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Span {
    span: SpanT,
    end: TapeEnd,
}

impl Span {
    // These thresholds schedule a proof attempt only. They never
    // change the represented set of tapes or discard a configuration.
    fn needs_saturation(&self) -> bool {
        // Five copies of a nonconstant word have at least ten runs.
        self.span.len() >= 10
            || self.span.first().is_some_and(|b| b.count.minimum() >= 8)
            || self
                .span
                .iter()
                .filter(|b| b.count.is_indef())
                .nth(2)
                .is_some()
    }

    fn known_prefix<const N: usize>(&self) -> ([Color; N], usize) {
        let mut cells = [0; N];
        if N == 0 {
            return (cells, 0);
        }
        let mut len = 0;
        for block in self.span.iter() {
            let end = (len + usize::from(block.count.minimum())).min(N);
            cells[len..end].fill(block.color);
            len = end;
            if len == N || block.count.is_indef() {
                return (cells, len);
            }
        }
        if self.end == TapeEnd::Blanks {
            len = cells.len();
        }
        (cells, len)
    }

    const fn init_blank() -> Self {
        Self {
            span: SpanT::init_blank(),
            end: TapeEnd::Blanks,
        }
    }

    const fn init_unknown() -> Self {
        Self {
            span: SpanT::init_blank(),
            end: TapeEnd::Unknown,
        }
    }

    fn init_unknown_with(color: Color) -> Self {
        let mut span = Self {
            span: SpanT::init_blank(),
            end: TapeEnd::Unknown,
        };

        span.push_single(color)
            .expect("single cell cannot overflow an empty span");

        span
    }

    const fn end_str(&self) -> &str {
        match self.end {
            TapeEnd::Blanks => "0+",
            TapeEnd::Unknown => "?",
        }
    }

    fn blank(&self) -> bool {
        self.span.iter().all(Block::blank)
    }

    fn matches_color(&self, print: Color) -> bool {
        #[expect(clippy::unnecessary_lazy_evaluations)]
        self.span.first().map_or_else(
            || match self.end {
                TapeEnd::Blanks => print == 0,
                TapeEnd::Unknown => true,
            },
            |block| block.first_color() == print,
        )
    }

    fn pull(&mut self) {
        self.span.pull_one();
    }

    fn push_single(
        &mut self,
        color: Color,
    ) -> Result<(), BackwardResult> {
        if self.span.first().is_none()
            && color == 0
            && self.end == TapeEnd::Blanks
        {
            return Ok(());
        }

        self.span.push_exact(color, 1)
    }

    fn push_indef(
        &mut self,
        color: Color,
    ) -> Result<(), BackwardResult> {
        if color == 0
            && self.span.blank()
            && self.end == TapeEnd::Blanks
        {
            return Ok(());
        }

        self.span.push_at_least(color, 1)
    }

    fn set_head_to_one(&mut self) {
        let block = self.span.first_mut().unwrap();
        debug_assert!(block.count.can_be_one());
        block.count = BlockCount::Exact(1);
    }

    /// If this span's end is known to be all blanks (`0+`), then any explicit
    /// trailing blank blocks at the *far* end are redundant and can be dropped.
    ///
    /// This keeps canonical forms like `0+ 0 [x] ?` from persisting as distinct
    /// configurations; it becomes `0+ [x] ?`.
    fn absorb_trailing_blanks(&mut self) {
        if self.end != TapeEnd::Blanks {
            return;
        }

        while self.span.blocks.first().is_some_and(Block::blank) {
            self.span.blocks.remove(0);
        }
    }
}

#[expect(clippy::multiple_inherent_impl)]
impl Span {
    fn explicit_nonblank(&self) -> bool {
        self.span.iter().any(Block::contains_nonblank)
    }

    #[expect(clippy::cast_possible_truncation)]
    fn tail_color_count_masks<const C: usize>(&self) -> [u8; C] {
        let mut minimum = [0_u8; C];
        let mut variable = [self.end == TapeEnd::Unknown; C];
        let mut first_block = true;

        for Block { color, count } in self.span.iter() {
            let color = *color as usize;
            if color != 0 {
                // Tail summaries are strictly beyond the immediate
                // neighbor. Remove that cell before applying the 2+
                // cap; capping first would turn a true tail count of
                // 2+ into an unsound exact-one requirement for a near
                // run of length at least three.
                let contribution = usize::from(count.minimum())
                    .saturating_sub(usize::from(first_block));
                minimum[color] = minimum[color]
                    .saturating_add(contribution.min(2) as u8)
                    .min(2);
                variable[color] |= count.is_indef();
            }

            first_block = false;
        }

        let mut out = [0_u8; C];
        for color in 1..C {
            out[color] = match (minimum[color], variable[color]) {
                (2, _) => 0b100,
                (1, true) => 0b110,
                (0, true) => 0b111,
                (count, false) => 1_u8 << count,
                _ => unreachable!(),
            };
        }
        out
    }

    /// Exact nonblank residue modulo `modulus`, or `None` if an unknown end or
    /// an indefinite nonblank run makes the residue unconstrained.
    fn nonblank_residue(&self, modulus: u8) -> Option<u8> {
        if self.end == TapeEnd::Unknown {
            return None;
        }

        let mut residue = 0_u8;
        for Block { color, count } in self.span.iter() {
            if *color == 0 {
                continue;
            }
            match count {
                BlockCount::Exact(count) => {
                    residue = (residue + count % modulus) % modulus;
                },
                BlockCount::AtLeast(_) => return None,
            }
        }
        Some(residue)
    }

    fn colors_allowed<const C: usize>(
        &self,
        forbidden: &[bool; C],
    ) -> bool {
        self.span.iter().all(|b| !forbidden[b.color as usize])
    }

    fn fresh_zero_order_valid(&self) -> (bool, bool) {
        let mut seen_zero = false;

        for block in self.span.iter() {
            if seen_zero && block.color != 0 {
                return (false, true);
            }
            seen_zero |= block.color == 0;
        }

        (true, seen_zero)
    }
}

/**************************************/

#[derive(Clone, PartialEq, Eq)]
struct Tape {
    scan: Color,
    lspan: Span,
    rspan: Span,
}

impl fmt::Display for Tape {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "{} {} {}",
            self.lspan.end_str(),
            self.lspan
                .span
                .iter()
                .rev()
                .map(ToString::to_string)
                .chain(once(format!("[{}]", self.scan)))
                .chain(self.rspan.span.iter().map(ToString::to_string))
                .collect::<Vec<_>>()
                .join(" "),
            self.rspan.end_str(),
        )
    }
}

impl Tape {
    const fn init_halt(scan: Color) -> Self {
        Self {
            scan,
            lspan: Span::init_unknown(),
            rspan: Span::init_unknown(),
        }
    }

    const fn init_blank(scan: Color) -> Self {
        Self {
            scan,
            lspan: Span::init_blank(),
            rspan: Span::init_blank(),
        }
    }

    const fn init_spinout(dir: Shift) -> Self {
        if dir {
            Self::init_r_spinout()
        } else {
            Self::init_l_spinout()
        }
    }

    const fn init_r_spinout() -> Self {
        Self {
            scan: 0,
            lspan: Span::init_unknown(),
            rspan: Span::init_blank(),
        }
    }

    const fn init_l_spinout() -> Self {
        Self {
            scan: 0,
            lspan: Span::init_blank(),
            rspan: Span::init_unknown(),
        }
    }

    fn init_twostep(l_co: Color, r_co: Color) -> Self {
        Self {
            scan: l_co,
            lspan: Span::init_unknown(),
            rspan: Span::init_unknown_with(r_co),
        }
    }

    fn blank(&self) -> bool {
        self.scan == 0 && self.lspan.blank() && self.rspan.blank()
    }

    /// Check whole-side facts against the same-run forward abstraction.
    ///
    /// A backward span can prove one of three things about each side:
    /// - wholly blank (`0+` with no explicit nonblank),
    /// - definitely dirty (some explicit nonblank), or
    /// - unknown.
    ///
    /// The cheap state/scan status table is checked first, then the same status
    /// requirement must coexist with a compatible exact local window. Exact
    /// blank single-side facts additionally retain the stronger excursion-based
    /// halfblank checks.
    fn obeys_blank_side_possible<const S: usize, const C: usize>(
        &self,
        state: State,
        possible: &BlankSidePossible<S, C>,
    ) -> bool {
        #[derive(Clone, Copy)]
        enum RequiredStatus {
            Blank,
            Dirty,
            Unknown,
        }

        fn status(span: &Span) -> RequiredStatus {
            // One pass over explicit blocks.  An explicit nonblank proves the
            // side dirty even when the far end is unknown; otherwise a blank
            // end proves the whole side blank.
            if span.explicit_nonblank() {
                RequiredStatus::Dirty
            } else if span.end == TapeEnd::Blanks {
                RequiredStatus::Blank
            } else {
                RequiredStatus::Unknown
            }
        }

        const fn allowed_status_mask(
            left: RequiredStatus,
            right: RequiredStatus,
        ) -> u8 {
            use RequiredStatus::{Blank, Dirty, Unknown};

            match (left, right) {
                (Blank, Blank) => 1_u8 << BOTH_BLANK_FLAGS,
                (Blank, Dirty) => 1_u8 << LEFT_BLANK_FLAG,
                (Blank, Unknown) => {
                    (1_u8 << LEFT_BLANK_FLAG)
                        | (1_u8 << BOTH_BLANK_FLAGS)
                },
                (Dirty, Blank) => 1_u8 << RIGHT_BLANK_FLAG,
                (Dirty, Dirty) => 1_u8,
                (Dirty, Unknown) => 1_u8 | (1_u8 << RIGHT_BLANK_FLAG),
                (Unknown, Blank) => {
                    (1_u8 << RIGHT_BLANK_FLAG)
                        | (1_u8 << BOTH_BLANK_FLAGS)
                },
                (Unknown, Dirty) => 1_u8 | (1_u8 << LEFT_BLANK_FLAG),
                (Unknown, Unknown) => 0b1111,
            }
        }

        let st = state as usize;
        let sc = self.scan as usize;
        let left_status = status(&self.lspan);
        let right_status = status(&self.rspan);

        // No whole-side fact is known, so this abstraction cannot add any
        // pruning.  In particular avoid the C/C^2 exact-window scan common in
        // halt cones with two unknown tails.
        if matches!(left_status, RequiredStatus::Unknown)
            && matches!(right_status, RequiredStatus::Unknown)
        {
            return true;
        }

        let known_left = self.left_neighbor_color().map(usize::from);
        let known_right = self.right_neighbor_color().map(usize::from);

        if matches!(left_status, RequiredStatus::Blank) {
            let inward = possible.left_half[st][sc];
            let halfblank_ok = known_right
                .map_or(inward != 0, |right| {
                    inward & (1_u64 << right) != 0
                });
            if !halfblank_ok {
                return false;
            }
        }
        if matches!(right_status, RequiredStatus::Blank) {
            let inward = possible.right_half[st][sc];
            let halfblank_ok = known_left.map_or(inward != 0, |left| {
                inward & (1_u64 << left) != 0
            });
            if !halfblank_ok {
                return false;
            }
        }

        let allowed = allowed_status_mask(left_status, right_status);
        if possible.joint.any[st][sc] & allowed == 0 {
            return false;
        }

        let matches_window = |left: usize, right: usize| {
            possible.joint.window_mask(st, sc, left, right) & allowed
                != 0
        };

        any_matching_window::<C>(
            known_left,
            known_right,
            matches_window,
        )
    }

    /// Check capped per-color tail counts and pairwise same-run presence.
    ///
    /// Each color first gets the stronger independent `0 / 1 / 2+` count
    /// check on both tails. The same count requirements are then coarsened to
    /// absent/present masks for the pairwise same-run filter, so the stronger
    /// count layer does not add another backward tape scan.
    fn obeys_tail_presence<const S: usize, const C: usize>(
        &self,
        state: State,
        count: &ColorTailCountPossible<S, C>,
        pair: &PairTailPresencePossible<S, C>,
    ) -> bool {
        /// Nine-bit set of allowed `(left_count, right_count)` statuses.
        /// Status is `left_count + 3 * right_count`.
        const fn count_allowed_mask(left: u8, right: u8) -> u16 {
            let mut out = 0_u16;
            let mut l = 0_u8;
            while l < 3 {
                if left & (1_u8 << l) != 0 {
                    let mut r = 0_u8;
                    while r < 3 {
                        if right & (1_u8 << r) != 0 {
                            out |= 1_u16 << (l + 3 * r);
                        }
                        r += 1;
                    }
                }
                l += 1;
            }
            out
        }

        /// Coarsen capped count masks to the old four-state presence product.
        const fn presence_allowed_mask(left: u8, right: u8) -> u8 {
            let left_absent = left & 0b001 != 0;
            let left_present = left & 0b110 != 0;
            let right_absent = right & 0b001 != 0;
            let right_present = right & 0b110 != 0;

            let mut out = 0_u8;
            if left_absent && right_absent {
                out |= 1 << 0;
            }
            if left_present && right_absent {
                out |= 1 << 1;
            }
            if left_absent && right_present {
                out |= 1 << 2;
            }
            if left_present && right_present {
                out |= 1 << 3;
            }
            out
        }

        /// Lift two four-state single-color presence masks to the 16-state
        /// pair mask. Pair status is `a_status | (b_status << 2)`.
        const fn pair_allowed_mask(a: u8, b: u8) -> u16 {
            let a = a as u16;
            let mut out = 0_u16;
            if b & 0b0001 != 0 {
                out |= a;
            }
            if b & 0b0010 != 0 {
                out |= a << 4;
            }
            if b & 0b0100 != 0 {
                out |= a << 8;
            }
            if b & 0b1000 != 0 {
                out |= a << 12;
            }
            out
        }

        let st = state as usize;
        let sc = self.scan as usize;
        let left_neighbor = self.left_neighbor_color().map(usize::from);
        let right_neighbor =
            self.right_neighbor_color().map(usize::from);

        let left_counts = self.lspan.tail_color_count_masks::<C>();
        let right_counts = self.rspan.tail_color_count_masks::<C>();
        let mut presence_allowed = [0b1111_u8; C];
        let mut constrained_presence = 0_u64;

        for color in 1..C {
            let left_count = left_counts[color];
            let right_count = right_counts[color];
            let required_count =
                count_allowed_mask(left_count, right_count);

            // Both unknown tails permit all nine count combinations, so the
            // independent count layer cannot prune this color.
            if required_count != 0x01ff {
                let forward = count.mask(
                    st,
                    sc,
                    left_neighbor,
                    right_neighbor,
                    color,
                );
                if forward & required_count == 0 {
                    return false;
                }
            }

            let required_presence =
                presence_allowed_mask(left_count, right_count);
            presence_allowed[color] = required_presence;
            if required_presence != 0b1111 {
                constrained_presence |= 1_u64 << color;
            }
        }

        if C < 3 || constrained_presence.count_ones() < 2 {
            return true;
        }

        let mut a_colors = constrained_presence;
        while a_colors != 0 {
            let a = a_colors.trailing_zeros() as usize;
            a_colors &= a_colors - 1;

            for b in set_bits(a_colors) {
                let required = pair_allowed_mask(
                    presence_allowed[a],
                    presence_allowed[b],
                );
                let forward = pair.mask(
                    st,
                    sc,
                    left_neighbor,
                    right_neighbor,
                    PairTailPresencePossible::<S, C>::pair_index(a, b),
                );
                if forward & required == 0 {
                    return false;
                }
            }
        }

        true
    }

    fn required_side_parities(&self) -> u16 {
        let (left, right) = self.side_nonblank_residue_masks::<2>();
        residue_pairs::<2>(left, right)
    }

    /// Each bit is an allowed nonblank-count residue on that side.
    fn side_nonblank_residue_masks<const MOD: u8>(&self) -> (u8, u8) {
        let mask = |span: &Span| {
            span.nonblank_residue(MOD)
                .map_or((1_u8 << MOD) - 1, |r| 1_u8 << r)
        };
        (mask(&self.lspan), mask(&self.rspan))
    }

    /// Return the possible global per-color parity vectors.  Vector bit
    /// `color - 1` is the parity of the number of cells of that nonblank color;
    /// the returned u64 is a bitset over those vectors. Unknown tape ends make
    /// every vector possible. An indefinite run makes only its own color bit
    /// unknown, preserving exact parity information for the other colors.
    #[expect(clippy::cast_possible_truncation)]
    fn color_parity_mask<const C: usize>(&self) -> u64 {
        if !WinPossible::<1, C>::color_parity_enabled() {
            return u64::MAX;
        }

        let all = WinPossible::<1, C>::all_color_parity_vectors();
        if self.lspan.end == TapeEnd::Unknown
            || self.rspan.end == TapeEnd::Unknown
        {
            return all;
        }

        const fn color_bit(color: Color) -> u8 {
            if color == 0 {
                0
            } else {
                1_u8 << (color as usize - 1)
            }
        }

        const fn block_deltas(block: &Block) -> u64 {
            let toggle = color_bit(block.color);
            if block.count.is_indef() {
                1 | (1_u64 << toggle)
            } else if block.count.minimum() & 1 == 0 {
                1
            } else {
                1_u64 << toggle
            }
        }

        let scan_vector = color_bit(self.scan);
        let mut possible = 1_u64 << scan_vector;

        for block in
            self.lspan.span.iter().chain(self.rspan.span.iter())
        {
            let deltas = block_deltas(block);
            let mut next = 0_u64;
            let mut sources = possible;
            while sources != 0 {
                let source = sources.trailing_zeros() as u8;
                sources &= sources - 1;

                let mut choices = deltas;
                while choices != 0 {
                    let delta = choices.trailing_zeros() as u8;
                    choices &= choices - 1;
                    next |= 1_u64 << (source ^ delta);
                }
            }
            possible = next;
        }

        possible
    }

    /// Return the possible parities of the total number of nonblank cells.
    /// Bit 0 means even is possible; bit 1 means odd is possible.
    ///
    /// Unknown ends and indefinite nonblank runs permit either parity.
    fn nonblank_parity_mask(&self) -> u8 {
        let mut parity = u8::from(self.scan != 0);

        for span in [&self.lspan, &self.rspan] {
            let Some(side) = span.nonblank_residue(2) else {
                return 0b11;
            };
            parity ^= side;
        }

        1_u8 << parity
    }

    fn hash(&self) -> u64 {
        let mut h = AHasher::default();
        self.scan.hash(&mut h);
        self.lspan.hash(&mut h);
        self.rspan.hash(&mut h);
        h.finish()
    }

    /// Return the immediate left neighbor color if it is determined by
    /// this tape description. If the left side is completely unknown
    /// (`?`) and there are no explicit blocks, returns None.
    fn left_neighbor_color(&self) -> Option<Color> {
        self.lspan.span.first().map(Block::first_color).or_else(|| {
            matches!(self.lspan.end, TapeEnd::Blanks).then_some(0)
        })
    }

    /// Return the immediate right neighbor color if it is determined by
    /// this tape description. If the right side is completely unknown
    /// (`?`) and there are no explicit blocks, returns None.
    fn right_neighbor_color(&self) -> Option<Color> {
        self.rspan.span.first().map(Block::first_color).or_else(|| {
            matches!(self.rspan.end, TapeEnd::Blanks).then_some(0)
        })
    }

    /// Return the second cell away from the head when this span description
    /// determines it uniquely.  Variable length-one prefixes deliberately
    /// return None: their second cell may either remain in the first block or
    /// come from the following block/tape end.
    fn second_neighbor_color(span: &Span) -> Option<Color> {
        let Some(first) = span.span.first() else {
            return matches!(span.end, TapeEnd::Blanks).then_some(0);
        };

        let after_exact_one = || {
            span.span.iter().nth(1).map(Block::first_color).or_else(
                || matches!(span.end, TapeEnd::Blanks).then_some(0),
            )
        };

        if first.count.minimum() >= 2 {
            return Some(first.color);
        }
        first.count.is_single().then(after_exact_one).flatten()
    }

    fn left_second_neighbor_color(&self) -> Option<Color> {
        Self::second_neighbor_color(&self.lspan)
    }

    fn right_second_neighbor_color(&self) -> Option<Color> {
        Self::second_neighbor_color(&self.rspan)
    }

    fn is_valid_step(&self, shift: Shift, print: Color) -> bool {
        (if shift { &self.lspan } else { &self.rspan })
            .matches_color(print)
    }

    const fn is_spinout(&self, shift: Shift, read: Color) -> bool {
        if self.scan != read {
            return false;
        }

        let pull = if shift { &self.lspan } else { &self.rspan };

        pull.span.blank()
    }

    /// `AtLeast(1)` needs two predecessor branches when pulled: concrete
    /// length one disappears, while concrete length at least two leaves an
    /// `AtLeast(1)` residual. Larger lower bounds decrement without a split.
    fn pull_needs_count_one_split(&self, shift: Shift) -> bool {
        let pull = if shift { &self.lspan } else { &self.rspan };

        let Some(block) = pull.span.first() else {
            return false;
        };

        block.count.can_be_one()
    }

    fn backstep(
        &mut self,
        shift: Shift,
        read: Color,
    ) -> Result<(), BackwardResult> {
        let (pull, push) = if shift {
            (&mut self.lspan, &mut self.rspan)
        } else {
            (&mut self.rspan, &mut self.lspan)
        };

        pull.pull();

        push.push_single(self.scan)?;

        self.scan = read;
        Ok(())
    }

    fn push_indef(
        &mut self,
        shift: Shift,
    ) -> Result<(), BackwardResult> {
        let push = if shift {
            &mut self.rspan
        } else {
            &mut self.lspan
        };

        push.push_indef(self.scan)
    }

    /// One-sided "fresh blank" invariants.
    ///
    /// Starting from the blank tape and moving one cell at a time, visited
    /// cells form a contiguous interval.
    ///
    /// - If the program never writes blank (`0`) on an R-move, then a cell
    ///   to the **left** of the head cannot end up as `0` via being visited
    ///   (because the last visit would have to leave it behind on a Right
    ///   move). So any observed `0` on the left must be unvisited, and thus
    ///   nothing non-blank can appear farther left.
    /// - Symmetrically, if the program never writes `0` on an L-move, any
    ///   observed `0` on the right must be unvisited, so nothing non-blank
    ///   can appear farther right.
    ///
    /// This is a *sound* pruning/normalization step that rejects impossible
    /// spans and can tighten `?` ends to `0+` when an explicit `0` block is
    /// present on the applicable side.
    fn enforce_fresh_zero_side_invariants(
        &mut self,
        left_fresh_zero: bool,
        right_fresh_zero: bool,
    ) -> bool {
        fn check_side(span: &mut Span) -> bool {
            let (valid, seen_zero) = span.fresh_zero_order_valid();
            if !valid {
                return false;
            }

            if seen_zero {
                // Beyond the outermost explicit cell is certainly blank.
                span.end = TapeEnd::Blanks;
                span.absorb_trailing_blanks();
            }

            true
        }

        let sides_ok = (if left_fresh_zero {
            check_side(&mut self.lspan)
        } else {
            true
        }) && (if right_fresh_zero {
            check_side(&mut self.rspan)
        } else {
            true
        });

        if !sides_ok {
            return false;
        }

        // If blank is never written in either direction, a scanned blank is
        // being visited for the first time. The previously visited interval
        // must therefore lie wholly on one side of the head. If an explicit
        // nonblank cell identifies that side, the opposite tail is forced to
        // be blank. Explicit nonblank cells on both sides are impossible.
        if self.scan == 0 && left_fresh_zero && right_fresh_zero {
            let left_nonblank = self.lspan.explicit_nonblank();
            let right_nonblank = self.rspan.explicit_nonblank();

            match (left_nonblank, right_nonblank) {
                (true, true) => return false,
                (true, false) => self.rspan = Span::init_blank(),
                (false, true) => self.lspan = Span::init_blank(),
                (false, false) => {},
            }
        }

        true
    }

    /// Reject explicit side colors forbidden by shift-side analysis.
    ///
    /// The three-cell window filter sees only immediate neighbors.  This
    /// check carries the same per-color invariant across every explicit block
    /// in both spans, so impossible colors cannot survive farther from the
    /// head.
    fn obeys_shift_side<const C: usize>(
        &self,
        forbid_left: &[bool; C],
        forbid_right: &[bool; C],
    ) -> bool {
        self.lspan.colors_allowed(forbid_left)
            && self.rspan.colors_allowed(forbid_right)
    }

    /// Check every explicit side color and adjacent pair against a *single*
    /// compatible exact-window summary.  If one or both immediate neighbors
    /// are unknown, existentially try reachable local windows, but require the
    /// left and right whole-side constraints to be satisfied by the same
    /// window so their correlation is not joined away again at query time.
    fn obeys_state_side<const S: usize, const C: usize>(
        &self,
        state: State,
        win_possible: &WinPossible<S, C>,
        possible: &SidePossible<S, C>,
    ) -> bool {
        struct SideRequirements<const C: usize> {
            colors: u64,
            pairs: [u64; C],
            pair_nears: u64,
            tail_any: Option<usize>,
        }

        fn compile_span<const C: usize>(
            span: &Span,
        ) -> SideRequirements<C> {
            let mut req = SideRequirements {
                colors: 0,
                pairs: [0; C],
                pair_nears: 0,
                tail_any: None,
            };
            let mut previous = None;

            let add_pair = |req: &mut SideRequirements<C>,
                            near: usize,
                            far: usize| {
                req.pairs[near] |= 1_u64 << far;
                req.pair_nears |= 1_u64 << near;
            };

            for Block { color, count } in span.span.iter() {
                let color = *color as usize;
                req.colors |= 1_u64 << color;

                if let Some(near) = previous {
                    add_pair(&mut req, near, color);
                }
                if count.minimum() > 1 {
                    add_pair(&mut req, color, color);
                }

                previous = Some(color);
            }

            match (&span.end, previous) {
                (TapeEnd::Blanks, Some(near)) => {
                    req.pairs[near] |= 1;
                    req.pair_nears |= 1_u64 << near;
                },
                (TapeEnd::Blanks, None) => {
                    req.pairs[0] |= 1;
                    req.pair_nears |= 1;
                },
                (TapeEnd::Unknown, Some(near)) => {
                    req.tail_any = Some(near);
                },
                (TapeEnd::Unknown, None) => {},
            }

            req
        }

        fn check_requirements<const C: usize>(
            req: &SideRequirements<C>,
            color_mask: u64,
            pair_masks: &[u64; C],
        ) -> bool {
            if req.colors & !color_mask != 0 {
                return false;
            }

            for near in set_bits(req.pair_nears) {
                if req.pairs[near] & !pair_masks[near] != 0 {
                    return false;
                }
            }

            req.tail_any.is_none_or(|near| pair_masks[near] != 0)
        }

        let st = state as usize;
        let sc = self.scan as usize;
        let known_left = self.left_neighbor_color().map(usize::from);
        let known_right = self.right_neighbor_color().map(usize::from);

        // Reject unreachable local windows before compiling either span.
        let reachable = match (known_left, known_right) {
            (Some(left), Some(right)) => {
                win_possible.right[st][sc][left] & (1_u64 << right) != 0
            },
            (Some(left), None) => win_possible.right[st][sc][left] != 0,
            (None, Some(right)) => {
                win_possible.left[st][sc][right] != 0
            },
            (None, None) => win_possible.any[st][sc],
        };
        if !reachable {
            return false;
        }

        let left_req = compile_span::<C>(&self.lspan);
        let right_req = compile_span::<C>(&self.rspan);

        let matches_window = |left: usize, right: usize| {
            let summary = possible.window(st, sc, left, right);
            summary.reachable
                && check_requirements(
                    &left_req,
                    summary.colors[LEFT_SIDE],
                    &summary.pairs[LEFT_SIDE],
                )
                && check_requirements(
                    &right_req,
                    summary.colors[RIGHT_SIDE],
                    &summary.pairs[RIGHT_SIDE],
                )
        };

        any_matching_window::<C>(
            known_left,
            known_right,
            matches_window,
        )
    }
}

impl<'tape, const C: usize> TapeFacts<'tape, C> {
    fn new(state: State, tape: &'tape Tape) -> Self {
        Self {
            tape,
            slot: (usize::from(state), usize::from(tape.scan)),
            neighbors: [
                tape.left_neighbor_color(),
                tape.right_neighbor_color(),
            ]
            .map(|color| color.map(usize::from)),
            triples: OnceCell::new(),
            runs: OnceCell::new(),
            words: OnceCell::new(),
        }
    }

    const fn spans(&self) -> [&Span; 2] {
        [&self.tape.lspan, &self.tape.rspan]
    }

    fn triples(&self) -> &[TripleRequirements<C>; 2] {
        self.triples.get_or_init(|| {
            self.spans().map(TripleRequirements::compile)
        })
    }

    fn runs(&self) -> &[RequirementSet; 2] {
        self.runs
            .get_or_init(|| self.spans().map(side_run_requirements))
    }

    fn words(&self) -> [SideWordPrefix; 2] {
        *self
            .words
            .get_or_init(|| self.spans().map(side_word_requirement))
    }

    fn any_window(
        &self,
        check: impl FnMut(usize, usize) -> bool,
    ) -> bool {
        any_matching_window::<C>(
            self.neighbors[0],
            self.neighbors[1],
            check,
        )
    }

    /// Check ordered triples forced by the explicit portions of both tape
    /// sides against one compatible exact-window triple summary.
    ///
    /// Only triples present in *every* concrete tape denoted by a backward span
    /// are required.  In particular, an `AtLeast(1)` run does not contribute a
    /// cross-block suffix pair, because its concrete length may be one or more.
    /// This keeps the filter an under-approximation of the backward
    /// requirements and therefore sound for pruning.
    fn obeys_state_triples<const S: usize>(
        &self,
        possible: &SideTriplePossible<S, C>,
    ) -> bool {
        if !possible.enabled {
            return true;
        }

        fn side_ok<const S: usize, const C: usize>(
            req: &TripleRequirements<C>,
            possible: &SideTriplePossible<S, C>,
            st: usize,
            sc: usize,
            left: usize,
            right: usize,
            side: usize,
        ) -> bool {
            for near in 0..C {
                for middle in 0..C {
                    let required = req.masks[near][middle];
                    if required == 0 {
                        continue;
                    }
                    if required
                        & !possible.mask(
                            st, sc, left, right, side, near, middle,
                        )
                        != 0
                    {
                        return false;
                    }
                }
            }
            true
        }

        let (st, sc) = self.slot;
        let [left_req, right_req] = self.triples();

        let matches_window = |left: usize, right: usize| {
            side_ok(left_req, possible, st, sc, left, right, LEFT_SIDE)
                && side_ok(
                    right_req, possible, st, sc, left, right,
                    RIGHT_SIDE,
                )
        };

        self.any_window(matches_window)
    }

    /// Check cross-side correlation between triples forced by the two explicit
    /// backward spans. Every required left triple must be able to co-occur with
    /// every required right triple in at least one forward execution of the
    /// same exact local window. If either side forces no triple, this reduced
    /// product contributes no extra pruning.
    fn obeys_joint_state_triples<const S: usize>(
        &self,
        possible: &JointSideTriplePossible<S, C>,
    ) -> bool {
        if !possible.enabled {
            return true;
        }

        let [left, right] = self.triples();
        let left_req = left.packed;
        let right_req = right.packed;
        if left_req == 0 || right_req == 0 {
            return true;
        }

        let (st, sc) = self.slot;

        let matches_window = |left: usize, right: usize| {
            for left_id in set_bits(left_req) {
                for right_id in set_bits(right_req) {
                    if !possible.contains_ids(
                        st, sc, left, right, left_id, right_id,
                    ) {
                        return false;
                    }
                }
            }
            true
        };

        self.any_window(matches_window)
    }

    /// Match the ordered two-run-plus-spill forward prefixes on both sides
    /// against one compatible exact local window.
    fn obeys_side_prefix_possible<const S: usize>(
        &self,
        possible: &SidePrefixPossible<S, C>,
    ) -> bool {
        fn matches_side<const S: usize, const C: usize>(
            possible: &SidePrefixPossible<S, C>,
            st: usize,
            sc: usize,
            left: usize,
            right: usize,
            side: usize,
            reqs: RequirementSet,
        ) -> bool {
            let prefixes = possible.prefixes(st, sc, left, right, side);
            if prefixes.is_empty() {
                return false;
            }

            // Either the backward side or the forward antichain is universal.
            if reqs.unconstrained
                || possible
                    .side_unconstrained(st, sc, left, right, side)
            {
                return true;
            }

            prefixes.iter().copied().any(|prefix| {
                (0..usize::from(reqs.len)).any(|index| {
                    side_run_matches(prefix, reqs.reqs[index])
                })
            })
        }

        fn matches_word_side<const S: usize, const C: usize>(
            possible: &SidePrefixPossible<S, C>,
            st: usize,
            sc: usize,
            left: usize,
            right: usize,
            side: usize,
            req: SideWordPrefix,
        ) -> bool {
            let prefixes =
                possible.word_prefixes(st, sc, left, right, side);
            if prefixes.is_empty() {
                return false;
            }

            if req.is_unconstrained()
                || possible
                    .word_side_unconstrained(st, sc, left, right, side)
            {
                return true;
            }

            prefixes
                .iter()
                .copied()
                .any(|prefix| prefix.prefix_compatible(req))
        }

        let (st, sc) = self.slot;

        let candidate_unconstrained = |left: usize, right: usize| {
            possible.side_unconstrained(st, sc, left, right, LEFT_SIDE)
                && possible
                    .side_unconstrained(st, sc, left, right, RIGHT_SIDE)
                && possible.word_side_unconstrained(
                    st, sc, left, right, LEFT_SIDE,
                )
                && possible.word_side_unconstrained(
                    st, sc, left, right, RIGHT_SIDE,
                )
        };

        // Before compiling either backward span, look for an exact reachable
        // window whose two forward side antichains are already universal. This
        // also handles unknown immediate neighbors and is common once the
        // two-run-plus-spill horizon has been crossed.
        if self.any_window(candidate_unconstrained) {
            return true;
        }

        // Compile both run and word requirements at most once for this tape.
        // The same bundle is reused by the joint run/word checks in the hot
        // backward stepping path.
        let [left_req, right_req] = *self.runs();
        let [left_word_req, right_word_req] = self.words();

        let matches_window = |left: usize, right: usize| {
            matches_side(
                possible, st, sc, left, right, LEFT_SIDE, left_req,
            ) && matches_side(
                possible, st, sc, left, right, RIGHT_SIDE, right_req,
            ) && matches_word_side(
                possible,
                st,
                sc,
                left,
                right,
                LEFT_SIDE,
                left_word_req,
            ) && matches_word_side(
                possible,
                st,
                sc,
                left,
                right,
                RIGHT_SIDE,
                right_word_req,
            )
        };

        self.any_window(matches_window)
    }

    /// Match both ordered word-prefix requirements against one joint forward
    /// witness. This rejects cross-side joins that pass the two independent
    /// `word_windows` projections separately.
    fn obeys_joint_side_word_prefix_possible<const S: usize>(
        &self,
        possible: &JointSideWordPrefixPossible<S, C>,
    ) -> bool {
        let (st, sc) = self.slot;

        let matches_window = |left: usize, right: usize| {
            possible.window(st, sc, left, right).iter().copied().any(
                |prefix| match prefix {
                    JointSideWordPrefix::Unknown => true,
                    JointSideWordPrefix::Specific { left, right } => {
                        let [left_req, right_req] = self.words();
                        left.prefix_compatible(left_req)
                            && right.prefix_compatible(right_req)
                    },
                },
            )
        };

        self.any_window(matches_window)
    }

    /// Match both run requirements against the same forward alternative.
    fn obeys_joint_side_prefix_possible<const S: usize>(
        &self,
        possible: &JointSidePrefixPossible<S, C>,
        mut required_parity: Option<u16>,
    ) -> bool {
        let matches =
            |prefix, req: &RequirementSet, far_colors: u64| {
                req.unconstrained
                    || (0..usize::from(req.len)).any(|index| {
                        side_run_matches_with_far_colors(
                            prefix,
                            req.reqs[index],
                            Some(far_colors),
                        )
                    })
            };

        let (st, sc) = self.slot;

        // Compute the backward whole-side parity only if a shape-compatible
        // forward alternative actually has a restrictive parity relation.
        // Many buckets have already widened to all four pairs, and shape-only
        // rejection should not pay for another full scan of the tape spans.
        let matches_window = |left: usize, right: usize| {
            possible.window(st, sc, left, right).iter().copied().any(
                |prefix| {
                    let shape_matches = match prefix {
                        JointSidePrefix::Unknown { .. } => true,
                        JointSidePrefix::Specific {
                            left,
                            right,
                            far_colors,
                            ..
                        } => {
                            let reqs = self.runs();
                            matches(
                                left,
                                &reqs[LEFT_SIDE],
                                far_colors[LEFT_SIDE],
                            ) && matches(
                                right,
                                &reqs[RIGHT_SIDE],
                                far_colors[RIGHT_SIDE],
                            )
                        },
                    };
                    if !shape_matches {
                        return false;
                    }

                    let parity_mask = prefix.parity_mask();
                    if !possible.track_parity || parity_mask == 0b1111 {
                        return true;
                    }

                    let required =
                        required_parity.get_or_insert_with(|| {
                            self.tape.required_side_parities()
                        });
                    u16::from(parity_mask) & *required != 0
                },
            )
        };

        self.any_window(matches_window)
    }

    /// Match each side's known prefix beyond its immediate neighbor
    /// against one joint forward witness. Unknown positions in the backward
    /// tape are left unconstrained; exact/guaranteed positions must agree.
    fn obeys_joint_short_possible<const S: usize>(
        &self,
        possible: &JointShortPossible<S, C>,
    ) -> bool {
        fn side_matches(
            side: JointShortSide,
            required: &[Color],
        ) -> bool {
            required.iter().enumerate().all(|(index, &color)| {
                side.cell(index).is_none_or(|actual| actual == color)
            })
        }

        // Cell zero is the immediate neighbor, already in the window key.
        let (left, nl) =
            self.tape.lspan.known_prefix::<{ JOINT_SHORT_DEPTH + 1 }>();
        let (right, nr) =
            self.tape.rspan.known_prefix::<{ JOINT_SHORT_DEPTH + 1 }>();
        let left_req = &left[1..nl.max(1)];
        let right_req = &right[1..nr.max(1)];
        if left_req.is_empty() && right_req.is_empty() {
            return true;
        }

        let (st, sc) = self.slot;

        let matches_window = |left: usize, right: usize| {
            possible.window(st, sc, left, right).iter().copied().any(
                |prefix| {
                    side_matches(prefix.left, left_req)
                        && side_matches(prefix.right, right_req)
                },
            )
        };

        self.any_window(matches_window)
    }
}
#[expect(clippy::multiple_inherent_impl)]
impl Tape {
    /// Enforce sides proved to contain blanks only.
    ///
    /// Merely changing an unknown end to `0+` is insufficient when an
    /// explicit nonblank block is already present.  Such a tape contradicts
    /// the invariant and must be rejected.  Otherwise every explicit zero is
    /// redundant and the whole side can be canonicalized to a blank span.
    fn tighten_forced_blank_ends(
        &mut self,
        left_forced_blank: bool,
        right_forced_blank: bool,
    ) -> bool {
        fn force_blank(span: &mut Span) -> bool {
            if span.explicit_nonblank() {
                return false;
            }

            *span = Span::init_blank();
            true
        }

        (!left_forced_blank || force_blank(&mut self.lspan))
            && (!right_forced_blank || force_blank(&mut self.rspan))
    }
}

/**************************************/

#[cfg(test)]
impl From<&str> for Block {
    fn from(s: &str) -> Self {
        if let Some(body) = s.strip_suffix("..") {
            if let Some((color, count)) = body.split_once('^') {
                return Self::at_least(
                    color.parse().unwrap(),
                    count.parse().unwrap(),
                );
            }

            return Self::at_least(body.parse().unwrap(), 1);
        }

        if let Some((color, count)) = s.split_once('^') {
            return Self::exact(
                color.parse().unwrap(),
                count.parse().unwrap(),
            );
        }

        Self::exact(s.parse().unwrap(), 1)
    }
}

#[cfg(test)]
impl Span {
    fn new(end: &str, blocks: Vec<Block>) -> Self {
        let mut span = (match end {
            "0+" => Self::init_blank,
            "?" => Self::init_unknown,
            _ => unreachable!(),
        })();

        for block in blocks {
            span.span.push_block(&block).unwrap();
        }

        span
    }
}

#[cfg(test)]
impl From<&str> for Tape {
    fn from(s: &str) -> Self {
        let parts: Vec<&str> = s.split_whitespace().collect();

        let l_end = parts[0];

        assert!(matches!(l_end, "?" | "0+"));

        let l_blocks: Vec<Block> = parts[1..]
            .iter()
            .take_while(|p| !p.starts_with('['))
            .map(|&p| p.into())
            .collect::<Vec<_>>()
            .into_iter()
            .collect();

        let scan = parts
            .iter()
            .find(|p| p.starts_with('['))
            .and_then(|p| {
                p.trim_matches(|c| c == '[' || c == ']').parse().ok()
            })
            .unwrap();

        let rspan_start = parts
            .iter()
            .position(|&p| p.starts_with('['))
            .map_or(parts.len(), |pos| pos + 1);

        let r_end = *parts.last().unwrap();

        assert!(matches!(l_end, "?" | "0+"));

        let r_blocks: Vec<Block> = parts[rspan_start..parts.len() - 1]
            .iter()
            .map(|&p| p.into())
            .rev()
            .collect();

        Self {
            scan,
            lspan: Span::new(l_end, l_blocks),
            rspan: Span::new(r_end, r_blocks),
        }
    }
}

/**************************************/

#[cfg(test)]
impl Tape {
    #[track_caller]
    fn assert(&self, exp: &str) {
        assert_eq!(self.to_string(), exp);
    }

    #[track_caller]
    fn tbackstep(
        &mut self,
        shift: u8,
        print: Color,
        read: Color,
        success: bool,
    ) {
        assert!(matches!(shift, 0 | 1));

        let shift = shift != 0;

        let step = self.is_valid_step(shift, print);

        assert_eq!(step, success);

        if !step {
            return;
        }

        self.backstep(shift, read).unwrap();
    }
}

#[test]
fn test_backstep_halt() {
    let mut tape = Tape::init_halt(2);

    tape.assert("? [2] ?");

    tape.tbackstep(0, 2, 1, true);

    tape.assert("? 2 [1] ?");

    tape.tbackstep(1, 1, 2, false);

    tape.assert("? 2 [1] ?");

    tape.tbackstep(1, 2, 0, true);

    tape.assert("? [0] 1 ?");

    tape.tbackstep(1, 0, 2, true);

    tape.assert("? [2] 0 1 ?");
}

#[test]
fn test_backstep_blank() {
    let mut tape = Tape::init_blank(2);

    tape.assert("0+ [2] 0+");

    tape.tbackstep(0, 1, 1, false);
    tape.tbackstep(0, 2, 1, false);
    tape.tbackstep(0, 0, 1, true);

    tape.assert("0+ 2 [1] 0+");

    tape.tbackstep(1, 0, 0, false);
    tape.tbackstep(1, 1, 0, false);
    tape.tbackstep(1, 2, 0, true);

    tape.assert("0+ [0] 1 0+");

    tape.tbackstep(1, 1, 0, false);
    tape.tbackstep(1, 2, 0, false);
    tape.tbackstep(1, 0, 0, true);

    tape.assert("0+ [0] 0 1 0+");
}

#[test]
fn test_backstep_spinout() {
    let mut tape = Tape::init_spinout(true);

    tape.assert("? [0] 0+");

    tape.tbackstep(0, 1, 1, false);
    tape.tbackstep(0, 2, 1, false);
    tape.tbackstep(0, 0, 1, true);

    tape.assert("? 0 [1] 0+");

    tape.tbackstep(0, 1, 2, false);
    tape.tbackstep(0, 2, 2, false);
    tape.tbackstep(0, 0, 2, true);

    tape.assert("? 0 1 [2] 0+");

    tape.tbackstep(1, 1, 2, true);
    tape.tbackstep(1, 0, 1, true);
    tape.tbackstep(1, 0, 0, true);
    tape.tbackstep(1, 0, 0, true);

    tape.assert("? [0] 0 1 2^2 0+");
}

#[test]
fn test_backstep_required() {
    let mut tape: Tape = "0+ [1] 1 0 ?".into();

    tape.assert("0+ [1] 1 0 ?");

    tape.tbackstep(0, 1, 0, true);

    tape.assert("0+ 1 [0] 0 ?");
}

#[test]
fn test_spinout() {
    let mut tape: Tape = "0+ [1] 0^2 ?".into();

    tape.assert("0+ [1] 0^2 ?");

    assert!(!tape.is_valid_step(false, 1));
    assert!(tape.is_spinout(true, 1));

    tape.push_indef(true).unwrap();

    tape.assert("0+ [1] 1.. 0^2 ?");

    assert!(!tape.is_spinout(false, 1));
    assert!(tape.is_spinout(true, 1));
}

#[test]
fn test_parse() {
    let tapes = [
        "? 2 1^2 [5] 3^3 0+",
        "0+ 2 1^2 [5] 3^3 ?",
        "0+ 2 1^2 [5] 3^3 0+",
        "? 2 3^11 4 1^11 [0] ?",
        "? 2 3^11 4 1^11 [0] 0+",
        "0+ 2 3^11 4 1^11 [0] ?",
        "? 4^118 [4] 5^2 2 4 5^7 1 0+",
        "? 4^118 [4] 5^2 2 4 5^7 1 0+",
        "0+ 4^118 [4] 5^2 2 4 5^7 1 0+",
    ];

    for tape in tapes {
        Into::<Tape>::into(tape).assert(tape);
    }
}

#[test]
fn test_backstep_indef() {
    let mut tape: Tape = "0+ [1] 1.. 0^2 ?".into();

    tape.backstep(false, 1).unwrap();

    tape.assert("0+ 1 [1] 1.. 0^2 ?");
}

#[test]
fn test_push_indef() {
    let mut tape: Tape = "0+ 1 [0] ?".into();

    tape.push_indef(false).unwrap();

    tape.assert("0+ 1 0.. [0] ?");

    tape.assert("0+ 1 0.. [0] ?");

    tape.scan = 1;
    tape.push_indef(false).unwrap();

    tape.assert("0+ 1 0.. 1.. [1] ?");

    tape.scan = 0;
    tape.push_indef(false).unwrap();

    tape.assert("0+ 1 0.. 1.. 0.. [0] ?");

    tape.backstep(false, 0).unwrap();

    tape.assert("0+ 1 0.. 1.. 0^2.. [0] ?");
}

#[test]
fn test_count_limit() {
    let mut exact: Tape = "? 1^255 [1] 0 ?".into();
    assert!(matches!(exact.backstep(false, 0), Err(CountLimit)));

    let config = Config::new(0, "? 1^255.. [1] ?".into());
    let diff = Entries::new();
    let same = Entries::new();
    assert!(matches!(
        get_indef(false, &config, &diff, &same),
        Err(CountLimit)
    ));
}

/**************************************/

use core::array::from_fn;
use std::collections::VecDeque;

type Adj<const S: usize> = [Vec<usize>; S];
type Preds<const S: usize> = [[Vec<usize>; 2]; S]; // preds[v][dir] -> u
type Writers<const C: usize> = [[Vec<usize>; 2]; C]; // writers[color][dir] -> v
type NextDir<const S: usize> = [[Vec<usize>; 2]; S]; // next[u][dir] -> v
type Indices<const S: usize, const C: usize> =
    (Adj<S>, Preds<S>, Writers<C>, NextDir<S>);

fn indices_new<const S: usize, const C: usize>() -> Indices<S, C> {
    (
        from_fn(|_| vec![]),
        from_fn(|_| from_fn(|_| vec![])),
        from_fn(|_| from_fn(|_| vec![])),
        from_fn(|_| from_fn(|_| vec![])),
    )
}

fn indices_add<const S: usize, const C: usize>(
    (adj, preds, writers, next): &mut Indices<S, C>,
    st: State,
    tr: State,
    sh: Shift,
    pr: Color,
) {
    let (st, tr, sh, pr) =
        (st as usize, tr as usize, usize::from(sh), pr as usize);

    adj[st].push(tr);
    preds[tr][sh].push(st);
    writers[pr][sh].push(tr);
    next[st][sh].push(tr);
}

fn indices_finalize<const S: usize, const C: usize>(
    (adj, preds, writers, next): &mut Indices<S, C>,
) {
    for u in 0..S {
        adj[u].sort_unstable();
        adj[u].dedup();
        for d in 0..2 {
            preds[u][d].sort_unstable();
            preds[u][d].dedup();
            next[u][d].sort_unstable();
            next[u][d].dedup();
        }
    }
    for co in 0..C {
        for d in 0..2 {
            writers[co][d].sort_unstable();
            writers[co][d].dedup();
        }
    }
}

const fn gcd_i32(mut a: i32, mut b: i32) -> i32 {
    a = a.abs();
    b = b.abs();
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

fn reachability<const S: usize>(adj: &Adj<S>) -> [[bool; S]; S] {
    let mut reach = [[false; S]; S];

    for start in 0..S {
        let mut q = VecDeque::new();
        reach[start][start] = true;
        q.push_back(start);

        while let Some(u) = q.pop_front() {
            for &v in &adj[u] {
                if !reach[start][v] {
                    reach[start][v] = true;
                    q.push_back(v);
                }
            }
        }
    }

    reach
}

/// Color-aware one-sided excursion summary with exact parent/back color.
///
/// `ret[back][st][co]` is a bitmask of states that can be entered by a
/// balanced one-sided computation starting in exact `(st, co)` with immediate
/// parent/back color `back` and finishing by moving back across that boundary.
/// Blank-side queries project zero boundary colors at the final return.
/// Interior returns may leave marks which later visits erase.
///
/// A return has a direct recursive form, so we do not need the old all-pairs
/// `same` transitive closure.  If the first move pops, it returns immediately.
/// If the first move pushes, the child must itself return; after that return we
/// are back on the current cell in the returned state scanning exactly the
/// color printed by the push, and continue from there.  Saturating those
/// return-state masks computes the same grammar with far less work.
struct SideExcursions<const S: usize, const C: usize> {
    // Aggregate flattened [back][state][color]. Bit `tr` means some exact
    // front color admits a balanced return into state `tr`.
    ret: Vec<u64>,

    // Aggregate ordinary-excursion final boundary colors, flattened
    // [back][state][color][return_state] -> final pop-color mask.
    pop: Vec<u64>,

    // Return states whose final boundary cells can be zero. For C > 8
    // only the popped cell is tracked. Interior visits are unrestricted.
    blank_ret: Vec<u64>,

    // Strong ordinary relation retaining the exact child/front color during
    // recursive composition. Flattened
    // [back][state][scan][front][return_state].
    //
    // For alphabets with C <= 8, each u64 is a bitset of
    // `(final pop color, final front color)` pairs, encoded as
    // `pop * C + final_front`.  This lets the crossing reduced product keep
    // the second cell on the excursion side exact.  For larger alphabets the
    // same storage falls back to the original final-pop-color mask.
    exact_pop: Vec<u64>,
}

impl<const S: usize, const C: usize> SideExcursions<S, C> {
    const fn node(st: usize, co: usize) -> usize {
        st * C + co
    }

    const fn decode(node: usize) -> (usize, usize) {
        (node / C, node % C)
    }

    const fn ret_index(back: usize, st: usize, co: usize) -> usize {
        (back * S + st) * C + co
    }

    const fn exact_node_index(
        back: usize,
        st: usize,
        co: usize,
        front: usize,
    ) -> usize {
        (((back * S + st) * C + co) * C) + front
    }

    fn ret_states(&self, back: usize, st: usize, co: usize) -> u64 {
        self.ret[Self::ret_index(back, st, co)]
    }

    fn ret_states_from_mask(
        &self,
        back: usize,
        st: usize,
        colors: u64,
    ) -> u64 {
        let mut out = 0;
        for co in set_bits(colors) {
            out |= self.ret_states(back, st, co);
        }
        out
    }

    fn ret_from_mask_possible(
        &self,
        back: usize,
        st: usize,
        colors: u64,
        tr: usize,
    ) -> bool {
        (self.ret_states_from_mask(back, st, colors) & (1_u64 << tr))
            != 0
    }

    fn blank_returns_from_mask(
        &self,
        back: usize,
        st: usize,
        scans: u64,
    ) -> u64 {
        let mut states = 0;
        for scan in set_bits(scans) {
            states |= self.blank_ret[Self::ret_index(back, st, scan)];
        }
        states
    }

    fn pop_colors(
        &self,
        back: usize,
        st: usize,
        co: usize,
        tr: usize,
    ) -> u64 {
        let node = Self::ret_index(back, st, co);
        self.pop[node * S + tr]
    }

    fn exact_pop_colors(
        &self,
        back: usize,
        st: usize,
        co: usize,
        front: usize,
        tr: usize,
    ) -> u64 {
        let node = Self::exact_node_index(back, st, co, front);
        Self::outcome_pop_colors(self.exact_pop[node * S + tr])
    }

    #[expect(clippy::disallowed_names)]
    const fn outcome_pop_colors(outcomes: u64) -> u64 {
        if C > 8 {
            return outcomes;
        }

        // Pair bits are laid out in C-bit rows, one row per pop color.
        // Testing one row at a time is bounded by C <= 8 and is substantially
        // cheaper than walking every set `(pop, final_front)` bit when an
        // excursion outcome is dense.
        let row = (1_u64 << C) - 1;
        let mut colors = 0_u64;
        let mut pop = 0_usize;
        while pop < C {
            if outcomes & (row << (pop * C)) != 0 {
                colors |= 1_u64 << pop;
            }
            pop += 1;
        }
        colors
    }

    fn exact_pop_front_pairs(
        &self,
        back: usize,
        st: usize,
        co: usize,
        front: usize,
        tr: usize,
    ) -> u64 {
        if C > 8 {
            return 0;
        }

        let node = Self::exact_node_index(back, st, co, front);
        self.exact_pop[node * S + tr]
    }
}

/// Exact possible color mask of the child-side neighbor when the source's
/// parent/back neighbor is known.
const fn window_child_mask<const S: usize, const C: usize>(
    state: usize,
    scan: usize,
    push: Shift,
    back: usize,
    possible: &WinPossible<S, C>,
) -> u64 {
    if push {
        possible.right[state][scan][back]
    } else {
        possible.left[state][scan][back]
    }
}

/// Saturate one-sided balanced returns while keeping the exact child/front
/// color correlated through every recursive composition.
///
/// An exact node is `(back, state, scan, front)`, where `back` is the parent
/// cell and `front` is the immediate neighbor deeper into the excursion side.
/// For excursions with C <= 8, an outcome
/// `(return_state, pop_color, final_front_color)` means the computation
/// eventually moves back onto the parent in
/// `return_state`, leaving `pop_color` on this node's scanned cell and
/// `final_front_color` on its immediate child/front cell.  When a nested child
/// returns, its `pop_color` becomes the exact `front` color of the same-level
/// continuation.  The nested child's farther result is deliberately joined
/// there; retaining the current node's final front is nevertheless enough for
/// the radius-2 same-cell crossing product. Larger alphabets keep only
/// the final pop color.
fn side_excursions<const S: usize, const C: usize>(
    instrs: &BkwInstrs<S, C>,
    windows: &WinPossible<S, C>,
    push: Shift,
) -> SideExcursions<S, C> {
    struct PushEq {
        source: usize,
        back: usize,
        print: usize,
    }

    fn add_outcome<const S: usize>(
        outcomes: &mut [u64],
        q: &mut VecDeque<(usize, usize, u64)>,
        node: usize,
        tr: usize,
        colors: u64,
    ) {
        let index = node * S + tr;
        let added = colors & !outcomes[index];
        if added != 0 {
            outcomes[index] |= added;
            q.push_back((node, tr, added));
        }
    }

    fn encode_outcome<const C: usize>(
        pop: usize,
        front: usize,
        keep_front: bool,
    ) -> u64 {
        if keep_front {
            1_u64 << (pop * C + front)
        } else {
            1_u64 << pop
        }
    }

    fn outcome_pop_colors<const S: usize, const C: usize>(
        outcomes: u64,
        keep_front: bool,
    ) -> u64 {
        if keep_front {
            SideExcursions::<S, C>::outcome_pop_colors(outcomes)
        } else {
            outcomes
        }
    }

    let keep_front = C <= 8;
    let pop_shift = !push;
    let exact_nodes = C * S * C * C;
    let mut outcomes = vec![0_u64; exact_nodes * S];
    let trans = &instrs.instrs;

    // For fixed `push`, this maps [state][scan][exact back] to the exact
    // possible front colors of the local window.
    let fronts = if push { &windows.right } else { &windows.left };

    let mut pushes = Vec::new();
    let mut child_users =
        (0..exact_nodes).map(|_| Vec::new()).collect::<Vec<_>>();
    let mut continuation_users =
        (0..exact_nodes).map(|_| Vec::new()).collect::<Vec<_>>();
    let mut registered_continuations = Vec::<Vec<usize>>::new();
    let mut q = VecDeque::new();

    for back in 0..C {
        for st in 0..S {
            for co in 0..C {
                for front in set_bits(fronts[st][co][back]) {
                    let source =
                        SideExcursions::<S, C>::exact_node_index(
                            back, st, co, front,
                        );
                    let Some((print, shift, tr)) = trans[st][co] else {
                        continue;
                    };

                    if shift == pop_shift {
                        add_outcome::<S>(
                            &mut outcomes,
                            &mut q,
                            source,
                            tr,
                            encode_outcome::<C>(
                                print, front, keep_front,
                            ),
                        );
                        continue;
                    }

                    // Push deeper.  The old exact `front` becomes the child's
                    // scanned color; enumerate only exact farther-front colors
                    // admitted by the current window relation.
                    let child_fronts = fronts[tr][front][print];
                    if child_fronts == 0 {
                        continue;
                    }

                    let eq_i = pushes.len();
                    pushes.push(PushEq {
                        source,
                        back,
                        print,
                    });
                    registered_continuations.push(Vec::new());

                    for child_front in set_bits(child_fronts) {
                        let child =
                            SideExcursions::<S, C>::exact_node_index(
                                print,
                                tr,
                                front,
                                child_front,
                            );
                        child_users[child].push(eq_i);
                    }
                }
            }
        }
    }

    while let Some((node, return_st, added_colors)) = q.pop_front() {
        // Newly completed nested-child outcomes reveal exact same-level
        // continuation nodes: the child's final pop color is precisely the
        // continuation's new `front` color.
        for &eq_i in &child_users[node] {
            let source = pushes[eq_i].source;
            let back = pushes[eq_i].back;
            let print = pushes[eq_i].print;

            for child_pop in set_bits(outcome_pop_colors::<S, C>(
                added_colors,
                keep_front,
            )) {
                let continuation =
                    SideExcursions::<S, C>::exact_node_index(
                        back, return_st, print, child_pop,
                    );

                // The same continuation can be discovered through several
                // exact child-front witnesses. Register it only once per
                // equation to keep the reverse worklist small.
                if registered_continuations[eq_i]
                    .contains(&continuation)
                {
                    continue;
                }
                registered_continuations[eq_i].push(continuation);
                continuation_users[continuation].push(eq_i);

                for tr in 0..S {
                    let current = outcomes[continuation * S + tr];
                    if current != 0 {
                        add_outcome::<S>(
                            &mut outcomes,
                            &mut q,
                            source,
                            tr,
                            current,
                        );
                    }
                }
            }
        }

        // If this exact node is already registered as a same-level
        // continuation, every new outcome is inherited by its outer source.
        for &eq_i in &continuation_users[node] {
            add_outcome::<S>(
                &mut outcomes,
                &mut q,
                pushes[eq_i].source,
                return_st,
                added_colors,
            );
        }
    }

    // Build the old aggregate API only after the stronger exact-front fixed
    // point is complete.  Existing halfblank/frontier/halt users therefore
    // get the stronger relation without needing to carry another index.
    let ret_len = C * S * C;
    let mut ret = vec![0_u64; ret_len];
    let mut pop = vec![0_u64; ret_len * S];
    let mut blank_ret = vec![0_u64; ret_len];

    for back in 0..C {
        for st in 0..S {
            for co in 0..C {
                let aggregate =
                    SideExcursions::<S, C>::ret_index(back, st, co);
                for front in set_bits(fronts[st][co][back]) {
                    let node = SideExcursions::<S, C>::exact_node_index(
                        back, st, co, front,
                    );

                    for tr in 0..S {
                        let outcomes = outcomes[node * S + tr];
                        if outcomes == 0 {
                            continue;
                        }
                        ret[aggregate] |= 1_u64 << tr;
                        pop[aggregate * S + tr] |=
                            outcome_pop_colors::<S, C>(
                                outcomes, keep_front,
                            );
                        // Bit zero is (pop 0, final front 0), or just pop 0
                        // in the wider-alphabet encoding. Test the endpoint
                        // only after closing over all nested return colors.
                        if outcomes & 1 != 0 {
                            blank_ret[aggregate] |= 1_u64 << tr;
                        }
                    }
                }
            }
        }
    }

    SideExcursions {
        ret,
        pop,
        blank_ret,
        exact_pop: outcomes,
    }
}

/// Sound over-approximation of reachable one-sided-blank configurations.
///
/// `blank_side == false` describes `0+ [color] ?`.
/// `blank_side == true`  describes `? [color] 0+`.
///
/// The worklist keeps the blank side clean at abstract checkpoints, but may
/// cross through dirty intermediate configurations via balanced excursions.
/// The unconstrained side may use arbitrary balanced excursions.
fn halfblank_slots<const S: usize, const C: usize>(
    instrs: &BkwInstrs<S, C>,
    windows: &WinPossible<S, C>,
    blank_side: Shift,
    toward: &SideExcursions<S, C>,
    away: &SideExcursions<S, C>,
) -> [[u64; C]; S] {
    let mut possible = [[0_u64; C]; S];
    let trans = &instrs.instrs;

    let mut q = VecDeque::new();
    let away_side = !blank_side;

    let push = |st: usize,
                co: usize,
                near: usize,
                possible: &mut [[u64; C]; S],
                q: &mut VecDeque<(usize, usize)>| {
        // Exact halfblank checkpoint:
        //   left blank:  0 [scan] near
        //   right blank: near [scan] 0
        // Keep only exact local windows admitted by the forward abstraction.
        let child_colors =
            window_child_mask(st, co, away_side, 0, windows);
        let bit = 1_u64 << near;
        if child_colors & bit != 0 && possible[st][co] & bit == 0 {
            possible[st][co] |= bit;
            q.push_back((SideExcursions::<S, C>::node(st, co), near));
        }
    };

    // The true blank initial configuration has exact zero on both sides.
    push(0, 0, 0, &mut possible, &mut q);

    // The last excursion toward this side can start with arbitrary dirt:
    // it may erase marks left by earlier visits to the same boundary.
    // A return to a blank half necessarily has zero final boundary cells.
    // The inward neighbor is untouched throughout that excursion.
    #[expect(clippy::disallowed_names)]
    for (st, row) in trans.iter().enumerate() {
        for (scan, &instr) in row.iter().enumerate() {
            let Some((print, shift, tr)) = instr else {
                continue;
            };
            if shift != blank_side {
                continue;
            }
            for near in 0..C {
                let children =
                    window_child_mask(st, scan, shift, near, windows);
                for state in set_bits(
                    toward.blank_returns_from_mask(print, tr, children),
                ) {
                    push(state, print, near, &mut possible, &mut q);
                }
            }
        }
    }

    while let Some((node, near)) = q.pop_front() {
        let (st, co) = SideExcursions::<S, C>::decode(node);

        let Some((print, shift, tr)) = trans[st][co] else {
            continue;
        };

        if shift == away_side {
            // A complete arbitrary excursion into the unconstrained side can
            // return to this same boundary.  Because `near` is exact, start
            // the excursion in that exact child color.  Its final pop color
            // is the new exact inward-neighbor color at the returned
            // halfblank checkpoint.
            for return_st in set_bits(away.ret_states(print, tr, near))
            {
                for pop_color in set_bits(
                    away.pop_colors(print, tr, near, return_st),
                ) {
                    push(
                        return_st,
                        print,
                        pop_color,
                        &mut possible,
                        &mut q,
                    );
                }
            }
        }

        if shift == blank_side {
            // Move into the blank side.  The source checkpoint already proves
            // that exact neighbor is zero.  The old head joins the opposite
            // side, so the transition's print becomes the new exact inward
            // neighbor.
            push(tr, 0, print, &mut possible, &mut q);
        } else if print == 0 {
            // Move directly away from the blank side while leaving zero on
            // the old head cell.  The old exact `near` becomes the new scan;
            // enumerate the next outward neighbor from the exact target
            // window with blank back/parent color 0.
            for next_near in set_bits(window_child_mask(
                tr, near, away_side, 0, windows,
            )) {
                push(tr, near, next_near, &mut possible, &mut q);
            }
        }
    }

    possible
}

/// Sound over-approximation of reachable fresh-frontier configurations.
///
/// `frontier_side == false` describes a head at the left edge of the visited
/// interval, with the immediate cell to the left still an unvisited blank.
/// `frontier_side == true` is the symmetric right edge.
///
/// From a frontier checkpoint the machine may make an arbitrary balanced
/// excursion inward and return to the same frontier cell, or it may move
/// outward onto the next fresh cell, whose scanned color is exactly 0.  A
/// direct inward move that does not return is not itself a frontier checkpoint.
fn frontier_slots<const S: usize, const C: usize>(
    instrs: &BkwInstrs<S, C>,
    windows: &WinPossible<S, C>,
    frontier_side: Shift,
    inward: &SideExcursions<S, C>,
) -> [[u64; C]; S] {
    let mut possible = [[0_u64; C]; S];
    let trans = &instrs.instrs;

    let mut q = VecDeque::new();

    let push = |st: usize,
                co: usize,
                near: usize,
                possible: &mut [[u64; C]; S],
                q: &mut VecDeque<(usize, usize)>| {
        // Exact frontier checkpoint:
        //   left frontier:  0 [scan] near
        //   right frontier: near [scan] 0
        // The outward zero is still unvisited, while `near` is the exact
        // immediate color on the already visited/inward side.
        let window_ok = if frontier_side {
            windows.right[st][co][near] & 1 != 0
        } else {
            windows.right[st][co][0] & (1_u64 << near) != 0
        };
        let bit = 1_u64 << near;

        if window_ok && possible[st][co] & bit == 0 {
            possible[st][co] |= bit;
            q.push_back((SideExcursions::<S, C>::node(st, co), near));
        }
    };

    // The initial blank configuration is simultaneously both frontiers, and
    // its inward neighbor is also exact blank.
    push(0, 0, 0, &mut possible, &mut q);

    let inward_side = !frontier_side;

    while let Some((node, near)) = q.pop_front() {
        let (st, co) = SideExcursions::<S, C>::decode(node);

        let Some((print, shift, tr)) = trans[st][co] else {
            continue;
        };

        if shift == frontier_side {
            // Advance onto a fresh blank.  The old frontier cell becomes the
            // new exact inward neighbor with the transition's printed color.
            push(tr, 0, print, &mut possible, &mut q);
            continue;
        }

        debug_assert_eq!(shift, inward_side);

        // Move onto the exact inward neighbor.  The old frontier cell is the
        // child's parent/back cell and contains exactly `print` after the
        // departure.  When the excursion returns, its final pop color is the
        // new exact inward-neighbor color at this frontier checkpoint.
        for return_st in set_bits(inward.ret_states(print, tr, near)) {
            for pop_color in
                set_bits(inward.pop_colors(print, tr, near, return_st))
            {
                push(
                    return_st,
                    print,
                    pop_color,
                    &mut possible,
                    &mut q,
                );
            }
        }
    }

    possible
}

/// Exact-window closure generated from fresh-frontier checkpoints and complete
/// same-cell one-sided excursions.
///
/// Every tape cell is first visited while it is a visited-interval frontier.
/// Between two consecutive visits to that same cell, the head must stay
/// strictly on one side of it; otherwise it would have crossed the cell and
/// visited it earlier.  Therefore seeding all reachable frontier windows and
/// closing under the exact-front excursion relation is a sound
/// over-approximation of every local window reachable from blank.
fn same_cell_crossing_windows_radius1_from_blank<
    const S: usize,
    const C: usize,
>(
    instrs: &BkwInstrs<S, C>,
    windows: &WinPossible<S, C>,
    left_any: &SideExcursions<S, C>,
    right_any: &SideExcursions<S, C>,
) -> [[[u64; C]; C]; S] {
    let left_frontier =
        frontier_slots(instrs, windows, false, right_any);
    let right_frontier =
        frontier_slots(instrs, windows, true, left_any);
    let mut possible = [[[0_u64; C]; C]; S];
    let mut q = VecDeque::new();
    let trans = &instrs.instrs;

    let push =
        |st: usize,
         scan: usize,
         left: usize,
         right: usize,
         possible: &mut [[[u64; C]; C]; S],
         q: &mut VecDeque<(usize, usize, usize, usize)>| {
            let bit = 1_u64 << right;
            if windows.right[st][scan][left] & bit != 0
                && possible[st][scan][left] & bit == 0
            {
                possible[st][scan][left] |= bit;
                q.push_back((st, scan, left, right));
            }
        };

    // Every frontier checkpoint is already an exact local window: the outward
    // neighbor is fresh zero and the inward neighbor is retained exactly.
    for st in 0..S {
        for scan in 0..C {
            for near in set_bits(left_frontier[st][scan]) {
                push(st, scan, 0, near, &mut possible, &mut q);
            }

            for near in set_bits(right_frontier[st][scan]) {
                push(st, scan, near, 0, &mut possible, &mut q);
            }
        }
    }

    // Keep the true initial window explicit even if later frontier tightening
    // becomes stronger than necessary for some intermediate window relation.
    push(0, 0, 0, 0, &mut possible, &mut q);

    while let Some((st, scan, left, right)) = q.pop_front() {
        let Some((print, shift, child_st)) = trans[st][scan] else {
            continue;
        };

        // A balanced excursion updates the departure side only.
        let step = WindowMove::new(shift, left, right, print);
        let excursions = if shift { right_any } else { left_any };
        for front in set_bits(step.allowed(windows, child_st)) {
            for return_st in 0..S {
                let colors = excursions.exact_pop_colors(
                    print, child_st, step.scan, front, return_st,
                );
                for color in set_bits(colors) {
                    let [left, right] = step.orient(step.buried, color);
                    push(
                        return_st,
                        print,
                        left,
                        right,
                        &mut possible,
                        &mut q,
                    );
                }
            }
        }
    }

    possible
}

/// Exact two-cell inward prefixes at fresh-frontier checkpoints.
///
/// Bit `near * C + far` in `possible[state][scan]` means the frontier can be
/// reached with the first two cells on the visited/inward side exactly
/// `(near, far)`.  Keeping this pair here avoids the old radius-2 seed step
/// taking a Cartesian product with every possible second-neighbor color.
fn frontier_pair_slots<const S: usize, const C: usize>(
    instrs: &BkwInstrs<S, C>,
    windows: &WinPossible<S, C>,
    frontier_side: Shift,
    inward: &SideExcursions<S, C>,
) -> [[u64; C]; S] {
    debug_assert!(C <= 8);

    let mut possible = [[0_u64; C]; S];
    let trans = &instrs.instrs;

    let mut q = VecDeque::new();
    let push = |st: usize,
                co: usize,
                near: usize,
                far: usize,
                possible: &mut [[u64; C]; S],
                q: &mut VecDeque<(usize, usize)>| {
        let window_ok = if frontier_side {
            // Right frontier: `near [scan] 0`.
            windows.right[st][co][near] & 1 != 0
        } else {
            // Left frontier: `0 [scan] near`.
            windows.right[st][co][0] & (1_u64 << near) != 0
        };
        if !window_ok {
            return;
        }

        let pair = near * C + far;
        let bit = 1_u64 << pair;
        if possible[st][co] & bit == 0 {
            possible[st][co] |= bit;
            q.push_back((SideExcursions::<S, C>::node(st, co), pair));
        }
    };

    // The initial blank tape is both frontiers and has two exact inward zeros.
    push(0, 0, 0, 0, &mut possible, &mut q);

    let inward_side = !frontier_side;
    while let Some((node, pair)) = q.pop_front() {
        let (st, co) = SideExcursions::<S, C>::decode(node);
        let near = pair / C;
        let far = pair % C;
        let Some((print, shift, tr)) = trans[st][co] else {
            continue;
        };

        if shift == frontier_side {
            // Move onto a fresh blank.  The old frontier cell and its old
            // inward neighbor become the new first two inward cells.
            push(tr, 0, print, near, &mut possible, &mut q);
            continue;
        }

        debug_assert_eq!(shift, inward_side);

        // Move inward and make a complete balanced excursion.  The strong
        // excursion relation updates both retained inward cells jointly.
        for return_st in 0..S {
            for outcome in
                set_bits(inward.exact_pop_front_pairs(
                    print, tr, near, far, return_st,
                ))
            {
                let pop_color = outcome / C;
                let final_front = outcome % C;
                push(
                    return_st,
                    print,
                    pop_color,
                    final_front,
                    &mut possible,
                    &mut q,
                );
            }
        }
    }

    possible
}

/// Radius-2 same-cell crossing closure.  A checkpoint retains
/// `l2 l1 [scan] r1 r2` in one forward witness.  The ordinary radius-one
/// window remains the storage/reduced-product interface; the second-neighbor
/// pair is packed into one u64 per exact local window.
///
/// Radius-2 frontier seeds are themselves propagated with exact two-cell
/// inward prefixes.  This is both stronger and usually much smaller than the
/// previous `frontier_slots x all second colors` Cartesian seed set.
///
/// The worklist is bucketed by the ordinary radius-one window.  Newly learned
/// `(l2,r2)` bits for the same window are coalesced into one queue entry, which
/// avoids pushing a six-usize tuple for every individual radius-2 checkpoint.
fn same_cell_crossing_windows_radius2_from_blank<
    const S: usize,
    const C: usize,
>(
    instrs: &BkwInstrs<S, C>,
    windows: &WinPossible<S, C>,
    left_any: &SideExcursions<S, C>,
    right_any: &SideExcursions<S, C>,
) -> Radius2Possible<S, C> {
    debug_assert!(C <= 8);

    let left_frontier =
        frontier_pair_slots(instrs, windows, false, right_any);
    let right_frontier =
        frontier_pair_slots(instrs, windows, true, left_any);
    let window_count = S * C * C * C;
    let mut possible2 = vec![0_u64; window_count];
    let mut pending = vec![0_u64; window_count];
    let mut q = VecDeque::<usize>::new();
    let trans = &instrs.instrs;

    let push = |st: usize,
                scan: usize,
                l2: usize,
                left: usize,
                right: usize,
                r2: usize,
                possible2: &mut [u64],
                pending: &mut [u64],
                q: &mut VecDeque<usize>| {
        if windows.right[st][scan][left] & (1_u64 << right) == 0 {
            return;
        }

        let pair = l2 * C + r2;
        let bit = 1_u64 << pair;
        let index = bkw_window_index::<C>(st, scan, left, right);
        if possible2[index] & bit != 0 {
            return;
        }

        possible2[index] |= bit;
        let was_empty = pending[index] == 0;
        pending[index] |= bit;
        if was_empty {
            q.push_back(index);
        }
    };

    // Left frontier: `0 0 [scan] r1 r2`.
    for st in 0..S {
        for scan in 0..C {
            for pair in set_bits(left_frontier[st][scan]) {
                let r1 = pair / C;
                let r2 = pair % C;
                push(
                    st,
                    scan,
                    0,
                    0,
                    r1,
                    r2,
                    &mut possible2,
                    &mut pending,
                    &mut q,
                );
            }

            // Right frontier: `l2 l1 [scan] 0 0`.
            for pair in set_bits(right_frontier[st][scan]) {
                let l1 = pair / C;
                let l2 = pair % C;
                push(
                    st,
                    scan,
                    l2,
                    l1,
                    0,
                    0,
                    &mut possible2,
                    &mut pending,
                    &mut q,
                );
            }
        }
    }

    // Preserve the concrete initial radius-2 checkpoint explicitly.
    push(0, 0, 0, 0, 0, 0, &mut possible2, &mut pending, &mut q);

    while let Some(index) = q.pop_front() {
        // Clear the pending bucket before propagating it.  If this propagation
        // discovers another pair for the same window, `push` simply queues the
        // window once more with only that new delta.
        let checkpoint_pairs = core::mem::take(&mut pending[index]);

        let right = index % C;
        let rest = index / C;
        let left = rest % C;
        let rest = rest / C;
        let scan = rest % C;
        let st = rest / C;

        let Some((print, shift, child_st)) = trans[st][scan] else {
            continue;
        };

        let step = WindowMove::new(shift, left, right, print);
        let excursions = if shift { right_any } else { left_any };
        for checkpoint in set_bits(checkpoint_pairs) {
            let [fixed, front] =
                step.orient(checkpoint / C, checkpoint % C);
            for return_st in 0..S {
                let outcomes = excursions.exact_pop_front_pairs(
                    print, child_st, step.scan, front, return_st,
                );
                for outcome in set_bits(outcomes) {
                    let [left, right] =
                        step.orient(step.buried, outcome / C);
                    let [l2, r2] = step.orient(fixed, outcome % C);
                    push(
                        return_st,
                        print,
                        l2,
                        left,
                        right,
                        r2,
                        &mut possible2,
                        &mut pending,
                        &mut q,
                    );
                }
            }
        }
    }

    Radius2Possible::from_pairs(possible2)
}

/// Tighten the local-window relation with the same-cell crossing reduced
/// product.  The radius-one closure is intentionally run first on each round:
/// when that cheaper relation removes a window, rebuilding radius-2 immediately
/// would be wasted work because the excursion grammar must be recomputed on the
/// smaller graph anyway.  Radius-2 therefore runs only after radius-one is
/// stable for the current window graph.  Both refinements are monotone
/// intersections, so this scheduling preserves the same joint fixed point.
fn refine_windows_by_same_cell_crossings<
    const S: usize,
    const C: usize,
>(
    instrs: &BkwInstrs<S, C>,
    windows: &mut WinPossible<S, C>,
    first_any: Option<(SideExcursions<S, C>, SideExcursions<S, C>)>,
) -> (
    SideExcursions<S, C>,
    SideExcursions<S, C>,
    Radius2Possible<S, C>,
) {
    let mut initial = first_any;
    loop {
        let (left_any, right_any) =
            initial.take().unwrap_or_else(|| {
                (
                    side_excursions(instrs, windows, false),
                    side_excursions(instrs, windows, true),
                )
            });

        let crossing1 = same_cell_crossing_windows_radius1_from_blank(
            instrs, windows, &left_any, &right_any,
        );
        if windows.refine_crossing_reachability_relation(&crossing1) {
            continue;
        }

        if C <= 8 {
            let radius2 = same_cell_crossing_windows_radius2_from_blank(
                instrs, windows, &left_any, &right_any,
            );
            let crossing2 = radius2.radius1_projection();
            if windows.refine_crossing_reachability_relation(&crossing2)
            {
                continue;
            }
            return (left_any, right_any, radius2);
        }

        return (left_any, right_any, Radius2Possible::disabled());
    }
}

/// Close same-cell crossings and whole-side reachability together.  This is
/// used both for the initial forward relation and after an ordered-prefix
/// domain removes local windows, so radius-2/JointShort feedback reaches the
/// same reduced-product fixed point instead of using a stale radius-2 table.
fn refine_windows_by_crossings_and_sides<
    const S: usize,
    const C: usize,
>(
    instrs: &BkwInstrs<S, C>,
    windows: &mut WinPossible<S, C>,
    first_crossings: Option<(
        SideExcursions<S, C>,
        SideExcursions<S, C>,
        Radius2Possible<S, C>,
    )>,
    first_any: Option<(SideExcursions<S, C>, SideExcursions<S, C>)>,
) -> (
    SidePossible<S, C>,
    SideExcursions<S, C>,
    SideExcursions<S, C>,
    Radius2Possible<S, C>,
) {
    let mut initial = first_crossings;
    let mut initial_any = first_any;
    loop {
        let (left_any, right_any, radius2) =
            initial.take().unwrap_or_else(|| {
                refine_windows_by_same_cell_crossings(
                    instrs,
                    windows,
                    initial_any.take(),
                )
            });
        let sides =
            Prog::<S, C>::side_possible_from_blank(instrs, windows);
        if !windows.refine_side_reachability_relation(&sides) {
            return (sides, left_any, right_any, radius2);
        }
    }
}

/// Independent per-color forward abstraction of capped counts strictly beyond
/// the immediate neighbors.
///
/// For one nonblank color at a time, each side count is `0`, `1`, or `2+`.
/// On an R move, old `left` enters the new left tail. The newly exposed
/// `new_right` is removed from the old right tail count; removing one tracked
/// color from `2+` leaves either `1` or `2+`. L moves are symmetric.
#[expect(clippy::cast_possible_truncation)]
fn color_tail_count_from_blank<const S: usize, const C: usize>(
    instrs: &BkwInstrs<S, C>,
    windows: &WinPossible<S, C>,
) -> ColorTailCountPossible<S, C> {
    fn add_neighbor(count: u8, matches: bool) -> u8 {
        if matches { (count + 1).min(2) } else { count }
    }

    /// Bitset over residual capped counts after exposing one cell from a tail.
    ///
    /// A zero bitset means the exposed color contradicts the old capped count.
    const fn residual_mask(count: u8, exposed_matches: bool) -> u8 {
        #[expect(clippy::match_same_arms)]
        match (count, exposed_matches) {
            (0, false) => 0b001,
            (0, true) => 0,
            (1, false) => 0b010,
            (1, true) => 0b001,
            (2, false) => 0b100,
            (2, true) => 0b110,
            _ => 0,
        }
    }

    let trans = &instrs.instrs;

    let mut possible = ColorTailCountPossible::new();
    let mut q = VecDeque::new();

    let push = |st: usize,
                left: usize,
                scan: usize,
                right: usize,
                color: usize,
                status: u8,
                possible: &mut ColorTailCountPossible<S, C>,
                q: &mut VecDeque<(
        usize,
        usize,
        usize,
        usize,
        usize,
        u8,
    )>| {
        if windows.right[st][scan][left] & (1_u64 << right) == 0 {
            return;
        }

        if !possible.insert(st, scan, left, right, color, status) {
            return;
        }
        q.push_back((st, left, scan, right, color, status));
    };

    for color in 1..C {
        push(0, 0, 0, 0, color, 0, &mut possible, &mut q);
    }

    while let Some((st, left, scan, right, color, status)) =
        q.pop_front()
    {
        let Some((print, shift, tr)) = trans[st][scan] else {
            continue;
        };

        let step = WindowMove::new(shift, left, right, print);
        let [pushed, pulled] = step.orient(status % 3, status / 3);
        let pushed = add_neighbor(pushed, step.buried == color);
        for exposed in set_bits(step.allowed(windows, tr)) {
            let [left, right] = step.neighbors(exposed);
            for count in set_bits(u64::from(residual_mask(
                pulled,
                exposed == color,
            ))) {
                let [l, r] = step.orient(pushed, count as u8);
                push(
                    tr,
                    left,
                    step.scan,
                    right,
                    color,
                    l + 3 * r,
                    &mut possible,
                    &mut q,
                );
            }
        }
    }

    possible
}

/// Pairwise same-run presence abstraction retained alongside the capped-count layer.
///
/// A newly exposed cell can equal at most one member of an unordered color
/// pair, so consuming it makes at most one pair component uncertain. This
/// keeps each transition to at most two residual-status branches in concrete
/// runs, while the stored 16-bit mask retains all same-run correlations.
fn pair_tail_presence_from_blank<const S: usize, const C: usize>(
    instrs: &BkwInstrs<S, C>,
    windows: &WinPossible<S, C>,
) -> PairTailPresencePossible<S, C> {
    fn residual_mask(
        present: bool,
        exposed: usize,
        color: usize,
    ) -> u8 {
        if !present {
            u8::from(exposed != color)
        } else if exposed == color {
            0b11
        } else {
            0b10
        }
    }

    let trans = &instrs.instrs;

    let mut possible = PairTailPresencePossible::new();
    if C < 3 {
        return possible;
    }

    let mut q = VecDeque::new();

    let push = |st: usize,
                left: usize,
                scan: usize,
                right: usize,
                a: usize,
                b: usize,
                status: u8,
                possible: &mut PairTailPresencePossible<S, C>,
                q: &mut VecDeque<(
        usize,
        usize,
        usize,
        usize,
        usize,
        usize,
        u8,
    )>| {
        if windows.right[st][scan][left] & (1_u64 << right) == 0 {
            return;
        }

        let pair = PairTailPresencePossible::<S, C>::pair_index(a, b);
        if !possible.insert(st, scan, left, right, pair, status) {
            return;
        }
        q.push_back((st, left, scan, right, a, b, status));
    };

    for a in 1..C {
        for b in (a + 1)..C {
            push(0, 0, 0, 0, a, b, 0, &mut possible, &mut q);
        }
    }

    while let Some((st, left, scan, right, a, b, status)) =
        q.pop_front()
    {
        let Some((print, shift, tr)) = trans[st][scan] else {
            continue;
        };

        let step = WindowMove::new(shift, left, right, print);
        let [push_a, pull_a] =
            step.orient(status & 1 != 0, status & 2 != 0);
        let [push_b, pull_b] =
            step.orient(status & 4 != 0, status & 8 != 0);
        let pushed = u8::from(push_a || step.buried == a)
            | (u8::from(push_b || step.buried == b) << 2);
        for exposed in set_bits(step.allowed(windows, tr)) {
            let [left, right] = step.neighbors(exposed);
            let a_mask = residual_mask(pull_a, exposed, a);
            let b_mask = residual_mask(pull_b, exposed, b);
            for a_bit in 0..2_u8 {
                if a_mask & (1 << a_bit) == 0 {
                    continue;
                }
                for b_bit in 0..2_u8 {
                    if b_mask & (1 << b_bit) == 0 {
                        continue;
                    }
                    let [l, r] =
                        step.orient(pushed, a_bit | (b_bit << 2));
                    push(
                        tr,
                        left,
                        step.scan,
                        right,
                        a,
                        b,
                        l | (r << 1),
                        &mut possible,
                        &mut q,
                    );
                }
            }
        }
    }

    possible
}

/// Joint forward abstraction of whether each whole side is exactly blank or
/// definitely dirty (contains at least one nonblank), conditioned on the exact
/// local window `(left, scan, right)`.
///
/// Unlike a state/scan-only table, the status pair and local neighbor colors
/// travel through one abstract run. When moving into a dirty side, consuming
/// its nearest nonblank may expose either an all-blank or still-dirty residual;
/// consuming a blank from a dirty side leaves the residual definitely dirty.
/// The global `WinPossible` relation is used only as a sound cap on newly
/// exposed neighbor colors.
fn joint_blank_status_from_blank<const S: usize, const C: usize>(
    instrs: &BkwInstrs<S, C>,
    windows: &WinPossible<S, C>,
) -> JointBlankPossible<S, C> {
    let trans = &instrs.instrs;

    let mut possible = JointBlankPossible::new();
    let mut q = VecDeque::new();

    let push =
        |st: usize,
         left: usize,
         scan: usize,
         right: usize,
         flags: u8,
         possible: &mut JointBlankPossible<S, C>,
         q: &mut VecDeque<(usize, usize, usize, usize, u8)>| {
            // Exact blank-side facts force the corresponding immediate neighbor
            // to zero. Reject inconsistent abstract states rather than letting a
            // later join make them useful.
            if flags & LEFT_BLANK_FLAG != 0 && left != 0 {
                return;
            }
            if flags & RIGHT_BLANK_FLAG != 0 && right != 0 {
                return;
            }

            // Keep only globally reachable exact windows. This is conservative:
            // the status product may still join dirty-tail contents, but can never
            // invent a local window that the existing forward abstraction rejects.
            if windows.right[st][scan][left] & (1_u64 << right) == 0 {
                return;
            }

            let bit = 1_u8 << flags;
            let index = bkw_window_index::<C>(st, scan, left, right);
            if possible.windows[index] & bit != 0 {
                return;
            }

            possible.windows[index] |= bit;
            possible.any[st][scan] |= bit;
            q.push_back((st, left, scan, right, flags));
        };

    push(0, 0, 0, 0, BOTH_BLANK_FLAGS, &mut possible, &mut q);

    while let Some((st, left, scan, right, flags)) = q.pop_front() {
        let Some((print, shift, tr)) = trans[st][scan] else {
            continue;
        };

        let step = WindowMove::new(shift, left, right, print);
        let [push_flag, pull_flag] =
            step.orient(LEFT_BLANK_FLAG, RIGHT_BLANK_FLAG);
        let pushed = if print == 0 { flags & push_flag } else { 0 };
        let allowed = step.allowed(windows, tr);
        let mut emit = |color, status| {
            let [left, right] = step.neighbors(color);
            push(
                tr,
                left,
                step.scan,
                right,
                status,
                &mut possible,
                &mut q,
            );
        };
        // A dirty side can stay dirty after any pull. Only consuming its
        // last nonblank can leave a blank residual, whose neighbor is zero.
        let blank = flags & pull_flag != 0;
        if !blank {
            for color in set_bits(allowed) {
                emit(color, pushed);
            }
        }
        if (blank || step.scan != 0) && allowed & 1 != 0 {
            emit(0, pushed | pull_flag);
        }
    }

    possible
}

fn blank_side_possible_from_blank_with_any<
    const S: usize,
    const C: usize,
>(
    instrs: &BkwInstrs<S, C>,
    windows: &WinPossible<S, C>,
    left_any: &SideExcursions<S, C>,
    right_any: &SideExcursions<S, C>,
) -> BlankSidePossible<S, C> {
    let left_half =
        halfblank_slots(instrs, windows, false, left_any, right_any);
    let right_half =
        halfblank_slots(instrs, windows, true, right_any, left_any);
    let joint = joint_blank_status_from_blank(instrs, windows);

    BlankSidePossible {
        left_half,
        right_half,
        joint,
    }
}

fn scc_from_reach<const S: usize>(
    reach: &[[bool; S]; S],
) -> ([usize; S], [u16; S], usize) {
    let mut comp = [usize::MAX; S];
    let mut masks = [0; S];
    let mut k = 0;

    for i in 0..S {
        if comp[i] != usize::MAX {
            continue;
        }
        let cid = k;
        k += 1;

        let mut mask: u16 = 0;
        for j in 0..S {
            if reach[i][j] && reach[j][i] {
                comp[j] = cid;
                mask |= 1 << j;
            }
        }
        masks[cid] = mask;
    }

    (comp, masks, k)
}

/// Reachability, component membership and displacement residues for halt slots.
fn displacement_components<const S: usize>(
    adj: &Adj<S>,
    next: &NextDir<S>,
) -> ([[bool; S]; S], [usize; S], [u16; S], usize, [i32; S]) {
    let reach = reachability::<S>(adj);
    let (comp, masks, k) = scc_from_reach::<S>(&reach);

    let mut res = [0; S];

    for cid in 0..k {
        let mask = masks[cid];
        if mask == 0 {
            continue;
        }

        let Some(root) = (0..S).find(|&v| (mask >> v) & 1 != 0) else {
            continue;
        };

        let in_comp: [bool; S] = from_fn(|v| ((mask >> v) & 1) == 1);

        let mut dist: [Option<i32>; S] = [None; S];
        dist[root] = Some(0);

        let mut q = VecDeque::new();
        q.push_back(root);

        let mut g = 0;

        while let Some(u) = q.pop_front() {
            let du = dist[u].unwrap();

            for dir in 0..2 {
                let w = if dir == 1 { 1 } else { -1 }; // R:+1, L:-1

                for &v in &next[u][dir] {
                    if !in_comp[v] {
                        continue;
                    }

                    let dv_new = du + w;

                    match dist[v] {
                        None => {
                            dist[v] = Some(dv_new);
                            q.push_back(v);
                        },
                        Some(dv) => {
                            // discrepancy = closed-walk displacement
                            let diff = dv_new - dv;
                            if diff != 0 && g != 1 {
                                g = gcd_i32(g, diff);
                            }
                        },
                    }
                }
            }
        }

        // fill residues
        for v in 0..S {
            if !in_comp[v] {
                continue;
            }
            let dv = dist[v].unwrap_or(0);
            res[v] = if g == 0 {
                dv
            } else {
                let mut r = dv % g;
                if r < 0 {
                    r += g;
                }
                r
            };
        }
    }

    (reach, comp, masks, k, res)
}

/// Bellman-Ford negative-cycle detection inside SCC.
/// If `negate` is true, weights are negated => detects positive
/// cycles of original graph.
fn has_neg_cycle_in_scc<const S: usize>(
    mask: u16,
    next: &NextDir<S>,
    negate: bool,
) -> bool {
    let mut nodes = [0; S];
    let mut n = 0;
    for v in 0..S {
        if ((mask >> v) & 1) == 1 {
            nodes[n] = v;
            n += 1;
        }
    }
    if n == 0 {
        return false;
    }

    let mut dist = [0; S];

    for iter in 0..n {
        let mut changed = false;

        for i in 0..n {
            let u = nodes[i];
            let du = dist[u];

            for dir in 0..2 {
                let mut w = if dir == 1 { 1 } else { -1 };
                if negate {
                    w = -w;
                }

                for &v in &next[u][dir] {
                    if ((mask >> v) & 1) == 0 {
                        continue;
                    }
                    let nv = du + w;
                    if nv < dist[v] {
                        dist[v] = nv;
                        changed = true;
                    }
                }
            }
        }

        if !changed {
            return false;
        }
        if iter == n - 1 && changed {
            return true;
        }
    }

    false
}

type ColorMask = u64;

/// Build the read->write color graph and the printed-color union together.
fn color_closure<const S: usize, const C: usize>(
    prog: &Prog<S, C>,
) -> ([ColorMask; C], ColorMask) {
    debug_assert!(C <= 64);

    let mut clo = [0; C];
    let mut printed = 0;

    // One instruction scan supplies both independent color facts.
    for ((_, read), &(print, _, _)) in prog.iter() {
        let bit = 1_u64 << print;
        clo[usize::from(read)] |= bit;
        printed |= bit;
    }

    for a in 0..C {
        clo[a] |= 1_u64 << a;
    }

    // Transitive closure (bitset Floyd).
    for k in 0..C {
        let kset = clo[k];
        for a in 0..C {
            if ((clo[a] >> k) & 1) != 0 {
                clo[a] |= kset;
            }
        }
    }

    (clo, printed)
}

fn unerasable_mask<const C: usize>(clo: &[ColorMask; C]) -> ColorMask {
    // bit i set => color i>0 cannot reach 0
    let mut m = 0;
    for a in 1..C {
        let can0 = (clo[a] & 1) != 0; // bit0 is color 0
        if !can0 {
            m |= 1 << a;
        }
    }
    m
}

impl<const S: usize, const C: usize> Prog<S, C> {
    fn entrypoints_and_indices(&self) -> (Entrypoints, Indices<S, C>) {
        let mut entrypoints = Entrypoints::new();
        let mut idx = indices_new::<S, C>();

        for (slot @ (st, _), &(pr, sh, tr)) in self.iter() {
            let (same, diff) = entrypoints.entry(tr).or_default();

            (if st == tr { same } else { diff }).push((slot, (pr, sh)));

            indices_add::<S, C>(&mut idx, st, tr, sh, pr);
        }

        indices_finalize::<S, C>(&mut idx);

        (entrypoints, idx)
    }

    /// Static halt-slot filter:
    /// - reachability + SCC residue gate (DC)
    /// - if SCC has both drift signs: keep conservative
    /// - if SCC is one-sided: do an *exact* “can we hit net displacement 0?” check
    ///   via a small bounded product-graph BFS (state × displacement window).
    #[expect(clippy::excessive_nesting)]
    pub fn halt_slots_disp_side(
        &self,
        idx: &Indices<S, C>,
    ) -> Set<Slot> {
        let (adj, preds, writers, next) = idx;

        let (reach, comp, masks, k, res) =
            displacement_components(adj, next);

        let mut has_neg = [false; S];
        let mut has_pos = [false; S];
        for cid in 0..k {
            let mask = masks[cid];
            has_neg[cid] = has_neg_cycle_in_scc::<S>(mask, next, false);
            has_pos[cid] = has_neg_cycle_in_scc::<S>(mask, next, true);
        }

        // A source uniquely identifies its component and weight orientation.
        let mut zero_reach = [None; S];

        let (max_st, max_co) = self.max_reached();

        (0..=max_st)
            .flat_map(|st| (0..=max_co).map(move |co| (st, co)))
            .filter(|slot @ &(st, co)| {
                // only consider missing slots as "candidate halting slots"
                self.get(slot).is_none()
                    && (co == 0 || {
                        let h = st as usize;
                        let co = co as usize;

                        for w in 0..2 {
                            let need = w ^ 1;

                            for &p in &preds[h][need] {
                                for &s0 in &writers[co][w] {
                                    if !reach[s0][p] {
                                        continue;
                                    }

                                    // across SCCs: conservative keep
                                    if comp[s0] != comp[p] {
                                        return true;
                                    }

                                    // same SCC
                                    let cid = comp[p];

                                    // residue gate (necessary; conservative if weak)
                                    if res[s0] != res[p] {
                                        continue;
                                    }

                                    // If SCC has both signs, congruence is about all we can use cheaply;
                                    // keep witness.
                                    if has_pos[cid] && has_neg[cid] {
                                        return true;
                                    }

                                    // SCC is one-sided (or bounded). Do exact disp==0 reachability.
                                    // Choose an orientation with NO negative cycles:
                                    // - if SCC has no neg cycles, use normal weights (R=+1,L=-1)
                                    // - if SCC has neg cycles but no pos cycles, negate weights
                                    let negate = has_neg[cid] && !has_pos[cid];

                                    let reachable = zero_reach[s0].get_or_insert_with(|| {
                                        zero_disp_reach_mask_one_sided_scc(
                                            masks[cid], next, s0, negate,
                                        )
                                    });
                                    if (*reachable >> p) & 1 == 0 {
                                        continue;
                                    }

                                    // Exact witness exists => keep candidate halt slot
                                    return true;
                                }
                            }
                        }

                        false
                    })
            })
            .collect()
    }

    /// Strengthen candidate halt slots with the color-aware one-sided
    /// excursion relation.
    ///
    /// For a nonblank scanned color, take the last departure from the eventual
    /// halting cell.  That transition must write the halting color and move
    /// into one side; until the final return, the head stays strictly on that
    /// side, so an ordinary balanced excursion from the entered child state
    /// must be able to return into the halting state.
    ///
    /// A halt scanning 0 has one additional possibility: the cell may be a
    /// first visit to a fresh blank frontier.  The dedicated frontier
    /// abstraction tracks that stronger visited-interval boundary property.
    /// Previously visited zero cells are covered by the same
    /// last-departure rule, with a transition that writes 0.
    fn halt_slots_side_excursion(
        slots: Set<Slot>,
        instrs: &BkwInstrs<S, C>,
    ) -> (Set<Slot>, Option<BkwWindowSeed<S, C>>) {
        if slots.is_empty() {
            return (slots, None);
        }

        let mut windows = Self::win_possible_from_blank(
            instrs,
            &instrs.forbid_left,
            &instrs.forbid_right,
        );
        // A completed halt-only closure has expanded every reachable slot
        // without finding an undefined instruction. A budget miss falls through.
        if instrs.writers.iter().skip(4).all(Vec::is_empty)
            && CrossingContexts::build_frames::<
                { CrossingContexts::ADJACENT_HISTORY },
                false,
                2,
                S,
                C,
            >(instrs, 4, 0, &windows, 256, 512, true)
            .is_some()
        {
            return (Set::new(), None);
        }
        if instrs.writers.iter().skip(2).all(Vec::is_empty)
            && (CrossingContexts::run_halt_closure::<2, 4, 2, S, C>(
                instrs,
            )
            .is_some()
                || CrossingContexts::run_halt_closure::<1, 2, 3, S, C>(
                    instrs,
                )
                .is_some()
                || CrossingContexts::pair_balance_halt_closure(instrs)
                    .is_some())
        {
            return (Set::new(), None);
        }
        let (left_any, right_any, radius2) =
            refine_windows_by_same_cell_crossings(
                instrs,
                &mut windows,
                None,
            );

        let frontiers =
            slots.iter().any(|&(_, color)| color == 0).then(|| {
                // At the left frontier, arbitrary balanced work is to the
                // right/inward side.  At the right frontier it is to the left.
                let left =
                    frontier_slots(instrs, &windows, false, &right_any);
                let right =
                    frontier_slots(instrs, &windows, true, &left_any);
                (left, right)
            });

        let filtered = slots
            .into_iter()
            .filter(|&(state, color)| {
                let h = state as usize;
                let co = color as usize;

                if !windows.any[h][co] {
                    return false;
                }

                if color == 0
                    && let Some((left_frontier, right_frontier)) =
                        &frontiers
                    && (left_frontier[h][0] != 0
                        || right_frontier[h][0] != 0)
                {
                    return true;
                }

                instrs.writers[co].iter().any(|&writer| {
                    let BkwWriter {
                        state: st,
                        scan: read,
                        shift,
                        next_state: child_st,
                    } = writer;
                    let child_colors =
                        window_neighbor_mask(st, read, shift, &windows);
                    let excursions =
                        if shift { &right_any } else { &left_any };

                    excursions.ret_from_mask_possible(
                        co,
                        child_st,
                        child_colors,
                        h,
                    )
                })
            })
            .collect();

        (
            filtered,
            Some(BkwWindowSeed {
                windows,
                initial_any: None,
                crossings: Some((left_any, right_any, radius2)),
            }),
        )
    }

    /// Construct the same half-blank facts for blank and zloop targets.
    fn bkw_halfblank_targets(
        instrs: &BkwInstrs<S, C>,
    ) -> BkwHalfblankTargets<S, C> {
        let windows = Self::win_possible_from_blank(
            instrs,
            &instrs.forbid_left,
            &instrs.forbid_right,
        );
        let left_any = side_excursions(instrs, &windows, false);
        let right_any = side_excursions(instrs, &windows, true);

        // false = left side blank:  0+ [color] ?
        // true  = right side blank: ? [color] 0+
        let left_half = halfblank_slots(
            instrs, &windows, false, &left_any, &right_any,
        );
        let right_half = halfblank_slots(
            instrs, &windows, true, &right_any, &left_any,
        );

        BkwHalfblankTargets {
            windows,
            left_any,
            right_any,
            left_half,
            right_half,
        }
    }

    /// Static target-shape filter for `0+ [color] 0+` blank predecessors.
    ///
    /// `halfblank_slots` tracks the stronger necessary condition that one
    /// whole side is blank in a reachable `(state, scanned color)` checkpoint,
    /// while retaining the exact immediate neighbor on the opposite side.
    /// Every exact blank target must therefore admit inward neighbor 0 in both
    /// the left-blank and right-blank abstractions.
    ///
    /// For a nonblank scanned color, also take the last departure from that
    /// target cell.  The untouched opposite side must already be blank at the
    /// departure, replacing the old weak `control state is reachable` gate.
    /// The departed side must then admit a clean return to the target state.
    fn blank_slots_side_clean(
        &self,
        instrs: &BkwInstrs<S, C>,
    ) -> (Set<Slot>, Option<BkwWindowSeed<S, C>>) {
        let slots = self.erase_slots();
        if slots.is_empty() {
            return (slots, None);
        }
        let BkwHalfblankTargets {
            windows,
            left_any,
            right_any,
            left_half,
            right_half,
        } = Self::bkw_halfblank_targets(instrs);

        let filtered = slots
            .into_iter()
            .filter(|&(state, color)| {
                let h = state as usize;
                let co = color as usize;

                // An exact `0+ [color] 0+` occurrence witnesses both
                // one-sided abstractions on the same concrete run.
                if left_half[h][co] & 1 == 0
                    || right_half[h][co] & 1 == 0
                {
                    return false;
                }

                // A scanned 0 may be a first visit to a fresh blank cell, so
                // there need not be an earlier departure from this cell.
                if color == 0 {
                    return true;
                }

                // For a nonzero scanned color, the cell was written earlier.
                // At its last departure before the target, the opposite side
                // is never touched again and therefore must already be blank.
                for &BkwWriter {
                    state: st,
                    scan: read,
                    shift,
                    next_state: child_st,
                } in &instrs.writers[co]
                {
                    let (opposite_half, excursions) = if shift {
                        // Depart right: left side remains untouched.
                        (&left_half, &right_any)
                    } else {
                        // Depart left: right side remains untouched.
                        (&right_half, &left_any)
                    };

                    if opposite_half[st][read] == 0 {
                        continue;
                    }

                    let child_colors =
                        window_child_mask(st, read, shift, 0, &windows);
                    let returns = excursions.blank_returns_from_mask(
                        co,
                        child_st,
                        child_colors,
                    );
                    if returns & (1_u64 << h) != 0 {
                        return true;
                    }
                }

                false
            })
            .collect();
        (
            filtered,
            Some(BkwWindowSeed {
                windows,
                initial_any: Some((left_any, right_any)),
                crossings: None,
            }),
        )
    }

    /// Filter one-sided zero targets by reachable halfblank shape:
    ///
    ///  ? [0] 0+  (side = R)
    ///  0+ [0] ?  (side = L)
    fn shifts_side_clean(
        shifts: Set<(State, Shift)>,
        instrs: &BkwInstrs<S, C>,
    ) -> (Set<(State, Shift)>, Option<BkwWindowSeed<S, C>>) {
        if shifts.is_empty() {
            return (shifts, None);
        }
        let BkwHalfblankTargets {
            windows,
            left_any,
            right_any,
            left_half,
            right_half,
        } = Self::bkw_halfblank_targets(instrs);
        let filtered = shifts
            .into_iter()
            .filter(|&(state, side)| {
                let h = state as usize;
                if side {
                    right_half[h][0] != 0
                } else {
                    left_half[h][0] != 0
                }
            })
            .collect();
        (
            filtered,
            Some(BkwWindowSeed {
                windows,
                initial_any: Some((left_any, right_any)),
                crossings: None,
            }),
        )
    }

    #[expect(clippy::disallowed_names)]
    fn spinout_shifts_side_clean(
        &self,
        instrs: &BkwInstrs<S, C>,
    ) -> (Set<(State, Shift)>, Option<BkwWindowSeed<S, C>>) {
        let shifts = self.zr_shifts();
        if shifts.is_empty() {
            return (shifts, None);
        }

        let windows = Self::win_possible_from_blank(
            instrs,
            &instrs.forbid_left,
            &instrs.forbid_right,
        );
        let left_any = side_excursions(instrs, &windows, false);
        let right_any = side_excursions(instrs, &windows, true);
        let left_frontier =
            frontier_slots(instrs, &windows, false, &right_any);
        let right_frontier =
            frontier_slots(instrs, &windows, true, &left_any);

        let mut filtered: Set<_> = shifts
            .into_iter()
            .filter(|&(state, side)| {
                let h = state as usize;
                if side {
                    right_frontier[h][0] != 0
                } else {
                    left_frontier[h][0] != 0
                }
            })
            .collect();
        if !filtered.is_empty() {
            let adjacent = CrossingContexts::build_frames::<
                { CrossingContexts::ADJACENT_HISTORY },
                false,
                2,
                S,
                C,
            >(
                instrs, 6, 0, &windows, 768, 0x0600, false
            );
            let contexts = adjacent.or_else(|| {
                if instrs
                    .writers
                    .iter()
                    .skip(4)
                    .any(|writers| !writers.is_empty())
                    || instrs
                        .instrs
                        .iter()
                        .filter(|row| row.iter().any(Option::is_some))
                        .take(3)
                        .count()
                        != 2
                {
                    return None;
                }
                CrossingContexts::build_frames::<
                    { CrossingContexts::BOUNDARY_HISTORY },
                    false,
                    2,
                    S,
                    C,
                >(
                    instrs, 7, 0, &windows, 0x0400, 0x0800, false
                )
            });
            if let Some((contexts, ..)) = contexts {
                filtered.retain(|&(state, side)| {
                    contexts
                        .by_slot
                        .get(&(usize::from(state), 0))
                        .is_some_and(|pairs| {
                            pairs
                                .iter()
                                .any(|p| p[usize::from(side)] == 0)
                        })
                });
            }
        }
        (
            filtered,
            Some(BkwWindowSeed {
                windows,
                initial_any: Some((left_any, right_any)),
                crossings: None,
            }),
        )
    }

    fn zloop_shifts_side_clean(
        &self,
        instrs: &BkwInstrs<S, C>,
    ) -> (Set<(State, Shift)>, Option<BkwWindowSeed<S, C>>) {
        Self::shifts_side_clean(self.blank_loops(), instrs)
    }

    fn cant_blank_by_color_graph(&self) -> bool {
        let (clo, printed) = color_closure::<S, C>(self);
        let bad = unerasable_mask::<C>(&clo);
        (printed & bad) != 0
    }
}

/// In the chosen orientation every cycle has nonnegative displacement.
/// Removing cycles leaves a simple path, so every path weighs at least
/// -(n - 1). On a zero-weight path that bound applies to both the prefix
/// and the remaining suffix, bounding each intermediate displacement.
fn zero_disp_reach_mask_one_sided_scc<const S: usize>(
    mask: u16,
    next: &NextDir<S>,
    src: usize,
    negate: bool,
) -> u16 {
    let bound = i32::try_from(mask.count_ones())
        .expect("u16 component count fits in i32")
        - 1;
    // A u16 component mask gives at most 31 displacement bits per state.
    let zero = 1_u32 << bound;
    let mut visited = [0_u32; S];
    visited[src] = zero;
    let mut reached = 1_u16 << src;
    let mut queue = VecDeque::from([(src, 0_i32)]);
    while let Some((state, disp)) = queue.pop_front() {
        for (dir, successors) in next[state].iter().enumerate() {
            let delta = if (dir == 1) ^ negate { 1 } else { -1 };
            let next_disp = disp + delta;
            if next_disp.abs() > bound {
                continue;
            }
            let bit = 1_u32 << (next_disp + bound);
            for &v in successors {
                if mask & (1 << v) == 0 || visited[v] & bit != 0 {
                    continue;
                }
                visited[v] |= bit;
                if next_disp == 0 {
                    reached |= 1 << v;
                }
                queue.push_back((v, next_disp));
            }
        }
    }
    reached
}
