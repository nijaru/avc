"""Observable contracts for the noncanonical correlated-component candidate."""

import itertools
import unittest

from component_merge_reference import merge, rebase
from component_move_reference import checked_move_merge
from conflict_components_reference import (
    Component,
    Edit,
    Fragment,
    Known,
    MergeTooComplex,
    Obstructed,
    Refused,
    State,
    Unresolved,
    alternatives_sorted,
    construct_bindings,
    directory,
    guarded_edits,
    project,
    resolve,
)
from move_test_support import MoveFixture
from operation_reference import Evaluation
from protected_inputs import ProtectedInputs
from source_query_reference import SourceQueries
from source_query_reference import Unresolved as OldUnresolved


def source(**files):
    return State(directory((name.encode(), value) for name, value in files.items()))


def fragment(values, components=()):
    return Fragment(tuple(sorted(values.items())), components)


def component(base, left, right):
    return Component(
        tuple(path for path, _ in base.skeleton), base, alternatives_sorted(left, right)
    )


def choice(name=b"choice", old=b"old", a=b"left", b=b"right"):
    path = (name,)
    return component(*(fragment({path: v}) for v in (old, a, b)))


def concrete_states(state):
    # Independent semantic oracle, deliberately only used on small fixtures.
    if not state.components:
        yield state
    else:
        for patches in itertools.product(*(c.alternatives for c in state.components)):
            yield from concrete_states(
                project(state, tuple(zip(state.components, patches)))
            )


