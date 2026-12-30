#![allow(
    dead_code,
    unused_imports,
    unused_macro_rules,
    clippy::wildcard_imports
)]
#![expect(clippy::used_underscore_items)]
use rayon::prelude::*;

use tm::{Goal, Instr, Prog, Steps, instrs::Parse as _};

pub mod check;
pub mod harvesters;
pub mod tree;

use check::*;
use harvesters::{Collector, HoldoutVisited, MultiCollector, Visited};
use tree::{Harvester as _, PassConfig};

/**************************************/

const TREE_LIM: Steps = 1_000;

const LIN_MIN: Steps = 4_000;
const LIN_MOR: Steps = 10_000;
const LIN_MAX: Steps = 5_000_000;

const INF_MIN: Steps = 1_000;
const INF_MOR: Steps = 100_000;

/**************************************/

use Goal::*;

fn get_goal(goal: u8) -> Option<Goal> {
    match goal {
        0 => Some(Halt),
        1 => Some(Spinout),
        2 => Some(Blank),
        3 | 4 => None,
        _ => unreachable!(),
    }
}

/**************************************/

macro_rules! assert_visited {
    ( $( $key:tt => $case:tt ),* $(,)? ) => {{
        rayon::scope(|scope| {
            $( assert_visited!(@run scope, $key => $case); )*
        });
    }};

    (@run $scope:ident, $instrs:literal => [
        $total:expr,
        [ $( $instr:literal => $visited:expr ),* $(,)? ],
        $(,)?
    ]) => {{
        $scope.spawn(move |_| {
            let (total, by_instr) =
                Visited::<$instrs, $instrs>::run_instrs::<$instrs>(
                    TREE_LIM,
                    &Visited::new,
                );

            assert_visited!(
                @check
                $instrs.to_string(),
                total,
                by_instr,
                $total,
                [ $( $instr => $visited ),* ]
            );
        });
    }};

    (@run $scope:ident, ($states:literal, $colors:literal) => [
        $( $goal:literal => [
            $total:expr,
            [ $( $instr:literal => $visited:expr ),* $(,)? ],
            $(,)?
        ] ),* $(,)?
    ]) => {{
        $(
            $scope.spawn(move |_| {
                let (total, by_instr) =
                    Visited::<$states, $colors>::run_params(
                        get_goal($goal),
                        TREE_LIM,
                        &Visited::new,
                    );

                assert_visited!(
                    @check
                    format!("(({}, {}), {})", $states, $colors, $goal),
                    total,
                    by_instr,
                    $total,
                    [ $( $instr => $visited ),* ]
                );
            });
        )*
    }};

    (@check
        $label:expr,
        $total:expr,
        $by_instr:expr,
        $expected_total:expr,
        [ $( $instr:literal => $visited:expr ),* $(,)? ]
    ) => {{
        let expected = std::collections::HashMap::<Instr, u64>::from([
            $( (Instr::read($instr), $visited), )*
        ]);

        if $total != $expected_total || $by_instr != expected {
            let mut actual = $by_instr.into_iter().collect::<Vec<_>>();
            actual.sort_by_key(|(_, visited)| *visited);

            let actual = actual
                .into_iter()
                .map(|(instr, visited)| {
                    format!("    \"{}\" => {},", instr.show(), show_num(visited))
                })
                .collect::<Vec<_>>()
                .join("\n");

            panic!(
                "{} visited mismatch; actual:\n{},\n[\n{}\n]",
                $label,
                show_num($total),
                actual,
            );
        }
    }};
}

