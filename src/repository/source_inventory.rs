//! Shared metadata proofs for commands that compare independently bounded sources.
use super::*;
use crate::engine::{GraphRecord, Limits, verify_source_records};
use std::{borrow::Borrow, collections::btree_map::Entry as Slot};

#[derive(Debug)]
pub(super) struct CheckedSources<T, const N: usize> {
    pub(super) records: BTreeMap<Id, GraphRecord<T>>,
    pub(super) unresolved: [bool; N],
}

pub(super) fn verify_sources<T: Borrow<Object>, const N: usize>(
    roots: [Id; N],
    bounds: Limits,
    read: impl FnMut(Id) -> Result<GraphRecord<T>>,
) -> Result<CheckedSources<T, N>> {
    let records = source_inventory(roots, bounds, read)?;
    // Contextual verification charges one aggregate binding and object budget.
    // Per-root accounting already bounded the distinct bytes by their sum.
    let union_bounds = Limits {
        bytes: bounds
            .bytes
            .checked_mul(N)
            .ok_or(Error::Limit("closure bytes"))?,
        ..bounds
    };
    let (reached, unresolved) =
        verify_source_records(roots, union_bounds, MAX_OBJECT_BYTES, |id| {
            records
                .get(&id)
                .map(GraphRecord::as_ref)
                .ok_or(Error::MissingObject(id))
        })?;
    if reached.len() != records.len() {
        return Err(invalid("surplus objects in decoded closure"));
    }
    Ok(CheckedSources {
        records,
        unresolved,
    })
}

pub(super) fn source_inventory<T: Borrow<Object>, const N: usize>(
    roots: [Id; N],
    bounds: Limits,
    mut read: impl FnMut(Id) -> Result<GraphRecord<T>>,
) -> Result<BTreeMap<Id, GraphRecord<T>>> {
    let mut records = BTreeMap::<Id, GraphRecord<T>>::new();
    let mut metadata_remaining = bounds.bytes;
    // Each root pays for every owning record it reaches. Sharing saves row
    // reads and hashing, not either root's budget. The union can exceed one
    // root's byte cap because we retain no blob payloads in this inventory.
    for (i, &root) in roots.iter().enumerate() {
        if roots[..i].contains(&root) {
            continue;
        }
        walk_closure([root], bounds.bytes, |id| {
            let full = records.len() == bounds.objects;
            let row = match records.entry(id) {
                Slot::Occupied(slot) => slot.into_mut(),
                Slot::Vacant(_) if full => return Err(Error::Limit("closure objects")),
                Slot::Vacant(slot) => {
                    let row = read(id)?;
                    if id.kind != crate::BLOB_KIND {
                        metadata_remaining = metadata_remaining
                            .checked_sub(row.encoded_len())
                            .ok_or(Error::Limit("closure metadata bytes"))?;
                    }
                    slot.insert(row)
                }
            };
            Ok((
                row.encoded_len(),
                row.object().map_or_else(Vec::new, owning_refs),
            ))
        })?;
    }
    Ok(records)
}
