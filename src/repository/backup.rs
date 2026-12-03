//! Same-schema physical snapshots. No portable history or workspace format.
use super::*;
use rusqlite::backup::{Backup, StepResult};
use tempfile::TempPath;

const BACKUP_ID: i64 = 0x41564342; // AVCB, not an openable repository (AVC1).

impl Repository {
    /// Audit one read snapshot of the main store, including committed WAL data,
    /// without creating a backup or checking out files. Checks SQLite integrity,
    /// foreign keys, and all native object bytes and direct owning edges. Does
    /// not establish context for each retained root or verify Git origin claims.
    pub fn verify_storage(project: &Path) -> Result<usize> {
        let repo = Self::open_for_inspection(project)?;
        let snapshot = repo.connection.unchecked_transaction()?;
        require_live_format(&snapshot)?;
        let objects = check_object_storage(&snapshot)?;
        snapshot.commit()?;
        Ok(objects)
    }

    /// Copy one committed SQLite read snapshot, including WAL frames, into a
    /// private, standalone backup file. Never replace an existing path.
    /// A linked directory backs up the shared database; the returned selection
    /// is the primary's. This is not a portable export or a copy of live files.
    pub fn backup_to(project: &Path, output: &Path) -> Result<Selection> {
        require_absent(output)?;
        let repo = Self::open_for_inspection(project)?;
        let snapshot = repo.connection.unchecked_transaction()?;
        require_live_format(&snapshot)?;
        branch_switch::require_no_pending(&snapshot, None)?;
        let (staged, saved) = stage_copy(&snapshot, parent(output), BACKUP_ID)?;
        snapshot.commit()?;
        install(staged, output)?;
        Ok(saved)
    }

    /// Recreate a complete SQLite repository from a trusted standalone backup,
    /// exclusively in a new directory. An interrupted installation may leave
    /// a partial directory; no existing data, files or refs are overwritten.
    pub fn restore_backup(input: &Path, project: &Path) -> Result<Selection> {
        require_absent(project)?;
        require_file(input)?;
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = input.as_os_str().to_owned();
            sidecar.push(suffix);
            match require_absent(Path::new(&sidecar)) {
                Err(Error::AlreadyExists(_)) => {
                    return Err(invalid(
                        "backup input must be standalone, without SQLite sidecars",
                    ));
                }
                status => status?,
            }
        }
        // A backup is a stable artifact, never a live database. Open it
        // immutable so even a refused live-database argument cannot create
        // journal sidecars or change the caller's source.
        let input = open_immutable(input)?;
        let snapshot = input.unchecked_transaction()?;
        require_database_format(&snapshot, BACKUP_ID, "not an AVC backup file")?;
        require_journal_mode(&snapshot, "delete")?;
        let (staged, saved) = stage_copy(&snapshot, parent(project), APPLICATION_ID)?;
        snapshot.commit()?;

        create_directory(project)?;
        // Normal open can finish syncing .avc and its contents, not the
        // parent edge for the newly created project. Sync that edge before
        // installing any recognizable repository at the destination.
        sync_directory(parent(project))?;
        let admin = project.join(".avc");
        create_directory(&admin)?;
        let database = admin.join("store.sqlite");
        install(staged, &database)?;
        sync_directory(project)?;
        sync_standalone_file(&database)?;
        Ok(saved)
    }

    // Structural/physical validation plus canonical bytes and dependency
    // presence for every retained object, even outside the active selection.
    // Recheck the current selected source in context as well. This is not a
    // fresh semantic verification of every historical root and private receipt.
    fn check_snapshot(&self) -> Result<Selection> {
        let connection = &self.connection;
        require_repository_instance(connection)?;
        branch_switch::require_no_pending(connection, None)?;
        check_object_storage(connection)?;
        let selected = self.status()?;
        // Verification is the only consumer. Bound each complete source
        // separately without retaining its file bodies in an Engine.
        self.verify_graph([selected.root], limits(), |_| Ok(None))?;
        if let Some(head) = selected.revision {
            let head = self.revision(head)?;
            if head.root != selected.root {
                self.verify_graph([head.root], limits(), |_| Ok(None))?;
            }
        }
        Ok(selected)
    }
}