class ComponentContracts(unittest.TestCase):
    def renamed(self):
        base = source(
            lib=directory(),
            pkg=directory(),
            src=directory({b"p": b"parser"}),
            README=b"old",
            docs=b"old",
        )
        left = source(
            lib=directory({b"p": b"parser"}),
            pkg=directory(),
            src=directory(),
            README=b"left",
            docs=b"old",
        )
        right = source(
            lib=directory(),
            pkg=directory({b"p": b"parser"}),
            src=directory(),
            README=b"old",
            docs=b"right",
        )
        result = merge(
            base,
            left,
            right,
            couplings=(((b"src", b"p"), (b"lib", b"p"), (b"pkg", b"p")),),
        )
        return base, left, right, result

    def test_correlated_destinations_do_not_invent_both_or_neither(self):
        _, _, _, state = self.renamed()
        self.assertEqual(state.read((b"README",)), Known(b"left"))
        self.assertEqual(state.read((b"docs",)), Known(b"right"))
        self.assertEqual(len(state.components), 1)
        c = state.components[0]
        self.assertEqual(c.support, ((b"lib", b"p"), (b"pkg", b"p")))
        self.assertEqual(state.read((b"src", b"p")), Known(None))
        actual = {
            (
                world.read((b"lib", b"p")).value is not None,
                world.read((b"pkg", b"p")).value is not None,
            )
            for world in concrete_states(state)
        }
        self.assertEqual(actual, {(True, False), (False, True)})

    def test_later_independent_contribution_and_rebase_do_not_wrap_root(self):
        _, _, _, original = self.renamed()
        left = guarded_edits(original, (Edit((b"README",), b"left", b"next"),))
        right = guarded_edits(original, (Edit((b"docs",), b"right", b"next-docs"),))
        result = merge(original, left, right)
        self.assertEqual(result.read((b"README",)), Known(b"next"))
        self.assertEqual(result.read((b"docs",)), Known(b"next-docs"))
        self.assertEqual(result.components, original.components)
        self.assertEqual(rebase(original, left, right), result)
        self.assertEqual(merge(original, right, left), result)
        self.assertEqual(original.read((b"README",)), Known(b"left"))

    def test_later_contribution_based_on_original_clean_source_keeps_both_independent_edits(
        self,
    ):
        base, _, _, conflicted = self.renamed()
        incoming = guarded_edits(base, (Edit((b"notes",), None, b"new notes"),))
        result = merge(base, conflicted, incoming)
        self.assertEqual(result.components, conflicted.components)
        self.assertEqual(result.read((b"README",)), Known(b"left"))
        self.assertEqual(result.read((b"docs",)), Known(b"right"))
        self.assertEqual(result.read((b"notes",)), Known(b"new notes"))
        for world in concrete_states(result):
            self.assertEqual(world.read((b"notes",)), Known(b"new notes"))

    def test_clean_contribution_is_lifted_inside_an_existing_coarse_component(self):
        root = (b"p",)
        old = directory({b"agreed": b"old", b"choice": b"base"})
        left = directory({b"agreed": b"old", b"choice": b"left"})
        right = directory({b"agreed": b"old", b"choice": b"right"})
        c = component(*(fragment({root: v}) for v in (old, left, right)))
        base = source(p=old)
        conflicted = State(directory(), (c,))
        incoming = source(p=directory({b"agreed": b"new", b"choice": b"base"}))
        result = merge(base, conflicted, incoming)
        self.assertEqual(result.read((b"p", b"agreed")), Known(b"new"))
        self.assertEqual(result.read((b"p", b"choice")), Unresolved())
        self.assertEqual(result.components[0].support, c.support)
        self.assertEqual(result.components[0].base, c.base)
        self.assertEqual(rebase(base, incoming, conflicted), result)
        # An edit of the uncertain binding is not universally liftable.
        contested = source(p=directory({b"agreed": b"old", b"choice": b"new"}))
        nested = merge(base, conflicted, contested)
        self.assertTrue(
            any(c in v.components for v in nested.components[0].alternatives)
        )

    def test_symbolic_contributions_combine_inside_the_same_existing_component(self):
        root = (b"p",)
        values = [
            directory({b"x": b"old", b"y": b"old", b"which": which})
            for which in (b"base", b"left", b"right")
        ]
        c = component(*(fragment({root: value}) for value in values))
        base = State(directory(), (c,))
        left = guarded_edits(base, (Edit((b"p", b"x"), b"old", b"new-x"),))
        right = guarded_edits(base, (Edit((b"p", b"y"), b"old", b"new-y"),))
        result = merge(base, left, right)
        self.assertEqual(result.read((b"p", b"x")), Known(b"new-x"))
        self.assertEqual(result.read((b"p", b"y")), Known(b"new-y"))
        self.assertEqual(result.read((b"p", b"which")), Unresolved())
        self.assertEqual(result.components[0].base, c.base)
        resolved = resolve(base, c, c.alternatives[0])
        rebased = rebase(base, resolved, right)
        self.assertFalse(rebased.components)
        self.assertEqual(rebased.read((b"p", b"y")), Known(b"new-y"))
        self.assertEqual(
            rebased.read((b"p", b"which")), resolved.read((b"p", b"which"))
        )

    def test_already_applied_edits_coalesce_before_lifting_remaining_contribution(self):
        root = (b"p",)
        old = directory({b"x": b"old", b"y": b"old", b"which": b"base"})
        values = [
            directory({b"x": b"new", b"y": b"old", b"which": which})
            for which in (b"left", b"right")
        ]
        c = component(
            fragment({root: old}), *(fragment({root: value}) for value in values)
        )
        receiving = State(directory(), (c,))
        incoming = source(p=directory({b"x": b"new", b"y": b"new", b"which": b"base"}))
        result = merge(source(p=old), receiving, incoming)
        self.assertEqual(result.read((b"p", b"x")), Known(b"new"))
        self.assertEqual(result.read((b"p", b"y")), Known(b"new"))
        self.assertEqual(
            {w.read((b"p", b"which")).value for w in concrete_states(result)},
            {b"left", b"right"},
        )

    def test_partial_construction_sorts_projected_nested_components(self):
        support = tuple((p,) for p in (b"a", b"b", b"y", b"z"))

        def paired(paths):
            return component(
                *(fragment({p: value for p in paths}) for value in (b"old", b"0", b"1"))
            )

        az, by = paired(((b"a",), (b"z",))), paired(((b"b",), (b"y",)))
        nested = fragment({p: None for p in support}, (az, by))
        fixed = fragment({p: b"fixed" for p in support})
        outer = component(fixed, nested, fixed)
        state = State(directory(), (outer,))
        constructed = construct_bindings(state, outer, (((b"a",), b"constructed"),))
        outcomes = {
            tuple(w.read(p).value for p in support)
            for w in concrete_states(constructed)
        }
        self.assertEqual(
            outcomes,
            {
                (b"constructed", by_value, by_value, az_value)
                for by_value in (b"0", b"1")
                for az_value in (b"0", b"1")
            }
            | {(b"constructed", b"fixed", b"fixed", b"fixed")},
        )

    def test_guarded_descendant_edits_update_every_live_alternative_only(self):
        root = (b"parser",)
        values = [
            directory({b"common": common, b"which": which})
            for common, which in (
                (b"historical", b"old"),
                (b"same", b"left"),
                (b"same", b"right"),
            )
        ]
        c = component(*(fragment({root: v}) for v in values))
        state = State(directory({b"outside": b"untouched"}), (c,))
        self.assertEqual(state.read((b"parser", b"common")), Known(b"same"))
        updated = guarded_edits(
            state, (Edit((b"parser", b"common"), b"same", b"edited"),)
        )
        self.assertEqual(updated.components[0].base, c.base)
        self.assertEqual(updated.read((b"parser", b"common")), Known(b"edited"))
        self.assertEqual(updated.read((b"parser", b"which")), Unresolved())
        self.assertEqual(state.read((b"parser", b"common")), Known(b"same"))
        for world in concrete_states(updated):
            self.assertEqual(world.read((b"parser", b"common")), Known(b"edited"))
        with self.assertRaisesRegex(Refused, "stale"):
            resolve(updated, c, c.alternatives[0])

    def test_agreed_absence_does_not_supply_missing_parent_structure(self):
        root = (b"p",)
        c = component(*(fragment({root: v}) for v in (b"history", None, directory())))
        state = State(directory(), (c,))
        self.assertEqual(state.read((b"p", b"new")), Known(None))
        with self.assertRaisesRegex(Refused, "parent"):
            guarded_edits(state, (Edit((b"p", b"new"), None, b"unsafe"),))
        c = component(*(fragment({root: v}) for v in (None, b"file", directory())))
        state = State(directory(), (c,))
        self.assertEqual(state.read((b"p", b"new")), Unresolved())
        with self.assertRaisesRegex(Refused, "expected binding"):
            guarded_edits(state, (Edit((b"p", b"new"), None, b"unsafe"),))
        for original in (source(p=b"file"), source()):
            with self.assertRaises(Refused):
                guarded_edits(original, (Edit((b"p", b"new"), None, b"unsafe"),))
        self.assertEqual(
            source(p=b"file").read((b"p", b"new")), Obstructed(b"file", (b"new",))
        )

    def test_atomic_batch_refuses_uncertain_binding_without_losing_other_work(self):
        _, _, _, state = self.renamed()
        with self.assertRaisesRegex(Refused, "expected binding"):
            guarded_edits(
                state,
                (
                    Edit((b"README",), b"left", b"new"),
                    Edit((b"lib", b"p"), b"parser", b"unsafe"),
                ),
            )
        self.assertEqual(state.read((b"README",)), Known(b"left"))
        with self.assertRaisesRegex(Refused, "overlapping"):
            guarded_edits(
                state,
                (
                    Edit((b"lib",), directory(), b"x"),
                    Edit((b"lib", b"p"), b"parser", b"y"),
                ),
            )

    def test_whole_resolution_and_scratch_are_not_partial_resolution(self):
        _, _, _, state = self.renamed()
        c = state.components[0]
        partial = fragment(dict(c.alternatives[0].skeleton[:1]))
        with self.assertRaisesRegex(Refused, "whole component"):
            resolve(state, c, partial)
        scratch = project(state, ((c, c.alternatives[0]),))
        self.assertFalse(scratch.components)
        self.assertEqual(len(state.components), 1)
        self.assertEqual(resolve(state, c, c.alternatives[0]), scratch)
        self.assertEqual(scratch.read((b"README",)), Known(b"left"))
        self.assertEqual(scratch.read((b"docs",)), Known(b"right"))
        with self.assertRaisesRegex(Refused, "live alternative"):
            project(state, ((c, c.base),))
        with self.assertRaisesRegex(Refused, "every component"):
            project(state, ())

    def test_partial_construction_retains_residual_correlation_not_branch_filtering(
        self,
    ):
        support = ((b"a",), (b"b",), (b"c",))
        c = component(
            *(
                fragment(dict(zip(support, values)))
                for values in ((b"old",) * 3, (b"0",) * 3, (b"1",) * 3)
            )
        )
        state = State(directory(), (c,))
        updated = construct_bindings(state, c, (((b"a",), b"0"),))
        outcomes = {
            tuple(w.read(p).value for p in support) for w in concrete_states(updated)
        }
        self.assertEqual(outcomes, {(b"0", b"0", b"0"), (b"0", b"1", b"1")})
        self.assertEqual(updated.components[0].support, ((b"b",), (b"c",)))
        self.assertEqual(state.read((b"a",)), Unresolved())
        with self.assertRaisesRegex(Refused, "whole component support"):
            construct_bindings(state, c, (((b"a", b"child"), b"unsafe"),))

    def test_structural_parent_dependency_grows_only_to_obstructing_binding(self):
        base = source(src=b"parser", lib=b"blocker", pkg=directory(), README=b"old")
        left = source(lib=directory({b"p": b"parser"}), pkg=directory(), README=b"left")
        right = source(
            src=b"parser",
            lib=b"blocker",
            pkg=directory({b"p": b"other"}),
            README=b"old",
        )
        result = merge(
            base, left, right, couplings=(((b"src",), (b"lib", b"p"), (b"pkg", b"p")),)
        )
        self.assertEqual(
            result.components[0].support, ((b"lib",), (b"pkg", b"p"), (b"src",))
        )
        self.assertEqual(result.read((b"README",)), Known(b"left"))
        worlds = list(concrete_states(result))
        self.assertEqual(len(worlds), 2)
        self.assertTrue(any(w.read((b"lib",)) == Known(b"blocker") for w in worlds))
        self.assertFalse(any(() in c.support for c in result.components))

    def test_interacting_components_nest_without_losing_existing_correlations(self):
        p, q = choice(b"p"), choice(b"q")
        base = State(directory({b"outside": b"old"}), (p, q))
        left = resolve(base, p, p.alternatives[0])
        left = guarded_edits(left, (Edit((b"outside",), b"old", b"left"),))
        right = source(p=b"new-p", q=b"new-q", outside=b"old")
        result = merge(base, left, right, couplings=(((b"p",), (b"q",)),))
        self.assertEqual(len(result.components), 1)
        self.assertTrue(
            any(q in v.components for v in result.components[0].alternatives)
        )
        outcomes = {
            (w.read((b"p",)).value, w.read((b"q",)).value)
            for w in concrete_states(result)
        }
        chosen_p = dict(p.alternatives[0].skeleton)[(b"p",)]
        self.assertEqual(
            outcomes, {(chosen_p, b"left"), (chosen_p, b"right"), (b"new-p", b"new-q")}
        )
        self.assertNotIn((b"new-p", b"left"), outcomes)
        self.assertEqual(result.read((b"outside",)), Known(b"left"))
        # Guarded lifting traverses nested live choices, not historical bases.
        with self.assertRaisesRegex(Refused, "expected binding"):
            guarded_edits(result, (Edit((b"q",), b"left", b"invented"),))

    def test_rebase_of_conflicted_base_preserves_explicit_resolution(self):
        c = choice()
        base = State(directory({b"k": b"old", b"m": b"old"}), (c,))
        child = guarded_edits(base, (Edit((b"k",), b"old", b"child"),))
        new_parent = resolve(base, c, c.alternatives[0])
        new_parent = guarded_edits(new_parent, (Edit((b"m",), b"old", b"parent"),))
        result = rebase(base, new_parent, child)
        self.assertFalse(result.components)
        self.assertEqual(result.read((b"k",)), Known(b"child"))
        self.assertEqual(result.read((b"m",)), Known(b"parent"))
        other_resolution = resolve(base, c, c.alternatives[1])
        conflicted = merge(base, new_parent, other_resolution)
        self.assertEqual(len(conflicted.components), 1)
        self.assertEqual(conflicted.components[0].base.components, (c,))
        self.assertEqual(conflicted.read((b"choice",)), Unresolved())

    def test_independent_components_stay_linear_even_when_later_joined(self):
        components = tuple(choice(f"p{i:02}".encode()) for i in range(20))
        base = State(directory({b"x": b"old", b"y": b"old"}), components)
        left = guarded_edits(base, (Edit((b"x",), b"old", b"left"),))
        right = guarded_edits(base, (Edit((b"y",), b"old", b"right"),))
        result = merge(base, left, right)
        self.assertEqual(result.components, components)
        self.assertEqual(sum(len(c.alternatives) for c in result.components), 40)
        left = resolve(left, components[0], components[0].alternatives[0])
        changed = source(**{f"p{i:02}": b"new" for i in range(20)}, x=b"old", y=b"old")
        joined = merge(
            base,
            left,
            changed,
            couplings=(tuple((f"p{i:02}".encode(),) for i in range(20)),),
        )
        self.assertEqual(len(joined.components), 1)
        self.assertEqual(len(joined.components[0].alternatives), 2)
        self.assertTrue(
            any(len(v.components) == 19 for v in joined.components[0].alternatives)
        )
        self.assertEqual(len(joined.components[0].base.components), 20)

    def test_shared_live_fragments_support_bounded_reads_and_guarded_updates(self):
        root = (b"p",)
        initial = component(
            *(
                fragment({root: directory({b"common": b"old", b"which": which})})
                for which in (b"base", b"left", b"right")
            )
        )
        previous = fragment({root: None}, (initial,))
        leaf = fragment({root: directory({b"common": b"old", b"which": b"new"})})
        for _ in range(15):
            a = component(fragment({root: b"history-a"}), previous, leaf)
            b = component(fragment({root: b"history-b"}), previous, leaf)
            outer = component(
                fragment({root: None}),
                fragment({root: None}, (a,)),
                fragment({root: None}, (b,)),
            )
            previous = fragment({root: None}, (outer,))
        state = State(directory(), previous.components)
        self.assertEqual(state.read((b"p", b"common")), Known(b"old"))
        updated = guarded_edits(state, (Edit((b"p", b"common"), b"old", b"new"),))
        self.assertEqual(updated.read((b"p", b"common")), Known(b"new"))
        self.assertEqual(updated.read((b"p", b"which")), Unresolved())
        self.assertEqual(state.read((b"p", b"common")), Known(b"old"))

    def test_shape_sensitive_nesting_is_bounded_without_fabricating_a_result(self):
        c = choice()
        state = State(directory(), (c,))
        for _ in range(63):
            empty = fragment({(b"choice",): None})
            old = fragment({(b"choice",): None}, (c,))
            c = component(empty, old, fragment({(b"choice",): b"next"}))
            state = State(directory(), (c,))
        with self.assertRaisesRegex(MergeTooComplex, "nesting"):
            old = fragment({(b"choice",): None}, (c,))
            State(
                directory(), (component(empty, old, fragment({(b"choice",): b"last"})),)
            )
        self.assertEqual(state.read((b"choice",)), Unresolved())

    def test_same_concrete_outcomes_do_not_erase_expression_grouping(self):
        p = (b"p",)
        a, b, c = (fragment({p: value}) for value in (b"a", b"b", b"c"))
        ab = component(a, a, b)
        bc = component(a, b, c)
        left = component(a, fragment({p: None}, (ab,)), c)
        right = component(a, a, fragment({p: None}, (bc,)))
        x, y = State(directory(), (left,)), State(directory(), (right,))
        self.assertNotEqual(x, y)
        self.assertEqual(
            {w.read(p).value for w in concrete_states(x)}, {b"a", b"b", b"c"}
        )
        self.assertEqual(
            {w.read(p).value for w in concrete_states(y)}, {b"a", b"b", b"c"}
        )

    def test_source_immutability_and_path_limits_are_checked_at_construction(self):
        c = choice()
        for skeleton, components in (
            (directory(), [c]),
            (type(directory())([]), ()),
            (directory(), (Component(c.support, c.base, list(c.alternatives)),)),
        ):
            with (
                self.subTest(skeleton=skeleton, components=components),
                self.assertRaisesRegex(Refused, "immutable"),
            ):
                State(skeleton, components)
        deep = b"file"
        for _ in range(257):
            deep = directory({b"p": deep})
        with self.assertRaisesRegex(Refused, "path constraints"):
            State(deep)

    def test_plain_three_way_equality_and_directory_type_contracts(self):
        values = (None, b"a", b"b", directory(), directory({b"child": b"a"}))
        for b, l, r in itertools.product(values, repeat=3):
            states = [source(**({} if v is None else {"p": v})) for v in (b, l, r)]
            result = merge(*states)
            if l == r or r == b or l == b:
                expected = l if l == r or r == b else r
                self.assertEqual(result.read((b"p",)), Known(expected))
            else:
                outcomes = {w.read((b"p",)).value for w in concrete_states(result)}
                if all(isinstance(v, type(directory())) for v in (l, r)) and (
                    b is None or isinstance(b, type(directory()))
                ):
                    self.assertTrue(
                        all(isinstance(v, type(directory())) for v in outcomes)
                    )
                else:
                    self.assertEqual(outcomes, {l, r})
            self.assertEqual(merge(states[0], states[2], states[1]), result)

    def test_component_validation_rejects_hidden_ownership_and_incomplete_vectors(self):
        c = choice()
        with self.assertRaisesRegex(Refused, "also owned"):
            State(directory({b"choice": b"hidden"}), (c,))
        with self.assertRaisesRegex(Refused, "overlap"):
            State(directory(), (c, c))
        invalid = Component(
            c.support, c.base, alternatives_sorted(Fragment(()), c.alternatives[0])
        )
        with self.assertRaisesRegex(Refused, "incomplete"):
            State(directory(), (invalid,))
        root = component(
            *(fragment({(): v}) for v in (directory(), None, directory({b"p": b"a"})))
        )
        with self.assertRaisesRegex(Refused, "present directories"):
            State(None, (root,))
        deep = component(
            *(fragment({(b"missing", b"p"): v}) for v in (None, b"a", b"b"))
        )
        with self.assertRaisesRegex(Refused, "directory parent"):
            State(directory(), (deep,))


