//! Resolve a merge base from exact native revision ancestry, not from source
//! equality, ref names, wall-clock ordering or inferred foreign parents.
use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MergeBase {
    pub revision: Id,
    pub root: Id,
    pub left_root: Id,
    pub right_root: Id,
}

struct Ancestor {
    root: Id,
    parents: Vec<Id>,
}

impl Repository {
    /// Resolve the unique best common ancestor of two exact revisions offline.
    /// Checks both ancestry graphs and direct dependencies, not historical
    /// source closures. Refuses opaque Git parents, multiple bases, unrelated
    /// roots and damaged ancestry. Does not select or merge any source.
    pub fn merge_base(&self, left: Id, right: Id) -> Result<MergeBase> {
        self.ensure_idle()?;
        if [left, right]
            .iter()
            .any(|id| id.kind != crate::REVISION_KIND)
        {
            return Err(invalid("merge base requires two exact revision IDs"));
        }
        let origins = OriginScope::load(&self.connection)?;
        let mut graph = BTreeMap::new();
        let mut discovered = BTreeSet::from([left, right]);
        let mut pending: Vec<_> = discovered.iter().copied().collect();
        let mut bytes = 0;
        while let Some(id) = pending.pop() {
            let payload = self.read_object(id)?;
            budget(&mut bytes, payload.len())?;
            let Object::Revision(revision) = Object::decode(id, &payload)? else {
                return Err(invalid("merge ancestry requires revisions"));
            };
            if revision.parents.is_empty()
                && git_bridge::read_origin(&self.connection, id, &revision, origins.as_ref())?
                    .is_some_and(|origin| !origin.parents.is_empty())
            {
                return Err(Error::IncompleteMergeAncestry(id));
            }
            for &parent in &revision.parents {
                if discovered.insert(parent) {
                    if discovered.len() > MAX_OBJECTS {
                        return Err(Error::Limit("merge ancestry records"));
                    }
                    pending.push(parent);
                }
            }
            graph.insert(
                id,
                Ancestor {
                    root: revision.root,
                    parents: revision.parents,
                },
            );
        }

        let left_ancestry = reachable(left, &graph);
        let right_ancestry = reachable(right, &graph);
        let common = || left_ancestry.intersection(&right_ancestry).copied();
        let mut best: BTreeSet<_> = common().collect();
        // Common ancestry is closed under parents. A common revision is
        // dominated iff it is the direct parent of some common revision:
        // any longer path from a common descendant stays entirely common.
        for id in common() {
            for parent in &graph[&id].parents {
                best.remove(parent);
            }
        }
        let revision = match best.len() {
            0 => return Err(Error::NoMergeBase),
            1 => best.pop_first().expect("one best common revision"),
            _ => return Err(Error::AmbiguousMergeBase(best.into_iter().collect())),
        };
        Ok(MergeBase {
            revision,
            root: graph[&revision].root,
            left_root: graph[&left].root,
            right_root: graph[&right].root,
        })
    }
}

fn reachable(tip: Id, graph: &BTreeMap<Id, Ancestor>) -> BTreeSet<Id> {
    let mut seen = BTreeSet::from([tip]);
    let mut pending = vec![tip];
    while let Some(id) = pending.pop() {
        for &parent in &graph[&id].parents {
            if seen.insert(parent) {
                pending.push(parent);
            }
        }
    }
    seen
}
