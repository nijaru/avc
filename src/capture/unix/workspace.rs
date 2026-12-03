//! Guarded file effects for a pinned worktree. The SQLite lease is owned by
//! the caller. A rename is never a compare-and-swap against editor saves.
use super::*;
use crate::materialize::RestoreSource;
use rustix::fs::{FlockOperation, RenameFlags};
use std::io::Write;

mod tree;
pub(crate) use tree::DeltaBudget;

pub(crate) type Identity = [u8; 16];

impl Directory {
    fn identity(&self) -> Identity {
        identity(&self.opened)
    }
}

fn identity(stat: &Stat) -> Identity {
    stat.0[..16].try_into().expect("fixed stat fields")
}

fn same_device(a: &Identity, b: &Identity) -> bool {
    a[..8] == b[..8]
}

pub(crate) struct Workspace {
    chain: Vec<Directory>,
    admin: Directory,
}

impl Drop for Workspace {
    fn drop(&mut self) {
        // Closing alone can leave the lock held by a descriptor inherited
        // by a concurrent fork, even when it will be closed at exec.
        let _ = fs::flock(&self.admin.fd, FlockOperation::Unlock);
    }
}

pub(crate) struct Stage(Directory);

pub(crate) struct Destination<'a> {
    workspace: &'a Workspace,
    parents: Vec<Directory>,
    name: &'a [u8],
    context: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Binding {
    pub id: Identity,
    pub mode: u32,
}

impl Workspace {
    pub(crate) fn lock(path: &Path) -> Result<Self> {
        let context = "branch switch worktree";
        let mut chain = vec![directory_handle(fs::CWD, b"/", context)?];
        for name in root_components(path)? {
            chain.push(open_directory(
                &chain.last().expect("root").fd,
                name,
                context,
            )?);
        }
        let root = chain.last().expect("root");
        let admin = directory_handle(&root.fd, b".avc", context)?;
        if !same_device(&root.identity(), &admin.identity()) {
            return Err(refused(
                context,
                ".avc must be on the working directory's filesystem",
            ));
        }
        checked(
            context,
            "another branch switch may be running; lock .avc",
            fs::flock(&admin.fd, FlockOperation::NonBlockingLockExclusive),
        )?;
        let ws = Self { chain, admin };
        ws.guard()?;
        Ok(ws)
    }

    fn root(&self) -> &Directory {
        self.chain.last().expect("root present")
    }

    pub(crate) fn ids(&self) -> [Identity; 2] {
        [self.root().identity(), self.admin.identity()]
    }

    pub(crate) fn guard(&self) -> Result<()> {
        guard(&self.chain, "branch switch worktree")?;
        guard_edge(self.root(), &self.admin, "branch switch .avc")
    }

    pub(crate) fn destination<'a>(&'a self, path: &'a [Vec<u8>]) -> Result<Destination<'a>> {
        let context = format!(
            "switch path {}",
            path.iter()
                .map(|name| String::from_utf8_lossy(name).escape_debug().to_string())
                .collect::<Vec<_>>()
                .join("/")
        );
        let (name, parts) = path
            .split_last()
            .ok_or_else(|| refused(&context, "expected a file path"))?;
        let mut parents = Vec::new();
        for part in path {
            crate::validate_name(part)?;
            if administrative(part) {
                return Err(refused(&context, "administrative basename"));
            }
        }
        for part in parts {
            let parent = parents.last().unwrap_or_else(|| self.root());
            if !exact_name(&parent.fd, part, &context)? {
                return Err(refused(
                    &context,
                    "parent directory is missing or uses a different spelling",
                ));
            }
            let child = open_directory(&parent.fd, part, &context)?;
            if !same_device(&child.identity(), &self.admin.identity()) {
                return Err(refused(
                    &context,
                    "mount point crosses the switch filesystem",
                ));
            }
            parents.push(child);
        }
        let destination = Destination {
            workspace: self,
            parents,
            name,
            context,
        };
        destination.guard()?;
        Ok(destination)
    }

    pub(crate) fn create_stage(&self, name: &str) -> Result<Stage> {
        self.guard()?;
        checked(
            "switch escrow",
            "create private stage",
            fs::mkdirat(&self.admin.fd, name, Mode::from_raw_mode(0o700)),
        )?;
        self.open_stage(name)
    }

    pub(crate) fn open_stage(&self, name: &str) -> Result<Stage> {
        self.guard()?;
        let stage = directory_handle(&self.admin.fd, name.as_bytes(), "switch escrow")?;
        if !same_device(&stage.identity(), &self.admin.identity()) {
            return Err(refused(
                "switch escrow",
                "stage crosses the switch filesystem",
            ));
        }
        Ok(Stage(stage))
    }

