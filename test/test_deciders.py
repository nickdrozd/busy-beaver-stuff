from typing import TYPE_CHECKING
from unittest import TestCase

import tm.rust_stuff as rust
from test.instr_9 import HOLDOUTS_9
from test.prog_data import *

if TYPE_CHECKING:
    from collections.abc import Callable
    from typing import Any

########################################

BKW_LIMIT = 10_000
FAR_LIMIT = 6

TRUE_POSITIVES: dict[Goal, set[str]] = {
    'halt': NONHALTERS,
    'blank': NONBLANKERS,
    'spinout': NONSPINNERS,
    'twostep': NONTWOSTEPPERS,
    'zloop': NONZLOOPERS,
}

TRUE_NEGATIVES: dict[Goal, set[str]] = {
    'halt': HALTERS,
    'blank': BLANKERS,
    'spinout': SPINNERS,
    'twostep': TWOSTEPPERS,
    'zloop': ZLOOPERS,
}

HOLDOUTS: dict[Goal, set[str]] = {
    'halt': HALT_HOLDOUTS,
    'blank': BLANK_HOLDOUTS,
    'spinout': SPINOUT_HOLDOUTS,
}

########################################

class DeciderTest(TestCase):
    name: Decider

    limit: int

    goals: tuple[Goal, ...] = 'halt', 'blank', 'spinout'

    def setUp(self):
        if self.__class__ is DeciderTest:
            self.skipTest(0)

    @property
    def false_negatives(self) -> dict[Goal, set[str]]:
        return FALSE_NEGATIVES[self.name]

    def get_decider(self, goal: Goal) -> Callable[[str, int], Any]:  # type: ignore[explicit-any]
        return getattr(rust, f'{self.name}_cant_{goal}')             # type: ignore[no-any-return]

    def refutes(self, goal: Goal, prog: str) -> bool:
        return self.get_decider(goal)(prog, self.limit)              # type: ignore[no-any-return]

    def test_true_positives(self):
        for goal in self.goals:
            print(goal)

            for prog in TRUE_POSITIVES[goal] - self.false_negatives[goal]:
                self.assertTrue(
                    self.refutes(goal, prog),
                    f'{goal} false negative: "{prog}"')

    def test_true_negatives(self):
        for goal in self.goals:
            print(goal)

            for prog in TRUE_NEGATIVES[goal]:
                self.assertFalse(
                    self.refutes(goal, prog),
                    f'{goal} false positive: "{prog}"')

    def test_false_negatives(self):
        self.assert_unsolved(self.false_negatives)

    def test_holdouts(self):
        self.assert_unsolved(HOLDOUTS)

    def assert_unsolved(self, cases: dict[Goal, set[str]]):
        for goal in self.goals:
            if not (progs := cases.get(goal)):
                continue

            print(goal)

            solved = set()

            for prog in progs:
                if self.refutes(goal, prog):
                    solved.add(prog)

            with self.subTest(goal = goal):
                if solved:
                    self.fail('\n' + '\n'.join(sorted(solved)))

########################################

class Bkw(DeciderTest):
    name = 'bkw'
    limit = BKW_LIMIT
    goals = *DeciderTest.goals, 'twostep', 'zloop'

    def refutes(self, goal: Goal, prog: str) -> bool:
        return self.get_decider(goal)(prog, self.limit).is_refuted()  # type: ignore[no-any-return]

    def test_steps(self):
        changed = False

        for goal, data in BACKWARD_STEPS.items():
            print(goal)

            bkw = self.get_decider(goal)

            for prog, steps in data.items():
                if (result := bkw(prog, self.limit).step) != steps:
                    print(f'"{prog}" {result}')
                    changed = True

        self.assertFalse(changed)

    def test_9_instr(self):
        self.assert_unsolved(HOLDOUTS_9)

########################################

class Far(DeciderTest):
    name = 'far'
    limit = FAR_LIMIT

    def test_9_instr(self):
        self.assert_unsolved(HOLDOUTS_9)
