use super::*;

/// Canonical map editing over complete objects or a checked metadata view.
/// These operations need verified existence, not the contents of a blob.
pub(super) trait Structure {
    fn object(&self, id: Id) -> Result<&Object>;
    fn require_blob(&self, id: Id) -> Result<()>;
    fn store(&mut self, object: Object) -> Result<Id>;
    fn summaries(&self) -> &Summaries;
    fn summaries_mut(&mut self) -> &mut Summaries;

    fn empty_map(&mut self) -> Result<Id> {
        let id = self.store_node(Node::Leaf(Vec::new()))?;
        self.summaries_mut().roots.insert(id, Bounds::default());
        Ok(id)
    }

    /// Builds one complete directory from logical raw-byte basenames, without
    /// retaining intermediate edit roots. Child source values must already be
    /// admitted so the resulting root gets the same bounds as incremental edits.
    fn build_directory(&mut self, mut entries: Vec<(Vec<u8>, Entry)>) -> Result<Id> {
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        for (index, (name, entry)) in entries.iter().enumerate() {
            validate_name(name)?;
            if index != 0 && entries[index - 1].0 == *name {
                return Err(invalid("duplicate directory basename"));
            }
            if *entry == Entry::Absent {
                return Err(invalid("Absent is not a directory binding"));
            }
            self.check_entry(entry, std::slice::from_ref(name))?;
        }
        let entries = entries
            .into_iter()
            .map(|(name, entry)| (nibbles(&name), entry))
            .collect();
        let root = self.build_node(entries)?;
        let bounds = self.map_bounds(root)?;
        self.summaries_mut().roots.insert(root, bounds);
        Ok(root)
    }

    fn read_binding(&self, root: Id, path: &[Vec<u8>]) -> Result<Entry> {
        validate_path(path)?;
        self.root(root)?;
        let mut entry = root_entry(root)?;
        for name in path {
            entry = match entry {
                Entry::Directory(id) => self.lookup(id, &nibbles(name))?,
                Entry::Absent => return Ok(Entry::Absent),
                Entry::Conflict(id) => return Err(Error::Conflict(id)),
                _ => return Err(invalid("non-directory ancestor")),
            };
        }
        Ok(entry)
    }

    fn transform_bindings(&mut self, root: Id, moves: &[Relocate], edits: &[Edit]) -> Result<Id> {
        self.root(root)?;
        if root.kind == crate::CONFLICT_KIND {
            return Err(Error::Conflict(root));
        }
        for action in moves {
            validate_nonempty(&action.source)?;
            validate_nonempty(&action.destination)?;
            if overlaps(&action.source, &action.destination) {
                return Err(invalid("self/ancestor relocation"));
            }
            if self.read_binding(root, &action.source)? != action.expected_source
                || action.expected_source == Entry::Absent
                || self.read_binding(root, &action.destination)? != action.expected_destination
            {
                return Err(Error::Stale);
            }
            if action.expected_destination != Entry::Absent && !action.overwrite {
                return Err(invalid("explicit overwrite required"));
            }
            self.check_entry(&action.expected_source, &action.destination)?;
        }
        for (i, a) in moves.iter().enumerate() {
            for b in &moves[..i] {
                if overlaps(&a.source, &b.source)
                    || overlaps(&a.destination, &b.destination)
                    || strict_overlap(&a.source, &b.destination)
                    || strict_overlap(&a.destination, &b.source)
                {
                    return Err(invalid("overlapping structural requests"));
                }
                // Exact sibling source/destination aliases are simultaneous swaps.
            }
        }
        let mut next = root;
        for action in moves.iter().filter(|m| !m.copy) {
            next = self.update_path(next, &action.source, Entry::Absent)?;
        }
        for action in moves {
            next = self.update_path(next, &action.destination, action.expected_source.clone())?;
        }
        // All leaf witnesses are against this exact post-structural view.
        for (i, edit) in edits.iter().enumerate() {
            validate_nonempty(&edit.path)?;
            if edits[..i].iter().any(|e| overlaps(&e.path, &edit.path)) {
                return Err(invalid("overlapping leaf edits"));
            }
            if self.read_binding(next, &edit.path)? != edit.expected {
                return Err(Error::Stale);
            }
            self.check_entry(&edit.value, &edit.path)?;
        }
        for edit in edits {
            next = self.update_path(next, &edit.path, edit.value.clone())?;
        }
        Ok(next)
    }