fn check_object_storage(connection: &Connection) -> Result<usize> {
    let result: String = connection.query_row("PRAGMA integrity_check(1)", [], |row| row.get(0))?;
    if result != "ok" {
        return Err(invalid("database failed SQLite integrity check"));
    }
    if connection
        .prepare("PRAGMA foreign_key_check")?
        .query([])?
        .next()?
        .is_some()
    {
        return Err(invalid("database has a dangling foreign key"));
    }
    let mut statement = connection.prepare("SELECT id, length, payload FROM objects")?;
    let mut rows = statement.query([])?;
    let mut exists = connection.prepare("SELECT EXISTS(SELECT 1 FROM objects WHERE id = ?1)")?;
    let mut objects = 0;
    while let Some(row) = rows.next()? {
        let rusqlite::types::ValueRef::Blob(bytes) = row.get_ref(0)? else {
            return Err(invalid("object ID storage type"));
        };
        let id = Id::from_bytes(bytes)?;
        let payload = checked_payload(id, row, 1, 2)?;
        if id.kind == crate::BLOB_KIND {
            Object::verify_blob(id, payload)?;
        } else {
            for dependency in owning_refs(&Object::decode(id, payload)?) {
                let present: bool =
                    exists.query_row([dependency.to_bytes()?.as_slice()], |row| row.get(0))?;
                if !present {
                    return Err(Error::MissingObject(dependency));
                }
            }
        }
        objects += 1;
    }
    Ok(objects)
}

fn stage_copy(
    source: &Connection,
    directory: &Path,
    application_id: i64,
) -> Result<(TempPath, Selection)> {
    require_directory(directory)?;
    // Close the temp file descriptor before SQLite opens this inode. No
    // non-SQLite descriptor is opened while SQLite owns the staged database.
    let staged = tempfile::Builder::new()
        .prefix(".avc-stage-")
        .tempfile_in(directory)?
        .into_temp_path();
    let mut connection = Connection::open_with_flags(&staged, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    configure_bounds(&connection)?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    match Backup::new(source, &mut connection)?.step(-1)? {
        StepResult::Done => {}
        _ => return Err(Error::DurabilityPending),
    }
    // Copying page 1 can carry the source's WAL mode into the destination.
    // Normalize the private copy before publishing any standalone artifact.
    connection.pragma_update(None, "journal_mode", "DELETE")?;
    require_journal_mode(&connection, "delete")?;
    let repo = Repository {
        connection,
        worktree: PRIMARY_WORKTREE,
    };
    let saved = repo.check_snapshot()?;
    repo.connection
        .pragma_update(None, "application_id", application_id)?;
    if application_id == APPLICATION_ID {
        configure(&repo.connection, true)?;
        durability_fence(&repo.connection)?;
    }
    repo.connection.close().map_err(|(_, error)| error)?;
    Ok((staged, saved))
}

fn require_journal_mode(connection: &Connection, expected: &str) -> Result<()> {
    let mode: String = connection.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case(expected) {
        return Err(invalid("unexpected SQLite journal mode for backup"));
    }
    Ok(())
}

fn open_immutable(path: &Path) -> Result<Connection> {
    use std::fmt::Write as _;
    let mut uri = String::from("file:");
    let absolute = std::path::absolute(path)?;
    for &byte in absolute.as_os_str().as_encoded_bytes() {
        match byte {
            b'\\' if cfg!(windows) => uri.push('/'),
            b'/' | b':' | b'.' | b'-' | b'_' | b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' => {
                uri.push(char::from(byte))
            }
            _ => write!(&mut uri, "%{byte:02x}").expect("write to String"),
        }
    }
    uri.push_str("?immutable=1");
    let connection = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    configure_bounds(&connection)?;
    Ok(connection)
}

fn create_directory(path: &Path) -> Result<()> {
    fs::create_dir(path).map_err(|error| files_error(path, error))
}

fn files_error(path: &Path, error: std::io::Error) -> Error {
    if error.kind() == std::io::ErrorKind::AlreadyExists {
        Error::AlreadyExists(path.to_owned())
    } else {
        error.into()
    }
}

fn install(staged: TempPath, output: &Path) -> Result<()> {
    sync_standalone_file(&staged)?;
    staged
        .persist_noclobber(output)
        .map_err(|e| files_error(output, e.error))?;
    sync_directory(parent(output))?;
    sync_standalone_file(output)
}

fn sync_standalone_file(path: &Path) -> Result<()> {
    sync_file(&fs::OpenOptions::new().write(true).open(path)?)
}
