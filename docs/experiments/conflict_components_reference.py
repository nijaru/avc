"""Candidate sparse correlated source model, NOT the canonical AVC codec.

A component owns a prefix-free set of subtree bindings. A live alternative is
one complete fragment over that forest, including any earlier components.
The resolved skeleton owns everything else. Historical bases are not live
choices. Expressions are shape-sensitive; no Cartesian expansion is used.

Leaves are opaque immutable Entry bytes. This bounded model checks structural
source semantics, not text merging, storage, permissions, receipts or disk I/O.
"""

from __future__ import annotations

from dataclasses import dataclass
from hashlib import sha256
from itertools import pairwise
from typing import TypeAlias

from operation_reference import MergeTooComplex, overlaps
from protected_inputs import Refused

Path: TypeAlias = tuple[bytes, ...]


@dataclass(frozen=True)
class Directory:
    children: tuple[tuple[bytes, Value], ...] = ()


Value: TypeAlias = bytes | Directory
Patch: TypeAlias = tuple[tuple[Path, Value | None], ...]


def directory(children=()) -> Directory:
    return Directory(tuple(sorted(dict(children).items())))


def freeze(tree) -> Value:
    return (
        directory((name, freeze(value)) for name, value in tree.items())
        if isinstance(tree, dict)
        else tree
    )


def paths_minimal(paths) -> tuple[Path, ...]:
    result = []
    for path in sorted(set(paths)):
        if not result or not overlaps(result[-1], path):
            result.append(path)
    return tuple(result)


def below(path, roots):
    return any(path[: len(root)] == root for root in roots)


def checked_path(path):
    if not isinstance(path, tuple) or any(
        not isinstance(p, bytes)
        or not p
        or p in (b".", b"..")
        or b"/" in p
        or b"\0" in p
        for p in path
    ):
        raise Refused("invalid component path")
    if len(path) > 256 or sum(map(len, path)) + max(0, len(path) - 1) > 4096:
        raise Refused("source path constraints")


def visit(budget, key):
    if key in budget:
        return False
    budget.add(key)
    if len(budget) > 30000:
        raise MergeTooComplex("component validation budget")
    return True


def checked_value(value, path=(), budget=None):
    checked_path(path)
    if budget is None:
        budget = set()
    if not visit(budget, ("value", id(value), path)):
        return
    if isinstance(value, bytes):
        return
    if not isinstance(value, Directory):
        raise Refused("invalid source value")
    if not isinstance(value.children, tuple) or any(
        not isinstance(pair, tuple) or len(pair) != 2 for pair in value.children
    ):
        raise Refused("source values must be immutable")
    names = [name for name, _ in value.children]
    if names != sorted(set(names)):
        raise Refused("noncanonical directory")
    for name, child in value.children:
        checked_path((name,))
        checked_value(child, path + (name,), budget)


@dataclass(frozen=True)
class Known:
    value: Value | None


@dataclass(frozen=True)
class Obstructed:
    value: bytes
    remaining: Path


@dataclass(frozen=True)
class Unresolved:
    pass


def lookup(value, path):
    for index, name in enumerate(path):
        if value is None:
            return Known(None)
        if not isinstance(value, Directory):
            return Obstructed(value, path[index:])
        value = dict(value.children).get(name)
    return Known(value)


def exact(value, path):
    result = lookup(value, path)
    if isinstance(result, Obstructed):
        raise Refused("non-directory parent")
    return result.value


def put(value, path, replacement):
    if not path:
        return replacement
    if not isinstance(value, Directory):
        raise Refused("missing/non-directory parent")
    name, *rest = path
    children = dict(value.children)
    if rest:
        children[name] = put(children.get(name), tuple(rest), replacement)
    elif replacement is None:
        children.pop(name, None)
    else:
        children[name] = replacement
    return directory(children)


@dataclass(frozen=True)
class Fragment:
    skeleton: Patch
    components: tuple[Component, ...] = ()