    fn resolve_positive_binding(
        &mut self,
        root: Id,
        path: &[Vec<u8>],
        expected: Id,
        take: usize,
    ) -> Result<Id> {
        if expected.kind != crate::CONFLICT_KIND {
            return Err(invalid("resolution requires an exact conflict ID"));
        }
        let witness = Entry::Conflict(expected);
        if self.read_binding(root, path)? != witness {
            return Err(Error::Stale);
        }
        let Object::Conflict(conflict) = self.object(expected)? else {
            return Err(invalid("expected conflict object"));
        };
        let choice = take
            .checked_sub(1)
            .and_then(|index| conflict.positive.get(index))
            .ok_or_else(|| invalid("resolution choice must be a listed positive term"))?;
        let value = choice.0.clone();
        if path.is_empty() {
            let Entry::Directory(selected) = value else {
                return Err(invalid("root conflict choice must be a directory"));
            };
            self.root(selected)?;
            return Ok(selected);
        }
        self.check_entry(&value, path)?;
        self.update_path(root, path, value)
    }

    fn diff_binding(&self, before: Id, after: Id, path: &[Vec<u8>]) -> Result<Vec<Difference>> {
        let mut output = Vec::new();
        MapDiff(|id| self.node(id)).diff_entry(
            self.read_binding(before, path)?,
            self.read_binding(after, path)?,
            path,
            &mut output,
            1_000_000,
        )?;
        Ok(output)
    }

    /// Immediate bindings only; conflict endpoints remain exact opaque values.
    fn list_bindings(&self, root: Id, path: &[Vec<u8>]) -> Result<Vec<(Vec<u8>, Entry)>> {
        let entry = self.read_binding(root, path)?;
        let id = match entry {
            Entry::Directory(id) => id,
            Entry::Conflict(id) => return Err(Error::Conflict(id)),
            _ => return Err(invalid("not a directory")),
        };
        self.directory_bindings(id, usize::MAX)
    }

    /// List one exact directory ID, refusing before allocation if it is wider than `limit`.
    fn directory_bindings(&self, id: Id, limit: usize) -> Result<Vec<(Vec<u8>, Entry)>> {
        if self.count(id)? as usize > limit {
            return Err(Error::Limit("directory bindings"));
        }
        let mut bindings = Vec::new();
        self.collect_node(id, &[], &mut bindings)?;
        bindings
            .into_iter()
            .map(|(key, entry)| Ok((bytes_from_nibbles(&key)?, entry)))
            .collect()
    }

    fn store_node(&mut self, node: Node) -> Result<Id> {
        let count = match &node {
            Node::Leaf(entries) => {
                u32::try_from(entries.len()).map_err(|_| invalid("map count overflow"))?
            }
            Node::Branch { count, .. } => *count,
        };
        let id = self.store(Object::Map(node))?;
        self.summaries_mut().counts.insert(id, count);
        self.node_metrics(id)?;
        Ok(id)
    }
    fn node(&self, id: Id) -> Result<&Node> {
        match self.object(id)? {
            Object::Map(node) => Ok(node),
            _ => Err(invalid("expected directory map")),
        }
    }
    fn count(&self, id: Id) -> Result<u32> {
        self.summaries()
            .counts
            .get(&id)
            .copied()
            .ok_or_else(|| invalid("unverified map count"))
    }
    fn root(&self, root: Id) -> Result<Bounds> {
        match self.object(root)? {
            Object::Map(_) => {}
            Object::Conflict(conflict) if conflict.region == 1 => {}
            _ => return Err(invalid("invalid source-root type/region")),
        }
        self.bounds(root)
    }
    fn bounds(&self, id: Id) -> Result<Bounds> {
        self.summaries()
            .roots
            .get(&id)
            .copied()
            .ok_or_else(|| invalid("unverified source bounds"))
    }

