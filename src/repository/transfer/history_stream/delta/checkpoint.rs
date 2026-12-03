//! Choose one full archive plus one strict delta by exact wire size.
use super::*;

const COMPLETION_BYTES: u64 = 8 + blake3::OUT_LEN as u64;
const ORIGIN_COUNT_BYTES: u64 = 8;
const ORIGIN_RECORD_BYTES: u64 = 33 + 21 + 8;

#[derive(Default)]
struct Size {
    records: u64,
    origins: u64,
}

impl Size {
    fn add(&mut self, other: &Self) {
        self.records += other.records;
        self.origins += other.origins;
    }

    fn origin_section(&self) -> u64 {
        self.origins
            + if self.origins != 0 {
                ORIGIN_COUNT_BYTES
            } else {
                0
            }
    }
}

impl Export {
    /// Check the full target first. Otherwise grow nested first-parent closures
    /// oldest first, charging shared rows exactly once. The first fitting
    /// checkpoint minimizes the repeated origin section. No payload is staged
    /// during planning, and the real stream writers still enforce their caps.
    pub(in crate::repository::transfer) fn fit_checkpoint(
        mut self,
        repo: &Repository,
        cap: u64,
    ) -> Result<Option<Self>> {
        let tip = self
            .revision
            .ok_or_else(|| invalid("clone requires authored history"))?;
        let mut header = Vec::new();
        Header {
            format: self.format,
            root: self.root,
            revision: Some(tip),
            count: self.ids.len(),
            has_origins: !self.claims.is_empty(),
        }
        .write(&mut header, &mut blake3::Hasher::new())?;
        let archive_overhead = header.len() as u64 + COMPLETION_BYTES;
        let (sizes, total) = self.wire_sizes(&repo.connection)?;
        if archive_overhead + total.records + total.origin_section() <= cap {
            return Ok(Some(self));
        }
        let delta_overhead = HEADER_BYTES + COMPLETION_BYTES + total.origin_section();
        if delta_overhead >= cap
            || total.records + delta_overhead + archive_overhead > cap.saturating_mul(2)
        {
            return Ok(None);
        }

        let mut chain = Vec::new();
        let mut next = repo.revision(tip)?.parents.first().copied();
        while let Some(revision) = next {
            if !self.ids.contains(&revision) || chain.len() >= self.ids.len() {
                return Err(invalid(
                    "checkpoint candidates are outside verified history",
                ));
            }
            chain.push(revision);
            next = repo.revision(revision)?.parents.first().copied();
        }
        let mut row = repo
            .connection
            .prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
        let mut ids = BTreeSet::new();
        let mut size = Size::default();
        while let Some(revision) = chain.pop() {
            self.extend_owned(&mut row, revision, &mut ids, |id| size.add(&sizes[&id]))?;
            if archive_overhead + size.records + size.origin_section() > cap {
                break;
            }
            if delta_overhead + total.records - size.records <= cap {
                self.select_checkpoint(repo, revision, ids)?;
                return Ok(Some(self));
            }
        }
        Ok(None)
    }

    fn wire_sizes(&self, connection: &Connection) -> Result<(BTreeMap<Id, Size>, Size)> {
        let mut objects = connection.prepare("SELECT length FROM objects WHERE id = ?1")?;
        let mut origins =
            connection.prepare("SELECT length(raw_commit) FROM git_origins WHERE revision = ?1")?;
        let mut total = Size::default();
        let mut sizes = BTreeMap::new();
        for &id in &self.ids {
            let key = id.to_bytes()?;
            let len = self
                .format
                .check_record(id, stored_length(&mut objects, &key)?)?;
            let mut size = Size {
                records: RECORD_HEADER_BYTES + len as u64,
                origins: 0,
            };
            if self.claims.contains_key(&id) {
                let raw = bounded_length(stored_length(&mut origins, &key)?)?;
                size.origins = ORIGIN_RECORD_BYTES + raw as u64;
            }
            // At most MAX_OBJECTS checked-size records, plus at most that
            // many bounded raw origins, so these totals fit in u64.
            total.add(&size);
            sizes.insert(id, size);
        }
        Ok((sizes, total))
    }
}

fn stored_length(statement: &mut rusqlite::Statement<'_>, key: &[u8]) -> Result<u64> {
    let length: i64 = statement.query_row([key], |row| row.get(0))?;
    u64::try_from(length).map_err(|_| invalid("negative stored record length"))
}