@dataclass(frozen=True)
class Component:
    support: tuple[Path, ...]
    base: Fragment
    alternatives: tuple[Fragment, Fragment]


def alternatives_sorted(left, right):
    # Sharing-aware fixture ordering, NOT an object codec or proposed StateId.
    # repr() of a shared nested expression can expand exponentially.
    memo = {}

    def key(value):
        identity = id(value)
        if identity in memo:
            return memo[identity]
        if value is None:
            kind, parts = b"absent", ()
        elif isinstance(value, bytes):
            kind, parts = b"bytes", (value,)
        elif isinstance(value, tuple):
            kind, parts = b"tuple", tuple(key(v) for v in value)
        elif isinstance(value, Directory):
            kind, parts = b"directory", (key(value.children),)
        elif isinstance(value, Fragment):
            kind, parts = b"fragment", (key(value.skeleton), key(value.components))
        elif isinstance(value, Component):
            kind, parts = (
                b"component",
                (key(value.support), key(value.base), key(value.alternatives)),
            )
        else:
            raise Refused("source expressions must be immutable")
        h = sha256(kind)
        for part in parts:
            h.update(len(part).to_bytes(8, "little"))
            h.update(part)
        memo[identity] = h.digest()
        return memo[identity]

    a, b = key(left), key(right)
    if a == b and left != right:
        raise Refused("fixture ordering fingerprint collision")
    return (left, right) if a <= b else (right, left)


def skeleton_read(fragment, path):
    for root, value in fragment.skeleton:
        if path[: len(root)] == root:
            return lookup(value, path[len(root) :])
    raise Refused("path outside fragment domain")


def skeleton_put(fragment, path, value):
    roots = dict(fragment.skeleton)
    root = next((root for root in roots if path[: len(root)] == root), None)
    if root is None:
        raise Refused("path outside fragment domain")
    roots[root] = put(roots[root], path[len(root) :], value)
    return Fragment(tuple(sorted(roots.items())), fragment.components)


def read_fragment(fragment, path, memo=None):
    if memo is None:
        memo = {}
    key = id(fragment), path
    if key in memo:
        return memo[key]
    if len(memo) >= 30000:
        raise MergeTooComplex("component query budget")
    memo[key] = None
    result = None
    for component in fragment.components:
        for root in component.support:
            if path[: len(root)] == root:
                results = [
                    read_fragment(variant, path, memo)
                    for variant in component.alternatives
                ]
                result = results[0] if results[0] == results[1] else Unresolved()
                break
            if root[: len(path)] == path:
                # A plain directory value would hide unresolved descendants.
                result = Unresolved()
                break
        if result is not None:
            break
    if result is None:
        result = skeleton_read(fragment, path)
    memo[key] = result
    return result