    pub(crate) fn sync_stage(&self, stage: &Stage) -> Result<()> {
        self.guard_stage(stage)?;
        checked("switch escrow", "sync stage", fs::fsync(&stage.0.fd))?;
        checked("switch escrow", "sync .avc", fs::fsync(&self.admin.fd))
    }

    pub(crate) fn guard_stage(&self, stage: &Stage) -> Result<()> {
        self.guard()?;
        guard_edge(&self.admin, &stage.0, "switch escrow")
    }
}

impl Stage {
    pub(crate) fn id(&self) -> Identity {
        self.0.identity()
    }

    pub(crate) fn write(&self, name: &str, data: &[u8], mode: u32) -> Result<Binding> {
        let context = "switch escrow";
        let fd = checked(
            context,
            "create staged regular file",
            fs::openat(
                &self.0.fd,
                name,
                OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::WRONLY,
                Mode::from_raw_mode(0o600),
            ),
        )?;
        let mut file = File::from(fd);
        checked(context, "write staged bytes", file.write_all(data))?;
        checked(
            context,
            "set staged mode",
            fs::fchmod(&file, Mode::from_raw_mode(mode as _)),
        )?;
        checked(context, "sync staged bytes", file.sync_all())?;
        #[cfg(target_os = "macos")]
        checked(
            context,
            "full sync staged bytes",
            fs::fcntl_fullfsync(&file),
        )?;
        Ok(Binding {
            id: identity(&stat(&file, context)?),
            mode,
        })
    }

    pub(crate) fn binding(&self, name: &str) -> Result<Option<Binding>> {
        binding(&self.0, name.as_bytes(), "switch escrow", false)
    }

    /// Read the displaced inode's observed bytes, which may be newer than the
    /// recorded before-source. Do not return a staged replacement instead.
    pub(crate) fn read_displaced_file(
        &self,
        slot: &str,
        expected: Identity,
    ) -> Result<(Vec<u8>, bool)> {
        let context = "switch escrow";
        if self.binding(slot)?.is_none_or(|found| found.id != expected) {
            return Err(refused(
                context,
                "the recorded displaced file is not in escrow",
            ));
        }
        let (bytes, symlink, executable, stat) =
            leaf(&self.0.fd, slot.as_bytes(), context, MAX_BLOB_BYTES)?;
        if symlink || identity(&stat) != expected {
            return Err(refused(
                context,
                "the recorded displaced file changed identity or type",
            ));
        }
        Ok((bytes, executable))
    }

    pub(crate) fn verify(
        &self,
        name: &str,
        observed: Binding,
        source: &impl RestoreSource,
        entry: &Entry,
    ) -> Result<()> {
        verify(
            &self.0,
            name.as_bytes(),
            "switch escrow",
            observed,
            source,
            entry,
        )
    }
}

impl Destination<'_> {
    fn parent(&self) -> &Directory {
        self.parents.last().unwrap_or_else(|| self.workspace.root())
    }

    pub(crate) fn parent_id(&self) -> Identity {
        self.parent().identity()
    }

    pub(crate) fn guard(&self) -> Result<()> {
        self.workspace.guard()?;
        let mut parent = self.workspace.root();
        for child in &self.parents {
            guard_edge(parent, child, &self.context)?;
            parent = child;
        }
        Ok(())
    }

    pub(crate) fn binding(&self) -> Result<Option<Binding>> {
        self.guard()?;
        binding(self.parent(), self.name, &self.context, true)
    }

    pub(crate) fn verify(
        &self,
        found: Binding,
        source: &impl RestoreSource,
        entry: &Entry,
    ) -> Result<()> {
        verify(
            self.parent(),
            self.name,
            &self.context,
            found,
            source,
            entry,
        )?;
        self.guard()
    }

    /// Observe absence or read one regular file for a move plan. Neither
    /// the pathname nor the size from the first stat is trusted.
    pub(crate) fn snapshot_file(&self) -> Result<Option<(Binding, Vec<u8>)>> {
        let Some(before) = self.binding()? else {
            return Ok(None);
        };
        let (bytes, symlink, _, stat) =
            leaf(&self.parent().fd, self.name, &self.context, MAX_BLOB_BYTES)?;
        if symlink
            || identity(&stat) != before.id
            || u64::from(before.mode)
                != u64::from_le_bytes(stat.0[16..24].try_into().expect("mode field")) & 0o777
            || self.binding()? != Some(before)
        {
            return Err(refused(
                &self.context,
                "regular file binding changed during observation",
            ));
        }
        Ok(Some((before, bytes)))
    }

    pub(crate) fn effect(
        &self,
        stage: &Stage,
        slot: &str,
        before: bool,
        after: bool,
    ) -> Result<()> {
        self.guard()?;
        self.workspace.guard_stage(stage)?;
        let name = OsStr::from_bytes(self.name);
        let live = &self.parent().fd;
        let escrow = &stage.0.fd;
        let moved = match (before, after) {
            (true, true) => fs::renameat_with(escrow, slot, live, name, RenameFlags::EXCHANGE),
            (false, true) => fs::renameat_with(escrow, slot, live, name, RenameFlags::NOREPLACE),
            (true, false) => fs::renameat_with(live, name, escrow, slot, RenameFlags::NOREPLACE),
            (false, false) => unreachable!("no file effect"),
        };
        checked(
            &self.context,
            "move a file without discarding either version",
            moved,
        )
    }

    pub(crate) fn sync_parent(&self) -> Result<()> {
        checked(
            &self.context,
            "sync affected live directory",
            fs::fsync(&self.parent().fd),
        )
    }

    pub(crate) fn sync(&self, stage: &Stage) -> Result<()> {
        let live = self.sync_parent();
        let escrow = self.workspace.sync_stage(stage);
        live?;
        escrow?;
        self.guard()
    }
}