    fn lookup(&self, mut id: Id, mut key: &[u8]) -> Result<Entry> {
        loop {
            match self.node(id)? {
                Node::Leaf(entries) => {
                    return Ok(entries
                        .binary_search_by(|(k, _)| k.as_slice().cmp(key))
                        .ok()
                        .map(|i| entries[i].1.clone())
                        .unwrap_or(Entry::Absent));
                }
                Node::Branch {
                    prefix,
                    terminal,
                    children,
                    ..
                } => {
                    let Some(rest) = key.strip_prefix(prefix.as_slice()) else {
                        return Ok(Entry::Absent);
                    };
                    if rest.is_empty() {
                        return Ok(terminal.clone().unwrap_or(Entry::Absent));
                    }
                    let Some(child) = children.get(&rest[0]) else {
                        return Ok(Entry::Absent);
                    };
                    id = *child;
                    key = &rest[1..];
                }
            }
        }
    }

    fn check_entry(&self, entry: &Entry, path: &[Vec<u8>]) -> Result<Bounds> {
        let bounds = match entry {
            Entry::Absent => Bounds::default(),
            Entry::File { blob, .. } | Entry::Symlink(blob) => {
                self.require_blob(*blob)?;
                Bounds::default()
            }
            Entry::Directory(id) => self.root(*id)?,
            Entry::Conflict(id) => {
                match self.object(*id)? {
                    Object::Conflict(conflict) if conflict.region == 0 => {}
                    _ => return Err(invalid("path conflict region")),
                }
                self.bounds(*id)?
            }
        };
        let prefix_bytes = path_bytes(path);
        if path.len() + bounds.depth > 256
            || prefix_bytes + bounds.bytes + usize::from(bounds.depth != 0 && !path.is_empty())
                > 4096
        {
            return Err(invalid("relocated source exceeds path bounds"));
        }
        Ok(bounds)
    }

    fn update_path(&mut self, map: Id, path: &[Vec<u8>], value: Entry) -> Result<Id> {
        let mut ancestors = Vec::with_capacity(path.len());
        let mut current = map;
        for (index, name) in path.iter().enumerate() {
            let key = nibbles(name);
            let parent = current;
            if index + 1 < path.len() {
                current = match self.lookup(current, &key)? {
                    Entry::Directory(id) => id,
                    _ => return Err(invalid("explicit directory parent required")),
                };
            }
            ancestors.push((parent, key));
        }
        let mut entry = value;
        let mut result = map;
        while let Some((parent, key)) = ancestors.pop() {
            result = self.update_node(parent, &key, entry)?;
            // Only changed radix nodes need summaries; siblings retain their
            // trusted counts, metrics and directory/conflict bounds.
            let bounds = self.map_bounds(result)?;
            self.summaries_mut().roots.insert(result, bounds);
            entry = Entry::Directory(result);
        }
        Ok(result)
    }

