"""Conservative merge/rebase recipes for the sparse component candidate."""

from conflict_components_reference import (
    Directory,
    Edit,
    Fragment,
    Known,
    State,
    below,
    directory,
    edit_fragment,
    exact,
    install_region,
    lookup,
    make_choice,
    paths_minimal,
    put,
    read_fragment,
    skeleton_read,
    state_from_fragment,
)
from operation_reference import MergeTooComplex, overlaps
from protected_inputs import Refused


def close_groups(states, relations):
    """Join prefix dependencies without replacing noncontiguous roots by an LCA."""
    groups = sorted(paths_minimal(paths) for paths in relations if paths)
    work = 0
    while True:
        old = groups
        grown = []
        for group in groups:
            roots = []
            for original_path in group:
                path = original_path
                for state in states:
                    for index in range(len(path)):
                        prefix = path[:index]
                        structural = lookup(state.skeleton, prefix)
                        # Directory skeleton ancestors can contain masked children;
                        # they are not absent just because exact subtree reads vary.
                        if isinstance(structural, Known) and isinstance(
                            structural.value, Directory
                        ):
                            continue
                        path = prefix
                        break
                    work += 1
                    if work > 10000:
                        raise MergeTooComplex("component planning budget")
                roots.append(path)
            grown.append(paths_minimal(roots))
        groups = []
        for group in grown:
            index = 0
            while index < len(groups):
                if any(overlaps(a, b) for a in group for b in groups[index]):
                    group = paths_minimal((*group, *groups.pop(index)))
                    index = 0
                else:
                    index += 1
                work += 1
                if work > 10000:
                    raise MergeTooComplex("component planning budget")
            groups.append(group)
        groups.sort()
        if groups == old:
            return tuple(groups)


def changes(before, after, path=()):
    if before == after:
        return []
    if isinstance(before, Directory) and isinstance(after, Directory):
        a, b = dict(before.children), dict(after.children)
        return [
            p
            for name in sorted(a.keys() | b.keys())
            for p in changes(a.get(name), b.get(name), path + (name,))
        ]
    return [path]


def selected_region(state, support):
    components = tuple(
        c
        for c in state.components
        if any(overlaps(a, b) for a in support for b in c.support)
    )
    if not all(below(path, support) for c in components for path in c.support):
        raise Refused("region cuts a component")
    return Fragment(
        tuple((path, exact(state.skeleton, path)) for path in support), components
    )


def merge_values(base, left, right, path):
    if left == right:
        return Fragment(((path, left),))
    if left == base:
        return Fragment(((path, right),))
    if right == base:
        return Fragment(((path, left),))
    if (
        isinstance(left, Directory)
        and isinstance(right, Directory)
        and (base is None or isinstance(base, Directory))
    ):
        b, l, r = (
            dict(v.children) if v is not None else {} for v in (base, left, right)
        )
        value, components = directory(), []
        for name in sorted(b.keys() | l.keys() | r.keys()):
            child = merge_values(b.get(name), l.get(name), r.get(name), path + (name,))
            value = put(value, (name,), dict(child.skeleton)[path + (name,)])
            components.extend(child.components)
        return Fragment(((path, value),), tuple(components))
    return make_choice((path,), *(Fragment(((path, v),)) for v in (base, left, right)))


def guarded_delta(base, changed):
    """Derive an exact universal construction, never branch lineage or moves.

    Matching shape proposes edits; replay and universal witnesses prove them.
    Alternative ordering may change after editing, so check both correspondences.
    A resolved/restructured choice is not itself a universal contribution.
    """
    memo = {}

    def derive(before, after):
        key = id(before), id(after)
        if key in memo:
            return memo[key]
        if len(memo) >= 10000:
            raise MergeTooComplex("symbolic contribution budget")
        memo[key] = None
        if before == after:
            memo[key] = ()
            return ()
        if tuple(c.support for c in before.components) != tuple(
            c.support for c in after.components
        ):
            return None
        edits = []
        for path, old in before.skeleton:
            new = dict(after.skeleton)[path]
            for changed_path in changes(old, new, path):
                a, b = (
                    skeleton_read(before, changed_path),
                    skeleton_read(after, changed_path),
                )
                if not isinstance(a, Known) or not isinstance(b, Known):
                    return None
                edits.append(Edit(changed_path, a.value, b.value))
        for old, new in zip(before.components, after.components):
            if old.base != new.base:
                return None
            for variants in (new.alternatives, new.alternatives[::-1]):
                first = derive(old.alternatives[0], variants[0])
                second = derive(old.alternatives[1], variants[1])
                if first is not None and first == second:
                    edits.extend(first)
                    break
            else:
                return None
        edits = tuple(sorted(edits, key=lambda edit: edit.path))
        result = before
        for edit in edits:
            if read_fragment(before, edit.path) != Known(edit.expected):
                return None
            try:
                result = edit_fragment(result, edit)
            except Refused:
                return None
        if result != after:
            return None
        memo[key] = edits
        return edits

    return derive(base, changed)


def lift_guarded_delta(base, changed, receiving):
    """Apply a proven universal contribution, coalescing already-equal values."""
    edits = guarded_delta(base, changed)
    if edits is None:
        return None
    result = receiving
    for edit in edits:
        current = read_fragment(result, edit.path)
        if current == Known(edit.value):
            continue
        if current != Known(edit.expected):
            return None
        try:
            result = edit_fragment(result, edit)
        except Refused:
            return None
    return result


def merge(base: State, left: State, right: State, *, couplings=()) -> State:
    """Conservative three-way merge; couplings are checked planner facts.

    Compare complete symbolic regions. Interacting uncertainty becomes an outer
    choice over original fragments, not a product of unrelated B/L/R choices.
    """
    if left == right:
        return left
    if left == base:
        return right
    if right == base:
        return left
    states = base, left, right
    relations = [c.support for state in states for c in state.components]
    relations += [tuple(paths) for paths in couplings]
    relations += [
        (p,) for state in (left, right) for p in changes(base.skeleton, state.skeleton)
    ]
    groups = close_groups(states, relations)
    result = Fragment((((), base.skeleton),))
    for support in groups:
        b, l, r = (selected_region(state, support) for state in states)
        if l == r or r == b or l == b:
            region = l if l == r or r == b else r
        elif (
            len(support) == 1
            and not any(v.components for v in (b, l, r))
            and not any(
                any(overlaps(a, p) for a in support for p in coupling)
                for coupling in couplings
            )
        ):
            path = support[0]
            region = merge_values(*(dict(v.skeleton)[path] for v in (b, l, r)), path)
        else:
            region = None
            if not any(
                any(overlaps(a, p) for a in support for p in coupling)
                for coupling in couplings
            ):
                region = lift_guarded_delta(b, r, l) or lift_guarded_delta(b, l, r)
            if region is None:
                region = make_choice(support, b, l, r)
        result = install_region(result, region)
    return state_from_fragment(result)


def rebase(old_parent: State, new_parent: State, change: State) -> State:
    return merge(old_parent, new_parent, change)