#[cfg(test)]
#[test]
fn workspace_drop_releases_lock_even_while_an_inherited_fd_is_open() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().canonicalize().unwrap();
    std::fs::create_dir(path.join(".avc")).unwrap();
    let ws = Workspace::lock(&path).unwrap();
    // A fork shares the open file description just as dup does. CLOEXEC
    // only closes the child's copy once the child reaches exec.
    let inherited = rustix::io::dup(&ws.admin.fd).unwrap();
    assert!(Workspace::lock(&path).is_err());
    drop(ws);
    let next = Workspace::lock(&path).unwrap();
    assert!(Workspace::lock(&path).is_err());
    drop(inherited);
    drop(next);
    assert!(Workspace::lock(&path).is_ok());
}

fn guard_edge(parent: &Directory, child: &Directory, context: &str) -> Result<()> {
    let named = Stat::from(
        lstat(&parent.fd, OsStr::from_bytes(&child.name), context)?,
        context,
    )?;
    if !child.opened.same_directory(&named)
        || !child.opened.same_directory(&stat(&child.fd, context)?)
    {
        return Err(refused(context, "worktree directory changed"));
    }
    Ok(())
}

fn exact_name(parent: &OwnedFd, name: &[u8], context: &str) -> Result<bool> {
    let dir = checked(
        context,
        "read raw directory names",
        fs::Dir::read_from(parent),
    )?;
    for (count, entry) in dir.enumerate() {
        if count >= 100_000 {
            return Err(refused(context, "directory name scan limit"));
        }
        if checked(context, "read raw directory entry", entry)?
            .file_name()
            .to_bytes()
            == name
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn binding(parent: &Directory, name: &[u8], context: &str, exact: bool) -> Result<Option<Binding>> {
    let raw = match fs::statat(
        &parent.fd,
        OsStr::from_bytes(name),
        AtFlags::SYMLINK_NOFOLLOW,
    ) {
        Ok(stat) => stat,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(refused(context, error)),
    };
    let kind = FileType::from_raw_mode(raw.st_mode);
    if (!(kind.is_file() || kind.is_symlink() || kind.is_dir()))
        || (!kind.is_dir() && raw.st_nlink != 1)
        || (kind.is_file() && raw.st_mode & 0o7000 != 0)
    {
        return Err(refused(
            context,
            "switch refuses special files and hardlinked leaves",
        ));
    }
    let id = identity(&Stat::from(raw, context)?);
    if !same_device(&id, &parent.identity()) || (exact && !exact_name(&parent.fd, name, context)?) {
        return Err(refused(
            context,
            "file uses a different spelling or filesystem",
        ));
    }
    Ok(Some(Binding {
        id,
        mode: (u64::from(raw.st_mode) & 0o777) as u32,
    }))
}

use tree::verify;

fn verify_leaf(
    parent: &Directory,
    name: &[u8],
    context: &str,
    observed: Binding,
    expected: &[u8],
    expect_symlink: bool,
) -> Result<()> {
    let named = lstat(&parent.fd, OsStr::from_bytes(name), context)?;
    let kind = FileType::from_raw_mode(named.st_mode);
    if !(if expect_symlink {
        kind.is_symlink()
    } else {
        kind.is_file()
    }) {
        return Err(refused(
            context,
            "file type has local edits; preserve your edits before switching",
        ));
    }
    if usize::try_from(named.st_size).ok() != Some(expected.len()) {
        return Err(refused(
            context,
            "file size differs; preserve your local edits before switching",
        ));
    }
    let (bytes, symlink, _, stat) = leaf(&parent.fd, name, context, expected.len())?;
    if symlink != expect_symlink
        || bytes != expected
        || observed.id != identity(&stat)
        || u64::from(observed.mode)
            != u64::from_le_bytes(stat.0[16..24].try_into().expect("mode field")) & 0o777
    {
        return Err(refused(
            context,
            "file changed or has local edits; preserve your edits before switching",
        ));
    }
    Ok(())
}