    fn update_node(&mut self, mut id: Id, mut key: &[u8], value: Entry) -> Result<Id> {
        let old = self.lookup(id, key)?;
        if old == value {
            return Ok(id);
        }
        let mut ancestors = Vec::new();
        let mut updated = loop {
            match self.node(id)?.clone() {
                Node::Leaf(mut entries) => {
                    match entries.binary_search_by(|(k, _)| k.as_slice().cmp(key)) {
                        Ok(i) if value == Entry::Absent => {
                            entries.remove(i);
                        }
                        Ok(i) => {
                            entries[i].1 = value;
                        }
                        // A missing key can only be reached for an insertion:
                        // equal/absent updates returned before the descent.
                        Err(i) => entries.insert(i, (key.to_vec(), value)),
                    }
                    break self.build_node(entries)?;
                }
                Node::Branch {
                    count,
                    prefix,
                    mut terminal,
                    mut children,
                } => {
                    let shared = common(&prefix, key);
                    if shared < prefix.len() {
                        let old_slot = prefix[shared];
                        let old = self.store_node(Node::Branch {
                            count,
                            prefix: prefix[shared + 1..].to_vec(),
                            terminal,
                            children,
                        })?;
                        let mut groups = BTreeMap::from([(old_slot, old)]);
                        let new_terminal = if key.len() == shared {
                            Some(value)
                        } else {
                            let child =
                                self.build_node(vec![(key[shared + 1..].to_vec(), value)])?;
                            groups.insert(key[shared], child);
                            None
                        };
                        break self.store_node(Node::Branch {
                            count: count.checked_add(1).ok_or(Error::Limit("map count"))?,
                            prefix: prefix[..shared].to_vec(),
                            terminal: new_terminal,
                            children: groups,
                        })?;
                    }
                    let rest = &key[prefix.len()..];
                    let new_count = if value == Entry::Absent {
                        count - 1
                    } else if old == Entry::Absent {
                        count.checked_add(1).ok_or(Error::Limit("map count"))?
                    } else {
                        count
                    };
                    if rest.is_empty() {
                        terminal = (value != Entry::Absent).then(|| value.clone());
                    } else {
                        let slot = rest[0];
                        if let Some(child) = children.get(&slot).copied() {
                            ancestors.push((new_count, prefix, terminal, children, slot));
                            id = child;
                            key = &rest[1..];
                            continue;
                        }
                        if value != Entry::Absent {
                            let child =
                                self.build_node(vec![(rest[1..].to_vec(), value.clone())])?;
                            children.insert(slot, child);
                        }
                    }
                    break self.finish_branch(new_count, prefix, terminal, children)?;
                }
            }
        };
        while let Some((count, prefix, terminal, mut children, slot)) = ancestors.pop() {
            if self.count(updated)? == 0 {
                children.remove(&slot);
            } else {
                children.insert(slot, updated);
            }
            updated = self.finish_branch(count, prefix, terminal, children)?;
        }
        Ok(updated)
    }

    fn finish_branch(
        &mut self,
        count: u32,
        prefix: Vec<u8>,
        terminal: Option<Entry>,
        children: BTreeMap<u8, Id>,
    ) -> Result<Id> {
        if count <= 32 {
            let mut entries = Vec::new();
            if let Some(entry) = terminal {
                entries.push((prefix.clone(), entry));
            }
            for (slot, child) in children {
                let mut start = prefix.clone();
                start.push(slot);
                self.collect_node(child, &start, &mut entries)?;
            }
            return self.store_node(Node::Leaf(entries));
        }
        if terminal.is_none() && children.len() == 1 {
            let (slot, child) = children.into_iter().next().expect("one child");
            let Node::Branch {
                prefix: child_prefix,
                terminal,
                children,
                ..
            } = self.node(child)?.clone()
            else {
                return Err(invalid("large branch child is leaf"));
            };
            let mut combined = prefix;
            combined.push(slot);
            combined.extend(child_prefix);
            return self.store_node(Node::Branch {
                count,
                prefix: combined,
                terminal,
                children,
            });
        }
        self.store_node(Node::Branch {
            count,
            prefix,
            terminal,
            children,
        })
    }

