//! Batch stock Git's additional grammar checks over exact, already hashed bytes.
use super::{GitOid, GitStore, Kind, MAX_OBJECT_BYTES, invalid, require_batch_eof};
use crate::repository::Result;
use std::fs::OpenOptions;
use std::io::{Read, Seek, Write};
use std::process::Stdio;

// Keep disposable staging bounded independently of the graph size. A maximum
// sized object always fits by itself. Blobs never need these grammar checks.
const MAX_FILES: usize = 256;
const MAX_BYTES: usize = MAX_OBJECT_BYTES;

#[derive(Default)]
pub(super) struct SyntaxBatch {
    trees: Option<Group>,
    commits: Option<Group>,
}

struct Group {
    directory: tempfile::TempDir,
    bytes: usize,
    oids: Vec<GitOid>,
}

impl SyntaxBatch {
    pub(super) fn add(
        &mut self,
        store: &GitStore,
        kind: Kind,
        oid: GitOid,
        raw: &[u8],
    ) -> Result<()> {
        let slot = match kind {
            Kind::Blob => return Ok(()),
            Kind::Tree => &mut self.trees,
            Kind::Commit => &mut self.commits,
        };
        if raw.len() > MAX_BYTES {
            return Err(crate::repository::Error::Limit("Git syntax object bytes"));
        }
        if slot
            .as_ref()
            .is_some_and(|g| g.oids.len() == MAX_FILES || raw.len() > MAX_BYTES - g.bytes)
        {
            slot.take()
                .expect("full syntax batch")
                .verify(store, kind)?;
        }
        if slot.is_none() {
            *slot = Some(Group {
                directory: tempfile::Builder::new()
                    .prefix("avc-git-check-")
                    .tempdir()?,
                bytes: 0,
                oids: Vec::new(),
            });
        }
        let group = slot.as_mut().expect("staging group");
        let path = group.directory.path().join(group.oids.len().to_string());
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        options.open(path)?.write_all(raw)?;
        group.bytes += raw.len();
        group.oids.push(oid);
        Ok(())
    }

    pub(super) fn finish(self, store: &GitStore) -> Result<()> {
        for (kind, group) in [(Kind::Tree, self.trees), (Kind::Commit, self.commits)] {
            if let Some(group) = group {
                group.verify(store, kind)?;
            }
        }
        Ok(())
    }
}

impl Group {
    fn verify(self, store: &GitStore, kind: Kind) -> Result<()> {
        // Anonymous regular input avoids stdin/stdout pipe backpressure in
        // both directions. Git -C leaves executable lookup in the original
        // working directory. The line protocol sees only decimal filenames.
        let mut list = tempfile::tempfile_in(self.directory.path())?;
        for i in 0..self.oids.len() {
            writeln!(list, "{i}")?;
        }
        list.rewind()?;
        let mut command = store.command();
        command
            .arg("-C")
            .arg(self.directory.path())
            .args([
                "hash-object",
                "-t",
                kind.name(),
                "--no-filters",
                "--stdin-paths",
            ])
            .stdin(Stdio::from(list));
        let (_, status) = GitStore::checked_io(command, |_, mut stdout| {
            for oid in self.oids {
                let mut frame = [0; 41];
                stdout.read_exact(&mut frame).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::UnexpectedEof {
                        invalid("incomplete Git syntax batch")
                    } else {
                        e.into()
                    }
                })?;
                if frame[40] != b'\n' || &frame[..40] != oid.hex().as_bytes() {
                    return Err(invalid("Git syntax batch OID mismatch"));
                }
            }
            require_batch_eof(&mut stdout)
        })?;
        if !status.success() {
            return Err(invalid("Git syntax batch failed"));
        }
        Ok(())
    }
}