def validate_fragment(fragment, domain, depth=0, root_source=False, budget=None):
    if (
        not isinstance(fragment, Fragment)
        or not isinstance(fragment.skeleton, tuple)
        or not isinstance(fragment.components, tuple)
    ):
        raise Refused("source fragments must be immutable")
    if any(not isinstance(pair, tuple) or len(pair) != 2 for pair in fragment.skeleton):
        raise Refused("invalid fragment binding")
    if depth > 64:
        raise MergeTooComplex("component nesting budget")
    if budget is None:
        budget = set()
    if not visit(budget, ("fragment", id(fragment), domain, depth, root_source)):
        return
    if tuple(path for path, _ in fragment.skeleton) != domain:
        raise Refused("incomplete component vector")
    for path, value in fragment.skeleton:
        checked_path(path)
        if value is not None:
            checked_value(value, path, budget)
    supports = []
    if any(
        not isinstance(c, Component)
        or not isinstance(c.support, tuple)
        or not isinstance(c.alternatives, tuple)
        for c in fragment.components
    ):
        raise Refused("source components must be immutable")
    if tuple(c.support for c in fragment.components) != tuple(
        sorted(c.support for c in fragment.components)
    ):
        raise Refused("noncanonical component order")
    for component in fragment.components:
        support = component.support
        if (
            not support
            or support != paths_minimal(support)
            or not all(below(path, domain) for path in support)
        ):
            raise Refused("component support must be a contained nonempty antichain")
        supports.extend(support)
        for path in support:
            checked_path(path)
            owner = next(root for root in domain if path[: len(root)] == root)
            if path != owner:
                parent = skeleton_read(fragment, path[:-1])
                if not isinstance(parent, Known) or not isinstance(
                    parent.value, Directory
                ):
                    raise Refused("component requires a resolved directory parent")
            if skeleton_read(fragment, path) != Known(None):
                raise Refused("component binding is also owned by skeleton")
        if (
            len(component.alternatives) != 2
            or component.alternatives[0] == component.alternatives[1]
        ):
            raise Refused("component needs two distinct alternatives")
        if component.alternatives != alternatives_sorted(*component.alternatives):
            raise Refused("noncanonical alternative order")
        for variant in (component.base, *component.alternatives):
            validate_fragment(
                variant,
                support,
                depth + 1,
                root_source=root_source and () in support,
                budget=budget,
            )
    if len(supports) != len(set(supports)) or len(paths_minimal(supports)) != len(
        supports
    ):
        raise Refused("component supports overlap")
    if root_source and skeleton_read(fragment, ()) == Known(None):
        if not any(c.support == ((),) for c in fragment.components):
            raise Refused("root alternatives must be present directories")
    elif root_source and not isinstance(skeleton_read(fragment, ()).value, Directory):
        raise Refused("root alternatives must be present directories")


@dataclass(frozen=True)
class State:
    skeleton: Directory | None
    components: tuple[Component, ...] = ()

    def __post_init__(self):
        validate_fragment(self.fragment(), ((),), root_source=True)

    def fragment(self):
        return Fragment((((), self.skeleton),), self.components)

    def read(self, path):
        checked_path(path)
        return read_fragment(self.fragment(), path)


def state_from_fragment(fragment):
    return State(dict(fragment.skeleton)[()], fragment.components)


@dataclass(frozen=True)
class Edit:
    path: Path
    expected: Value | None
    value: Value | None


def edit_fragment(fragment, edit, memo=None):
    if memo is None:
        memo = {}
    key = id(fragment)
    if key in memo:
        return memo[key]
    if len(memo) >= 30000:
        raise MergeTooComplex("component edit budget")
    memo[key] = None
    components = list(fragment.components)
    for index, component in enumerate(components):
        if any(below(edit.path, (root,)) for root in component.support):
            # Do not touch historical bases, and do not deduplicate or resolve
            # choices through an ordinary universally checked source update.
            variants = tuple(
                edit_fragment(variant, edit, memo) for variant in component.alternatives
            )
            components[index] = Component(
                component.support, component.base, alternatives_sorted(*variants)
            )
            result = Fragment(fragment.skeleton, tuple(components))
            break
    else:
        result = skeleton_put(fragment, edit.path, edit.value)
    memo[key] = result
    return result


def guarded_edits(state: State, edits: tuple[Edit, ...]) -> State:
    """Atomic explicit lifting, not write authority inferred from a query."""
    ordered = sorted(edit.path for edit in edits)
    if any(overlaps(a, b) for a, b in pairwise(ordered)):
        raise Refused("overlapping edits")
    fragment = state.fragment()
    for edit in edits:
        checked_path(edit.path)
        if not edit.path:
            raise Refused("ordinary edit cannot replace the source root")
        if state.read(edit.path) != Known(edit.expected):
            raise Refused("universal expected binding not established")
        # Parent traversal is independently checked in EVERY live branch by put.
        # Agreed absence below an absent parent is not enough for insertion.
        fragment = edit_fragment(fragment, edit)
    return state_from_fragment(fragment)


def install_region(fragment, region):
    for path, value in region.skeleton:
        fragment = skeleton_put(fragment, path, value)
    return Fragment(
        fragment.skeleton,
        tuple(
            sorted((*fragment.components, *region.components), key=lambda c: c.support)
        ),
    )


