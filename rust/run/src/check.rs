use std::{collections::BTreeSet, fs, sync::LazyLock};

use tm::{Goal, Prog};

/**************************************/

const LIN: usize = 5_000_000;
const PROVER: usize = 100_000;
const BACKWARD: usize = 10_000;
const FAR: usize = 6;

/**************************************/

pub fn test_holdouts() {
    test_champs();

    test_decider("lin rec", |prog, _| {
        prog.term_or_rec_fresh(LIN).is_settled()
    });

    test_decider("prover", |prog, _| prog.prover_settled(PROVER));

    test_decider("backward", backward);

    test_decider("far", far);
}

/**************************************/

fn check_programs(
    context: &str,
    progs: &[&str],
    check: impl Fn(&str) -> bool,
) -> Vec<String> {
    let refuted = progs.iter().copied().filter(|&prog| check(prog));

    holdouts_match_errors(context, &[], &[], refuted)
}

fn test_decider(
    name: &str,
    check: impl Fn(&mut Prog<8, 8>, Goal) -> bool,
) {
    println!("{name}");

    let mut failures = vec![];

    for set in HOLDOUTS {
        let check =
            |prog: &str| check(&mut Prog::<8, 8>::from(prog), set.goal);

        let context = set.name;
        println!("{context}");

        failures.extend(check_programs(
            context,
            set.progs.as_slice(),
            check,
        ));
    }

    assert_no_holdout_failures(name, &failures);
}

fn backward(prog: &mut Prog<8, 8>, goal: Goal) -> bool {
    match goal {
        Goal::Halt => prog.bkw_cant_halt(BACKWARD).is_refuted(),
        Goal::Spinout => prog.bkw_cant_spinout(BACKWARD).is_refuted(),
        Goal::Blank => prog.bkw_cant_blank(BACKWARD).is_refuted(),
    }
}

fn far(prog: &mut Prog<8, 8>, goal: Goal) -> bool {
    match goal {
        Goal::Halt => prog.far_cant_halt(FAR),
        Goal::Spinout => prog.far_cant_spinout(FAR),
        Goal::Blank => prog.far_cant_blank(FAR),
    }
}

fn test_champs() {
    println!("champs");

    assert!(
        Prog::<3, 3>::from("1RB 0LB 2LA  1LA 0RC 0LB  2RC 2RB 0LC")
            .run_prover(1000)
            .is_mult()
    );

    assert!(
        Prog::<5, 2>::from(
            "1RB 1LC  1RD 0RA  0LC 1LE  1LA 0RE  0LA 1RB",
        )
        .run_prover(600_000)
        .is_spinout()
    );

    assert!(
        Prog::<5, 2>::from(
            "1RB 1LC  0LD 0LB  0RD 0LA  0LE 1LD  1RE 1RA",
        )
        .run_prover(800_000)
        .is_spinout()
    );

    assert!(
        Prog::<5, 2>::from(
            "1RB 1LC  1RC 1RB  1RD 0LE  1LA 1LD  ... 0LA",
        )
        .run_prover(700)
        .is_undefined()
    );

    let mut failures = vec![];

    for set in HOLDOUTS {
        if set.champs.is_empty() {
            continue;
        }

        failures.extend(check_programs(
            &format!("{} champs", set.name),
            set.champs,
            |prog| {
                Prog::<8, 8>::from(prog)
                    .term_or_rec_fresh(LIN)
                    .is_settled()
            },
        ));
    }

    assert_no_holdout_failures("champs lin rec", &failures);
}

/**************************************/

fn assert_no_holdout_failures(context: &str, failures: &[String]) {
    assert!(
        failures.is_empty(),
        "{context}: {} failure(s)\n\n{}",
        failures.len(),
        failures.join("\n\n"),
    );
}