macro_rules! assert_holdouts {
    ( $( ($states:literal, $colors:literal) => [ $( $goal:literal => ( $pipeline:ident, $first:tt ) ),* $(,)? ] ),* $(,)? ) => {{
        rayon::scope(|s| { $( $( assert_holdouts!(@goal s, $states, $colors, $goal, $pipeline, $first); )* )* });
    }};

    ( $( $instrs:literal => [
        $( $goal:tt => $case:tt ),* $(,)?
    ] ),* $(,)? ) => {{
        rayon::scope(|s| {
            $(
                assert_holdouts!(
                    @instrs_run
                    s,
                    $instrs,
                    &|| MultiCollector::new(
                        |prog, config| {
                            prog.term_or_rec(LIN_MIN, config.to_mut()).is_settled()
                        },
                        [ $( |prog| match $goal {
                            0 => prog.bkw_cant_halt(BKW_8).is_refuted(),
                            1 => prog.bkw_cant_spinout(BKW_8).is_refuted(),
                            2 => prog.bkw_cant_blank(BKW_8).is_refuted(),
                            _ => unreachable!(),
                        } ),* ],
                        |prog, config| {
                            prog.term_or_rec(LIN_MOR, config.to_mut()).is_settled()
                                || prog.prover_settled(INF_MIN)
                        },
                        |prog, config| {
                            prog.term_or_rec(LIN_MAX, config.to_mut()).is_settled()
                                || prog.prover_settled(INF_MOR)
                        },
                    ),
                    [ $( $goal => $case ),* ]
                );
            )*
        });
    }};

    (@goal $scope:ident, $states:literal, $colors:literal, $goal:literal, $pipeline:ident, $holdouts:ident) => {{
        $scope.spawn(move |_| {
            let (champs, holdouts) = $holdouts;

            let (result, _) = Collector::<$states, $colors>::run_params(
                get_goal($goal),
                TREE_LIM,
                &|| Collector::new(|prog, config| {
                    prog.term_or_rec(LIN_MIN, config.to_mut()).is_settled()
                        || $pipeline(prog, config)
                }),
            );

            assert_holdouts_match(
                format!("(({}, {}), {})", $states, $colors, $goal),
                champs,
                holdouts,
                result,
            );
        });
    }};

    (@goal $scope:ident, $states:literal, $colors:literal, $goal:literal, $pipeline:ident, $leaves:literal) => {{
        $scope.spawn(move |_| {
            let (leaves, _) = HoldoutVisited::<$states, $colors>::run_params(
                get_goal($goal),
                TREE_LIM,
                &|| HoldoutVisited::new(|prog, config| {
                    prog.term_or_rec(LIN_MIN, config.to_mut()).is_settled()
                        || $pipeline(prog, config)
                }),
            );

            if leaves != $leaves {
                panic!(
                    "(({}, {}), {}) count mismatch:\n  old: {}\n  new: {}",
                    $states,
                    $colors,
                    $goal,
                    show_num($leaves),
                    show_num(leaves),
                );
            }
        });
    }};

    (@instrs_run
        $scope:ident,
        $instrs:literal,
        $harvester:expr,
        [ $( $goal:tt => $case:tt ),* $(,)? ]
    ) => {{
        $scope.spawn(move |_| {
            let (result, _) = MultiCollector::<
                $instrs,
                $instrs,
                { [$(stringify!($case)),*].len() },
            >::run_instrs::<$instrs>(TREE_LIM, $harvester);

            let mut results = result.into_iter();
            let mut failed = false;

            $(
                let result = results.next().expect("missing multi-collector result");
                failed |= std::panic::catch_unwind(
                    core::panic::AssertUnwindSafe(|| {
                        assert_holdouts!(@expected $instrs, $goal, result, $case);
                    }),
                )
                .is_err();
            )*

            assert!(
                results.next().is_none(),
                "extra multi-collector results for {}",
                $instrs,
            );
            assert!(!failed, "multi-collector holdout mismatch for {}", $instrs);
        });
    }};

    (@expected $instrs:literal, $goal:tt, $result:ident, $leaves:literal) => {{
        if $result.len() != $leaves {
            panic!(
                "{}:{} count mismatch:\n  old: {}\n  new: {}{}",
                $instrs,
                $goal,
                show_num($leaves),
                show_num($result.len() as u64),
                if $result.len() < 50 {
                    format!(", {result:?}", result = $result)
                } else {
                    String::new()
                },
            );
        }
    }};

    (@expected $instrs:literal, $goal:tt, $result:ident, $holdouts:ident) => {{
        let (champs, holdouts) = $holdouts;
        assert_holdouts_match(
            format!("{}:{}", $instrs, $goal),
            champs,
            holdouts,
            $result,
        );
    }};
}

#[expect(clippy::string_slice, clippy::sliced_string_as_bytes)]
fn show_num(n: u64) -> String {
    let s = n.to_string();
    let first = s.len() % 3;
    let mut out = String::new();

    if first != 0 {
        out.push_str(&s[..first]);
    }

    for chunk in s[first..].as_bytes().chunks(3) {
        if !out.is_empty() {
            out.push('_');
        }

        out.push_str(core::str::from_utf8(chunk).unwrap());
    }

    out
}

/**************************************/

fn _5_2_0(prog: &Prog<5, 2>, config: &mut PassConfig<'_>) -> bool {
    prog.bkw_cant_halt(256).is_refuted()
        || prog.term_or_rec(LIN_MOR, config.to_mut()).is_settled()
        || prog.prover_settled(INF_MIN)
        || prog.term_or_rec(LIN_MAX, config.to_mut()).is_settled()
        || prog.prover_settled(INF_MOR)
}

fn test_deciders() {
    println!("deciders");

    assert_holdouts![
        (5, 2) => [
            0 => (_5_2_0, _5_2_0_),
        ],
    ];
}

/**************************************/

const BKW_8: usize = 1000;

fn test_pipeline_8() {
    println!("pipeline 8 instrs");

    assert_holdouts![
        8 => [
            0 => _8_0_,
            1 => _8_1_,
            2 => _8_2_,
        ],
    ];
}

/**************************************/

