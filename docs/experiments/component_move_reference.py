"""Checked canonical-input bridge for the noncanonical component candidate."""

from codec_records import Move
from component_merge_reference import merge
from conflict_components_reference import State, freeze
from operation_reference import (
    Evaluation,
    MergeTooComplex,
    check_move_evidence,
    directory_barrier,
    overlaps,
    transportable,
)
from protected_inputs import Refused


def checked_move_merge(base, left, right, evidence, inputs) -> State:
    """Bridge complete clean canonical inputs through existing Move replay.

    This is NOT canonical output admission. Candidate conflicted States cannot
    pass through the old codec; subsequent source operations use this model.
    """
    if len(evidence) != 2:
        raise Refused("two side evidence descriptors required")
    evaluation = Evaluation(inputs)
    refs = base, left, right
    trees = tuple(evaluation.state(ref) for ref in refs)

    def clean(tree):
        if isinstance(tree, dict):
            return all(clean(child) for child in tree.values())
        return tree[0] != 4

    if not all(clean(tree) for tree in trees):
        raise Refused("bridge requires clean canonical inputs")
    mappings = {}
    for index, (proof, side) in enumerate(zip(evidence, (left, right))):
        if proof is None:
            continue
        check_move_evidence(proof, inputs, base, side)
        for operation in inputs.provenance(proof).records[0].structural:
            if isinstance(operation, Move):
                mappings.setdefault(
                    (operation.source, operation.destination), set()
                ).add(index)
    # Exact side identity outranks coordinate intent, but never bypasses proof
    # replay. A move-and-recreate recipe may leave its entire side unchanged.
    if trees[1] == trees[2] or trees[1] == trees[0] or trees[2] == trees[0]:
        return merge(*(State(freeze(tree)) for tree in trees))
    relations = []
    work = 0

    def tick():
        nonlocal work
        work += 1
        if work > 10000:
            raise MergeTooComplex("component mapping planning budget")

    keys = sorted(mappings)
    for paths in keys:
        tick()
        owners = mappings[paths]
        if len(owners) == 1 and not transportable(
            trees[0], trees[2 - next(iter(owners))], paths
        ):
            relations.append(paths)
    for a in (p for p in keys if mappings[p] == {0}):
        for b in (p for p in keys if mappings[p] == {1}):
            tick()
            if any(overlaps(x, y) for x in a for y in b):
                relations.append((*a, *b))
    # Close mapping membership and parent promotion together: promotion itself
    # may touch a formerly safe mapping, which must not be projected halfway.
    while True:
        before = list(relations)
        for paths in keys:
            for group in tuple(relations):
                tick()
                if any(overlaps(p, q) for p in paths for q in group):
                    if paths not in relations:
                        relations.append(paths)
                    break
        for group in tuple(relations):
            for path in group:
                for tree in trees:
                    tick()
                    barrier = directory_barrier(tree, path)
                    pair = (path, barrier)
                    if barrier is not None and pair not in relations:
                        relations.append(pair)
        if before == relations:
            break
    unsafe = set()
    for paths in keys:
        for group in relations:
            tick()
            if any(overlaps(p, q) for p in paths for q in group):
                unsafe.add(paths)
                break
    projected = []
    for index, tree in enumerate(trees):
        active = [
            paths
            for paths in keys
            if paths not in unsafe and (index == 0 or index - 1 not in mappings[paths])
        ]
        projected.append(State(freeze(evaluation.project(tree, active))))
    return merge(*projected, couplings=relations)