pub fn holdouts_match_errors<T>(
    context: impl core::fmt::Display,
    champs: &[&str],
    holdouts: &[&str],
    result: impl IntoIterator<Item = T>,
) -> Vec<String>
where
    T: ToString,
{
    let context = context.to_string();
    let mut failures = vec![];

    let mut seen_champs = BTreeSet::new();
    let mut duplicate_champs = BTreeSet::new();

    for &champ in champs {
        if !seen_champs.insert(champ) {
            duplicate_champs.insert(champ);
        }
    }

    let mut seen_holdouts = BTreeSet::new();
    let mut duplicate_holdouts = BTreeSet::new();

    for &holdout in holdouts {
        if !seen_holdouts.insert(holdout) {
            duplicate_holdouts.insert(holdout);
        }
    }

    let intersection = seen_champs
        .intersection(&seen_holdouts)
        .copied()
        .collect::<Vec<_>>();

    if !duplicate_champs.is_empty()
        || !duplicate_holdouts.is_empty()
        || !intersection.is_empty()
    {
        let mut message = context.clone();
        use core::fmt::Write as _;

        if !duplicate_champs.is_empty() {
            write!(
                &mut message,
                "\nduplicate champs: {duplicate_champs:#?}"
            )
            .unwrap();
        }

        if !duplicate_holdouts.is_empty() {
            write!(
                &mut message,
                "\nduplicate holdouts: {duplicate_holdouts:#?}",
            )
            .unwrap();
        }

        if !intersection.is_empty() {
            write!(
                &mut message,
                "\nchamp/holdout intersection: {intersection:#?}",
            )
            .unwrap();
        }

        failures.push(message);
    }

    let expected_holdouts = holdouts
        .iter()
        .map(ToString::to_string)
        .collect::<BTreeSet<_>>();
    let expected_champs = champs
        .iter()
        .map(ToString::to_string)
        .collect::<BTreeSet<_>>();
    let expected = expected_holdouts
        .union(&expected_champs)
        .cloned()
        .collect::<BTreeSet<_>>();
    let result = result
        .into_iter()
        .map(|x| x.to_string())
        .collect::<BTreeSet<_>>();

    let missing_champs =
        expected_champs.difference(&result).collect::<Vec<_>>();

    if !missing_champs.is_empty() {
        let mut message = context.clone();
        use core::fmt::Write as _;

        write!(&mut message, "\nmissing champs: {missing_champs:#?}")
            .unwrap();

        failures.push(message);
    }

    if result != expected {
        let collected_not_expected =
            result.difference(&expected).collect::<Vec<_>>();
        let expected_not_collected =
            expected.difference(&result).collect::<Vec<_>>();

        let mut message = context;
        use core::fmt::Write as _;

        if !collected_not_expected.is_empty() {
            write!(
                &mut message,
                "\ncollected but not expected: {collected_not_expected:#?}",
            )
            .unwrap();
        }

        if !expected_not_collected.is_empty() {
            write!(
                &mut message,
                "\nexpected but not collected: {expected_not_collected:#?}",
            )
            .unwrap();
        }

        failures.push(message);
    }

    failures
}

pub fn assert_holdouts_match<T>(
    context: impl core::fmt::Display,
    champs: &[&str],
    holdouts: &[&str],
    result: impl IntoIterator<Item = T>,
) where
    T: ToString,
{
    assert_no_holdout_failures(
        "holdout match",
        &holdouts_match_errors(context, champs, holdouts, result),
    );
}

/**************************************/

fn load_holdouts(name: &str) -> Vec<&'static str> {
    let path = format!(
        "{}/../../test/data/holdouts/{name}.prog",
        env!("CARGO_MANIFEST_DIR"),
    );
    let contents = fs::read_to_string(&path).unwrap();
    let contents: &'static str = Box::leak(contents.into_boxed_str());

    contents.lines().filter(|line| !line.is_empty()).collect()
}

struct Holdout {
    name: &'static str,
    goal: Goal,
    champs: &'static [&'static str],
    progs: &'static LazyLock<Vec<&'static str>>,
}

macro_rules! holdouts {
    ($(
        ($champs:expr, $holdouts:ident, $combined:ident,
         $file:literal, $goal:ident)
    ),+ $(,)?) => {
        $(
            pub static $holdouts: LazyLock<Vec<&'static str>> =
                LazyLock::new(|| load_holdouts($file));

            pub static $combined: (&[&str], &LazyLock<Vec<&'static str>>) =
                ($champs, &$holdouts);
        )+

        static HOLDOUTS: &[Holdout] = &[
            $(Holdout {
                name: $file,
                goal: Goal::$goal,
                champs: $champs,
                progs: &$holdouts,
            }),+
        ];
    };
}

/**************************************/

const _8_0_ch: &[&str] = &[
    "1RB 0LA 1LA  2RC 1RC ...  2LC 1RA 0RC",
    "1RB 2RC 1LA  2LA 1RB ...  2RB 2RA 1LC",
    "1RB ... ... ...  0RC 2LB 3LB 1RB  1LA ... 2RB 3RC",
    "1RB ... ... ...  0RC 2RB 3LB 1LB  2LA 1RC ... 3RB",
    "1RB 1LA ... ...  1RC 3LB 1RB ...  2LA 2LC ... 0LC",
    "1RB 1RA ...  2RC ... ...  2LD 2RD ...  2RA 2RC 1LD",
    "1RB ... ... ...  2RC ... ... ...  3LC 1RD 0RC 2LC  ... ... 2RD 3RC",
];

holdouts! {
    (_8_0_ch, _8_0_ho, _8_0_, "8-0", Halt),
    (&[], _8_1_ho, _8_1_, "8-1", Spinout),
    (&[], _8_2_ho, _8_2_, "8-2", Blank),
    (&[], _5_2_0_ho, _5_2_0_, "5-2-0", Halt),
}