fn test_enum() {
    println!("enum");

    assert_visited![
        8 => [
            4_169_210_583,
            [
                "0LB" => 51_318_890,
                "0LA" => 58_330_838,
                "1LB" => 80_068_614,
                "1LA" => 110_003_966,
                "0RC" => 238_384_367,
                "0LC" => 250_885_144,
                "2LB" => 266_519_617,
                "1RC" => 273_870_293,
                "1LC" => 372_854_734,
                "2LA" => 406_088_791,
                "2RC" => 874_688_702,
                "2LC" => 1_186_196_627,
            ],
        ],
        (5, 2) => [
            0 => [
                72_682_617,
                [
                    "0LB" => 1_403_878,
                    "0LA" => 1_816_063,
                    "1LB" => 3_266_544,
                    "1LA" => 6_210_836,
                    "0LC" => 7_881_650,
                    "0RC" => 12_241_935,
                    "1RC" => 18_740_751,
                    "1LC" => 21_120_960,
                ],
            ],
            1 => [
                76_850_004,
                [
                    "0LA" => 1_518_825,
                    "0LB" => 2_567_341,
                    "1LB" => 6_920_112,
                    "1LA" => 7_471_925,
                    "0LC" => 7_660_698,
                    "0RC" => 14_699_898,
                    "1RC" => 16_573_717,
                    "1LC" => 19_437_488,
                ],
            ],
            2 => [
                278_919_313,
                [
                    "0LB" => 3_862_793,
                    "0LA" => 5_725_469,
                    "1LB" => 10_830_223,
                    "0LC" => 24_224_698,
                    "1LA" => 25_095_096,
                    "0RC" => 47_677_407,
                    "1RC" => 77_326_221,
                    "1LC" => 84_177_406,
                ],
            ],
        ],
        (3, 3) => [
            1 => [
                25_336_545,
                [
                    "0LA" => 364_721,
                    "0LC" => 825_236,
                    "1RC" => 902_115,
                    "0RC" => 1_238_853,
                    "0LB" => 1_650_859,
                    "1LC" => 1_701_974,
                    "2RC" => 1_825_941,
                    "1LA" => 2_043_827,
                    "2LC" => 2_178_756,
                    "2LA" => 3_044_833,
                    "1LB" => 4_731_957,
                    "2LB" => 4_827_473,
                ],
            ],
            2 => [
                65_136_476,
                [
                    "0LB" => 1_538_865,
                    "0LA" => 1_744_166,
                    "0RC" => 2_217_355,
                    "0LC" => 3_055_943,
                    "1LB" => 3_914_573,
                    "2LB" => 3_952_972,
                    "1RC" => 4_670_430,
                    "1LA" => 7_334_951,
                    "2RC" => 8_040_279,
                    "1LC" => 8_397_997,
                    "2LC" => 9_652_558,
                    "2LA" => 10_616_387,
                ],
            ],
        ],
        (2, 5) => [
            0 => [
                60_133_960,
                [
                    "0LA" => 1_399_304,
                    "0LB" => 1_549_988,
                    "1LB" => 3_435_111,
                    "1LA" => 3_737_843,
                    "2LB" => 14_555_192,
                    "2LA" => 35_456_522,
                ],
            ],
            1 => [
                128_015_640,
                [
                    "0LB" => 9_588_728,
                    "1LB" => 23_668_611,
                    "2LB" => 94_758_301,
                ],
            ],
            2 => [
                209_089_479,
                [
                    "0LA" => 4_519_858,
                    "0LB" => 4_768_008,
                    "1LB" => 10_621_903,
                    "1LA" => 11_365_109,
                    "2LB" => 44_769_628,
                    "2LA" => 133_044_973,
                ],
            ],
        ],
    ];
}

fn test_enum_slow() {
    println!("enum slow");

    assert_visited![
        9 => [
            252_830_536_471,
            [
                "0LB" => 2_689_123_397,
                "0LA" => 3_034_979_171,
                "1LB" => 4_091_719_031,
                "1LA" => 5_617_876_346,
                "0RC" => 14_083_518_366,
                "0LC" => 14_491_563_127,
                "2LB" => 15_009_475_205,
                "1RC" => 15_967_873_960,
                "1LC" => 21_095_128_342,
                "2LA" => 22_838_768_925,
                "2RC" => 58_758_913_720,
                "2LC" => 75_151_596_881,
            ],
        ],
        (6, 2) => [
            0 => [
                20_368_334_456,
                [
                    "0LB" => 301_977_125,
                    "0LA" => 395_597_841,
                    "1LB" => 708_163_717,
                    "1LA" => 1_308_680_767,
                    "0LC" => 2_250_633_189,
                    "0RC" => 3_861_947_689,
                    "1RC" => 5_565_711_245,
                    "1LC" => 5_975_622_883,
                ],
            ],
        ],
        (2, 6) => [
            0 => [
                20_492_730_529,
                [
                    "0LB" => 389_287_365,
                    "0LA" => 401_591_270,
                    "1LB" => 843_724_948,
                    "1LA" => 974_371_554,
                    "2LB" => 4_944_337_133,
                    "2LA" => 12_939_418_259,
                ],
            ],
        ],
    ];
}

/**************************************/

const FAST: &[fn()] = &[test_deciders, test_enum];

const SLOW: &[fn()] = &[test_enum_slow, test_pipeline_8];

fn main() {
    FAST.par_iter().for_each(|f| f());

    if !std::env::args().any(|x| x == "--all") {
        return;
    }

    test_holdouts();

    SLOW.par_iter().for_each(|f| f());
}