class CheckedMoveContracts(MoveFixture, unittest.TestCase):
    def test_checked_divergent_moves_merge_unrelated_edits_unlike_original_lca_model(
        self,
    ):
        file, readme, docs = (
            self.file(data) for data in (b"parser", b"old readme", b"old docs")
        )
        left_readme, right_docs = self.file(b"left readme"), self.file(b"right docs")
        common = {b"lib": {}, b"pkg": {}, b"src": {}, b"README": readme, b"docs": docs}
        base = self.state({**common, b"src": {b"p": file}})
        left = self.state({**common, b"lib": {b"p": file}, b"README": left_readme})
        right = self.state({**common, b"pkg": {b"p": file}, b"docs": right_docs})
        le = self.evidence(
            base,
            left,
            (b"src", b"p"),
            (b"lib", b"p"),
            file,
            edits=(((b"README",), readme, left_readme),),
        )
        re = self.evidence(
            base,
            right,
            (b"src", b"p"),
            (b"pkg", b"p"),
            file,
            edits=(((b"docs",), docs, right_docs),),
        )
        inputs = self.protect(base, left, right, le, re)
        candidate = checked_move_merge(base, left, right, (le, re), inputs)
        self.assertEqual(candidate.read((b"README",)), Known(left_readme))
        self.assertEqual(candidate.read((b"docs",)), Known(right_docs))
        self.assertEqual(
            candidate.components[0].support, ((b"lib", b"p"), (b"pkg", b"p"))
        )
        old = Evaluation(inputs)
        old_tree = old.merge_sources((base, left, right), (le, re), (1, 0))
        old_state = old.complete(old_tree)
        old_query = SourceQueries(
            old_state, ProtectedInputs(old.builder.store, {old_state}, {old_state})
        )
        self.assertEqual(old_query.read((b"README",)), OldUnresolved())
        self.assertEqual(old_query.read((b"docs",)), OldUnresolved())
        with self.assertRaises(Refused):
            checked_move_merge(base, left, left, (re, None), inputs)
        self.assertEqual(
            checked_move_merge(base, right, left, (re, le), inputs), candidate
        )

    def test_sparse_scope_avoids_lca_induced_crossing_and_keeps_safe_mappings(self):
        old, new = self.file(b"old"), self.file(b"new")
        tree = {b"f": old}
        original = {
            b"pkg": {b"p": {b"s": tree, b"b": old}, b"q": {}, b"c": old},
            b"outer": {},
        }
        moving = {
            b"pkg": {b"p": {b"d": tree}, b"q": {b"d": old}},
            b"outer": {b"y": old},
        }
        other = {
            b"pkg": {
                b"p": {b"s": {b"f": new, b"added": new}, b"b": new},
                b"q": {},
                b"c": new,
            },
            b"outer": {},
        }
        base, left, right = (self.state(t) for t in (original, moving, other))
        evidence = self.batch_evidence(
            base,
            left,
            (
                (
                    (b"pkg", b"p", b"s"),
                    (b"pkg", b"p", b"d"),
                    self.directory(tree),
                    None,
                ),
                ((b"pkg", b"p", b"b"), (b"pkg", b"q", b"d"), old, None),
                ((b"pkg", b"c"), (b"outer", b"y"), old, None),
            ),
        )
        result = checked_move_merge(
            base,
            left,
            right,
            (evidence, None),
            self.protect(base, left, right, evidence),
        )
        self.assertEqual(
            result.components[0].support, ((b"pkg", b"p", b"d"), (b"pkg", b"p", b"s"))
        )
        self.assertEqual(result.read((b"pkg", b"q", b"d")), Known(new))
        self.assertEqual(result.read((b"outer", b"y")), Known(new))
        self.assertEqual(result.read((b"pkg", b"p", b"b")), Known(None))
        self.assertEqual(result.read((b"pkg", b"c")), Known(None))

    def test_cross_side_endpoint_dependencies_join_transitively_not_by_lca(self):
        a, b, x, y, t, changed = (
            self.file(v) for v in (b"a", b"b", b"x", b"y", b"t", b"changed")
        )
        base = self.state({b"a": a, b"b": b, b"x": x, b"y": y, b"t": t})
        left = self.state({b"b": a, b"y": x, b"u": t})
        right = self.state({b"a": a, b"x": b, b"z": y, b"t": changed})
        le = self.batch_evidence(
            base,
            left,
            (
                ((b"a",), (b"b",), a, b),
                ((b"x",), (b"y",), x, y),
                ((b"t",), (b"u",), t, None),
            ),
        )
        re = self.batch_evidence(
            base,
            right,
            (((b"b",), (b"x",), b, x), ((b"y",), (b"z",), y, None)),
            edits=(((b"t",), t, changed),),
        )
        result = checked_move_merge(
            base, left, right, (le, re), self.protect(base, left, right, le, re)
        )
        self.assertEqual(len(result.components), 1)
        self.assertEqual(
            result.components[0].support,
            tuple((p,) for p in (b"a", b"b", b"x", b"y", b"z")),
        )
        self.assertEqual(result.read((b"u",)), Known(changed))
        self.assertEqual(result.read((b"t",)), Known(None))
        outcomes = {
            tuple(w.read((p,)).value for p in (b"a", b"b", b"x", b"y", b"z"))
            for w in concrete_states(result)
        }
        self.assertEqual(outcomes, {(None, a, None, x, None), (a, None, b, None, y)})

    def test_unchanged_side_move_recipe_cannot_relocate_opposite_edit(self):
        a, b = self.file(b"a"), self.file(b"b")
        base = self.state({b"src": a, b"dst": a})
        right = self.state({b"src": b, b"dst": a})
        evidence = self.evidence(
            base, base, (b"src",), (b"dst",), a, a, edits=(((b"src",), None, a),)
        )
        result = checked_move_merge(
            base, base, right, (evidence, None), self.protect(base, right, evidence)
        )
        self.assertEqual(result.read((b"src",)), Known(b))
        self.assertEqual(result.read((b"dst",)), Known(a))
        self.assertFalse(result.components)

    def test_safe_move_transports_opposite_edit_without_a_component(self):
        original, changed = self.file(b"old"), self.file(b"changed")
        base = self.state({b"src": {b"p": original}, b"dest": {}})
        left = self.state({b"src": {}, b"dest": {b"p": original}})
        right = self.state({b"src": {b"p": changed}, b"dest": {}})
        evidence = self.evidence(base, left, (b"src", b"p"), (b"dest", b"p"), original)
        result = checked_move_merge(
            base,
            left,
            right,
            (evidence, None),
            self.protect(base, left, right, evidence),
        )
        self.assertFalse(result.components)
        self.assertEqual(result.read((b"dest", b"p")), Known(changed))
        self.assertEqual(result.read((b"src", b"p")), Known(None))


if __name__ == "__main__":
    unittest.main()