    fn build_node(&mut self, entries: Vec<(Vec<u8>, Entry)>) -> Result<Id> {
        enum Task {
            Build(Vec<(Vec<u8>, Entry)>),
            Finish(u32, Vec<u8>, Option<Entry>, Vec<u8>),
        }
        let mut pending = vec![Task::Build(entries)];
        let mut results = Vec::new();
        while let Some(task) = pending.pop() {
            match task {
                Task::Build(entries) if entries.len() <= 32 => {
                    results.push(self.store_node(Node::Leaf(entries))?);
                }
                Task::Build(entries) => {
                    let prefix_len = common(&entries[0].0, &entries[entries.len() - 1].0);
                    let prefix = entries[0].0[..prefix_len].to_vec();
                    let count =
                        u32::try_from(entries.len()).map_err(|_| Error::Limit("map count"))?;
                    let mut terminal = None;
                    let mut groups: BTreeMap<u8, Vec<(Vec<u8>, Entry)>> = BTreeMap::new();
                    for (key, value) in entries {
                        if key.len() == prefix_len {
                            terminal = Some(value);
                        } else {
                            groups
                                .entry(key[prefix_len])
                                .or_default()
                                .push((key[prefix_len + 1..].to_vec(), value));
                        }
                    }
                    pending.push(Task::Finish(
                        count,
                        prefix,
                        terminal,
                        groups.keys().copied().collect(),
                    ));
                    pending.extend(groups.into_values().rev().map(Task::Build));
                }
                Task::Finish(count, prefix, terminal, slots) => {
                    let start = results.len() - slots.len();
                    let children = slots.into_iter().zip(results.drain(start..)).collect();
                    results.push(self.store_node(Node::Branch {
                        count,
                        prefix,
                        terminal,
                        children,
                    })?);
                }
            }
        }
        Ok(results.pop().expect("one completed map"))
    }
    fn collect_node(&self, id: Id, prefix: &[u8], out: &mut Vec<(Vec<u8>, Entry)>) -> Result<()> {
        visit_bindings(
            id,
            prefix,
            |id| self.object(id),
            |key, entry| {
                out.push((key.to_vec(), entry.clone()));
                Ok(())
            },
        )
    }

    fn map_bounds(&mut self, id: Id) -> Result<Bounds> {
        let metrics = self.node_metrics(id)?;
        if !metrics.nibbles.is_multiple_of(2) {
            return Err(invalid("odd complete map path"));
        }
        let bounds = Bounds {
            depth: metrics.depth,
            bytes: metrics.nibbles / 2,
            unresolved: metrics.unresolved,
        };
        if bounds.depth > 256 || bounds.bytes > 4096 {
            return Err(invalid("source path bounds"));
        }
        Ok(bounds)
    }
    fn node_metrics(&mut self, id: Id) -> Result<Metrics> {
        if let Some(metrics) = self.summaries().metrics.get(&id) {
            return Ok(*metrics);
        }
        let mut pending = vec![(id, false)];
        while let Some((current, expanded)) = pending.pop() {
            if self.summaries().metrics.contains_key(&current) {
                continue;
            }
            if !expanded && let Node::Branch { children, .. } = self.node(current)? {
                pending.push((current, true));
                pending.extend(children.values().map(|child| (*child, false)));
                continue;
            }
            let mut result = Metrics::default();
            match self.node(current)? {
                Node::Leaf(entries) => {
                    for (key, entry) in entries {
                        let child = self.check_entry(entry, &[])?;
                        result.depth = result.depth.max(1 + child.depth);
                        result.unresolved |= child.unresolved;
                        result.nibbles = result
                            .nibbles
                            .max(key.len() + 2 * (child.bytes + usize::from(child.depth != 0)));
                    }
                }
                Node::Branch {
                    prefix,
                    terminal,
                    children,
                    ..
                } => {
                    if let Some(entry) = terminal {
                        let child = self.check_entry(entry, &[])?;
                        result.depth = 1 + child.depth;
                        result.unresolved |= child.unresolved;
                        result.nibbles =
                            prefix.len() + 2 * (child.bytes + usize::from(child.depth != 0));
                    }
                    for child in children.values() {
                        let metrics = self
                            .summaries()
                            .metrics
                            .get(child)
                            .expect("completed child metrics");
                        result.depth = result.depth.max(metrics.depth);
                        result.unresolved |= metrics.unresolved;
                        result.nibbles = result.nibbles.max(prefix.len() + 1 + metrics.nibbles);
                    }
                }
            }
            self.summaries_mut().metrics.insert(current, result);
        }
        Ok(self.summaries().metrics[&id])
    }

    fn diff_views(
        &self,
        left: View,
        right: View,
        prefix: &[u8],
        output: &mut Vec<(Vec<u8>, Entry, Entry)>,
        limit: usize,
    ) -> Result<()> {
        MapDiff(|id| self.node(id)).diff_views(left, right, prefix, output, limit)
    }
}