def restrict_fragment(fragment, domain):
    """Project whole domain slots, retaining residual correlations recursively."""
    skeleton = tuple((p, v) for p, v in fragment.skeleton if p in domain)
    result = Fragment(skeleton)
    for component in fragment.components:
        support = tuple(path for path in component.support if below(path, domain))
        if not support:
            continue
        base = restrict_fragment(component.base, support)
        left, right = (restrict_fragment(v, support) for v in component.alternatives)
        if left == right:
            result = install_region(result, left)
        else:
            retained = Component(support, base, alternatives_sorted(left, right))
            result = Fragment(result.skeleton, (*result.components, retained))
    return Fragment(
        result.skeleton, tuple(sorted(result.components, key=lambda c: c.support))
    )


def make_choice(support, base, left, right):
    # Factor only exact agreed whole bindings that contain no earlier choice.
    # Never factor differing bindings separately or flatten nested expressions.
    common = tuple(
        path
        for path in support
        if dict(left.skeleton)[path] == dict(right.skeleton)[path]
        and not any(
            below(p, (path,))
            for v in (left, right)
            for c in v.components
            for p in c.support
        )
    )
    remainder = tuple(path for path in support if path not in common)
    patch = tuple((path, dict(left.skeleton)[path]) for path in common)
    if not remainder:
        return Fragment(patch)
    b, l, r = (restrict_fragment(v, remainder) for v in (base, left, right))
    skeleton = tuple(sorted((*patch, *((path, None) for path in remainder))))
    return Fragment(skeleton, (Component(remainder, b, alternatives_sorted(l, r)),))


def resolve(state: State, component: Component, replacement: Fragment) -> State:
    """Explicit whole-vector resolution bound to the exact source/component."""
    if component not in state.components:
        raise Refused("stale component")
    if tuple(path for path, _ in replacement.skeleton) != component.support:
        raise Refused("whole component resolution required")
    validate_fragment(
        replacement, component.support, root_source=() in component.support
    )
    result = Fragment(
        (((), state.skeleton),), tuple(c for c in state.components if c != component)
    )
    return state_from_fragment(install_region(result, replacement))


def construct_bindings(
    state: State, component: Component, replacements: Patch
) -> State:
    """Explicit partial construction, NOT filtering to matching alternatives.

    Selected whole support slots become fixed. The other slots retain their
    projected correlated uncertainty, even if that permits newly constructed
    combinations. Such a change requires this separate resolution intent.
    """
    paths = tuple(path for path, _ in replacements)
    if (
        not paths
        or paths != tuple(sorted(set(paths)))
        or not set(paths) <= set(component.support)
    ):
        raise Refused("construction must select whole component support slots")
    remainder = tuple(path for path in component.support if path not in paths)
    region = Fragment(tuple((path, None) for path in component.support))
    if remainder:
        b, l, r = (
            restrict_fragment(v, remainder)
            for v in (component.base, *component.alternatives)
        )
        residual = l if l == r else make_choice(remainder, b, l, r)
        region = install_region(region, residual)
    region = install_region(region, Fragment(replacements))
    return resolve(state, component, region)


def project(state: State, selections: tuple[tuple[Component, Fragment], ...]) -> State:
    """Select the top-level alternatives into scratch; earlier choices may remain."""
    # Do not hash recursive Component dataclasses: a compact shared expression
    # need not have a compact recursively expanded Python hash computation.
    selected = {c.support: (c, fragment) for c, fragment in selections}
    if len(selected) != len(selections) or set(selected) != {c.support for c in state.components}:
        raise Refused("one exact selection for every component required")
    result = state
    for expected in state.components:
        component, fragment = selected[expected.support]
        if component != expected:
            raise Refused('stale component selection')
        if fragment not in component.alternatives:
            raise Refused("selection is not a live alternative")
        result = resolve(result, component, fragment)
    return result
