//! A fresh linked working directory owns a selection, not a second store.
use super::*;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::{
    ffi::OsStr,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Component,
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
const LINK_MAGIC: &[u8; 8] = b"AVCLNK01";
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_PATH: usize = 65_536;

pub(super) struct OpenTarget {
    pub(super) primary: PathBuf,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    link: Option<Link>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Link {
    token: [u8; 16],
    project: PathBuf,
    directory: [u8; 16],
    database: [u8; 16],
}

impl OpenTarget {
    pub(super) fn resolve(project: &Path) -> Result<Self> {
        let admin = project.join(".avc");
        require_directory(&admin)?;
        let marker = admin.join("link");
        match fs::symlink_metadata(&marker) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self {
                primary: project.to_owned(),
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                link: None,
            }),
            Err(error) => Err(error.into()),
            Ok(_) => Self::linked(project, &marker),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn linked(project: &Path, marker: &Path) -> Result<Self> {
        require_absent(&project.join(".avc/store.sqlite"))?;
        require_file(marker)?;
        let mut bytes = Vec::new();
        File::open(marker)?
            .take((24 + MAX_PATH + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() <= 24 || bytes.len() > 24 + MAX_PATH || &bytes[..8] != LINK_MAGIC {
            return Err(invalid("invalid AVC worktree link"));
        }
        let primary = PathBuf::from(OsStr::from_bytes(&bytes[24..]));
        if !primary.is_absolute() || primary.canonicalize()? != primary {
            return Err(invalid(
                "worktree link needs the original primary project path",
            ));
        }
        require_directory(&primary.join(".avc"))?;
        require_absent(&primary.join(".avc/link"))?;
        let project = project.canonicalize()?;
        let directory = identity(&fs::metadata(&project)?);
        let database = database_identity(&primary)?;
        Ok(Self {
            primary,
            link: Some(Link {
                token: bytes[8..24].try_into().expect("checked link prefix"),
                project,
                directory,
                database,
            }),
        })
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn linked(_: &Path, _: &Path) -> Result<Self> {
        Err(invalid("linked worktrees require Linux or macOS"))
    }

    pub(super) fn worktree(&self, _connection: &Connection) -> Result<i64> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(link) = &self.link {
            return _connection.query_row(
                "SELECT worktree FROM worktrees WHERE token = ?1 AND project = ?2 AND directory = ?3 AND database_file = ?4",
                params![link.token.as_slice(), link.project.as_os_str().as_bytes(), link.directory.as_slice(), link.database.as_slice()],
                |row| row.get(0),
            ).optional()?.ok_or_else(|| invalid("worktree link is not registered at this directory and store"));
        }
        Ok(PRIMARY_WORKTREE)
    }

    // If a creator died after publication but before syncing the parent edge,
    // finish that phase before allowing this worktree to acknowledge changes.
    pub(super) fn sync_link_installation(&self) -> Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(link) = &self.link {
            sync_directory(parent(&link.project))?;
        }
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn identity(metadata: &fs::Metadata) -> [u8; 16] {
    let mut result = [0; 16];
    result[..8].copy_from_slice(&metadata.dev().to_le_bytes());
    result[8..].copy_from_slice(&metadata.ino().to_le_bytes());
    result
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn database_identity(primary: &Path) -> Result<[u8; 16]> {
    let database = fs::symlink_metadata(primary.join(".avc/store.sqlite"))?;
    if !database.is_file() {
        return Err(invalid("expected a primary AVC store, not a link"));
    }
    Ok(identity(&database))
}

impl Repository {
    /// Create a detached working directory at an exact authored revision. Share
    /// the existing store and named refs, but not the source worktree's selection.
    /// No existing filesystem entry is replaced. Linux/macOS only.
    pub fn add_worktree(
        source: &Path,
        revision: Option<Id>,
        destination: &Path,
    ) -> Result<Selection> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return add(source, Start::Revision(revision), destination)?.selection();
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (source, revision, destination);
            Err(invalid("linked worktrees require Linux or macOS"))
        }
    }

    /// Open a frozen branch in a fresh directory. Publish the directory
    /// before attaching, so interrupted creation cannot strand a branch.
    pub fn add_branch_worktree(
        source: &Path,
        name: &BranchName,
        destination: &Path,
        request_key: &str,
    ) -> Result<Selection> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return add(source, Start::Branch(name, request_key), destination)?.selection();
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (source, name, destination, request_key);
            Err(invalid("linked worktrees require Linux or macOS"))
        }
    }

    /// Advance an attached branch to a proven Git descendant in a fresh worktree.
    /// Replay retains change identities; merge retains the original native history.
    /// The remote and old worktree files stay unchanged.
    pub fn update_git_worktree(
        source: &Path,
        upstream: &RefName,
        destination: &Path,
        request_key: &str,
        https: &crate::git::GitHttpsOptions,
        mode: GitUpdateMode<'_>,
    ) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let argument = std::path::absolute(destination)?;
            if argument.as_os_str().as_bytes().len() > MAX_PATH
                || argument.as_os_str().as_bytes().contains(&0)
            {
                return Err(invalid("invalid Git update destination argument"));
            }
            match add(
                source,
                Start::Update {
                    upstream,
                    request_key,
                    https,
                    mode,
                },
                &argument,
            )? {
                Added::Update(receipt) => Ok(*receipt),
                Added::Selection(_) => Err(invalid("missing Git branch update receipt")),
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (source, upstream, destination, request_key, https, mode);
            Err(invalid("linked worktrees require Linux or macOS"))
        }
    }

    /// Locate an attached branch by its registered directory and store identity.
    /// This is a read-only observation, not a lease on the returned path.
    pub fn branch_path(source: &Path, name: &BranchName) -> Result<PathBuf> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return branch_path(source, name);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let repo = Self::open_for_inspection(source)?;
            if repo.branch_context()?.1.as_ref() != Some(name) {
                return Err(invalid("branch is not attached"));
            }
            Ok(source.canonicalize()?)
        }
    }

    /// Freeze a branch whose linked worktree can no longer open this store.
    /// Run from the primary project; never remove or rewrite any working files.
    pub fn release_lost_branch(
        primary: &Path,
        name: &BranchName,
        request_key: &str,
    ) -> Result<SelectionReceipt> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return release_lost(primary, name, request_key);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (primary, name, request_key);
            Err(invalid("linked worktrees require Linux or macOS"))
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn branch_path(source: &Path, name: &BranchName) -> Result<PathBuf> {
    let source = source.canonicalize()?;
    let target = OpenTarget::resolve(&source)?;
    let database = database_identity(&target.primary)?;
    let connection = open_existing(&target.primary, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    configure_bounds(&connection)?;
    require_live_format(&connection)?;
    target.worktree(&connection)?;
    let tx = connection.unchecked_transaction()?;
    let (owner, path): (Option<i64>, Option<Vec<u8>>) = tx
        .query_row(
            "SELECT b.worktree, w.project FROM branches b LEFT JOIN worktrees w ON w.worktree = b.worktree
             WHERE b.name = ?1",
            [name.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or_else(|| invalid("unknown branch"))?;
    let owner = owner
        .ok_or_else(|| invalid("branch is not attached; open it with worktree add --branch"))?;
    if selection(&tx, owner)?.revision.is_none() {
        return Err(invalid("attached branch has no authored revision"));
    }
    let path = match (owner, path) {
        (PRIMARY_WORKTREE, None) => target.primary.clone(),
        (owner, Some(bytes)) if owner > PRIMARY_WORKTREE => {
            let path = PathBuf::from(OsStr::from_bytes(&bytes));
            if !path.is_absolute() || path.canonicalize().ok().as_ref() != Some(&path) {
                return Err(invalid("branch's registered directory is missing or moved"));
            }
            path
        }
        _ => return Err(invalid("invalid branch worktree registration")),
    };
    // Reopen the visible marker, not merely the recorded path. A copied,
    // replaced or redirected directory must not be returned as this branch.
    let result = OpenTarget::resolve(&path)?;
    if result.primary != target.primary
        || result.worktree(&tx)? != owner
        || database_identity(&target.primary)? != database
    {
        return Err(invalid(
            "branch directory no longer names its registered worktree and store",
        ));
    }
    tx.commit()?;
    Ok(path)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn release_lost(primary: &Path, name: &BranchName, request_key: &str) -> Result<SelectionReceipt> {
    let repo = Repository::open(primary)?;
    if repo.worktree != PRIMARY_WORKTREE {
        return Err(invalid("release a lost branch from the primary project"));
    }
    // One snapshot binds this branch to an exact owner and generation; a
    // concurrent commit or attachment transition invalidates the detach CAS.
    let (owner, generation, project, directory, database) = repo
        .connection
        .query_row(
            "SELECT w.worktree, s.generation, w.project, w.directory, w.database_file
         FROM branches b JOIN worktrees w ON w.worktree = b.worktree
                         JOIN selection s ON s.worktree = w.worktree
         WHERE b.name = ?1 AND w.worktree != ?2",
            params![name.as_str(), PRIMARY_WORKTREE],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, [u8; 16]>(3)?,
                    row.get::<_, [u8; 16]>(4)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| invalid("branch is not attached to a linked worktree"))?;
    let project = Path::new(OsStr::from_bytes(&project));
    if !project.is_absolute() {
        return Err(invalid(
            "linked worktree registration needs an absolute path",
        ));
    }
    if database == database_identity(primary)? && same_directory_with_marker(project, directory)? {
        return Err(invalid(
            "linked directory is still present; detach the branch there",
        ));
    }
    let generation = u64::try_from(generation).map_err(|_| invalid("negative generation"))?;
    let mut owner = Repository {
        connection: repo.connection,
        worktree: owner,
    };
    check_request_key(request_key)?;
    owner.publish(
        generation,
        request_key,
        Vec::new(),
        Mutation::Branch {
            action: BranchAction::Detach,
            name,
            lost: true,
        },
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn same_directory_with_marker(project: &Path, directory: [u8; 16]) -> Result<bool> {
    match fs::symlink_metadata(project) {
        Ok(metadata) if metadata.is_dir() && identity(&metadata) == directory => {
            match fs::symlink_metadata(project.join(".avc/link")) {
                Ok(_) => Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error.into()),
            }
        }
        Ok(_) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
enum Start<'a> {
    Revision(Option<Id>),
    Branch(&'a BranchName, &'a str),
    Update {
        upstream: &'a RefName,
        request_key: &'a str,
        https: &'a crate::git::GitHttpsOptions,
        mode: GitUpdateMode<'a>,
    },
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
enum Added {
    Selection(Selection),
    Update(Box<SelectionReceipt>),
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Added {
    fn selection(self) -> Result<Selection> {
        match self {
            Self::Selection(selection) => Ok(selection),
            Self::Update(_) => Err(invalid("unexpected Git branch update receipt")),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn worktree_path(path: &Path) -> Result<(&OsStr, PathBuf)> {
    let Some(Component::Normal(name)) = path.components().next_back() else {
        return Err(invalid("worktree destination must name a fresh directory"));
    };
    Ok((name, parent(path).canonicalize()?.join(name)))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn add(source: &Path, start: Start<'_>, destination: &Path) -> Result<Added> {
    let mut target = OpenTarget::resolve(&source.canonicalize()?)?;
    target.primary = target.primary.canonicalize()?;
    let primary = target.primary.clone();
    let database = database_identity(&primary)?;
    let mut repo = Repository::open_target(target)?;
    if database_identity(&primary)? != database {
        return Err(invalid("primary AVC store changed while opening it"));
    }
    if let Start::Update {
        upstream,
        request_key,
        mode,
        ..
    } = start
    {
        let replay = |repo: &Repository| {
            git_update::PreparedUpdate::replay(repo, upstream, request_key, destination, mode)
                .map(|result| result.map(|receipt| Added::Update(Box::new(receipt))))
        };
        if let Some(prior) = replay(&repo)? {
            return Ok(prior);
        }
        return match install(&mut repo, &primary, database, start, destination) {
            Ok(added) => Ok(added),
            // Recovery must use the original open store and must not require
            // the destination parent, live destination, or remote to exist.
            Err(error) => replay(&repo)?.ok_or(error),
        };
    }
    install(&mut repo, &primary, database, start, destination)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn install(
    repo: &mut Repository,
    primary: &Path,
    database: [u8; 16],
    start: Start<'_>,
    destination: &Path,
) -> Result<Added> {
    use rustix::fs::{RenameFlags, renameat_with};

    let argument = destination;
    let (name, destination) = worktree_path(argument)?;
    let parent = parent(&destination);
    require_absent(&destination)?;
    for ancestor in parent.ancestors() {
        match fs::symlink_metadata(ancestor.join(".avc")) {
            Ok(_) => {
                return Err(invalid(
                    "worktree destination must be outside existing AVC projects",
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let destination_bytes = destination.as_os_str().as_bytes();
    let primary_bytes = primary.as_os_str().as_bytes();
    if primary_bytes.len() > MAX_PATH || destination_bytes.len() > MAX_PATH {
        return Err(Error::Limit("worktree path bytes"));
    }
    let parent_fd = File::open(parent)?;
    let mut update = None;
    let revision = match start {
        Start::Revision(Some(id)) => id,
        Start::Revision(None) => repo
            .status()?
            .revision
            .ok_or_else(|| invalid("worktree add needs an authored revision"))?,
        Start::Branch(name, request_key) => {
            check_request_key(request_key)?;
            repo.frozen_branch_tip(name)?
        }
        Start::Update {
            upstream,
            request_key,
            https,
            mode,
        } => {
            let prepared = git_update::PreparedUpdate::prepare(
                repo,
                upstream,
                request_key,
                https,
                argument,
                mode,
            )?;
            let revision = prepared.revision;
            update = Some(prepared);
            revision
        }
    };
    let staging = tempfile::Builder::new()
        .prefix(".avc-worktree-")
        .tempdir_in(parent)?;
    let stage_fd = File::open(staging.path())?;
    let name_in_stage = std::ffi::OsStr::new("project");
    let root = if let Some(update) = &mut update {
        let engine = update.load_source(repo)?;
        crate::materialize::restore_at(&engine, update.root, &stage_fd, name_in_stage, limits())
            .map_err(Error::Materialize)?;
        update.root
    } else {
        let root = repo.revision(revision)?.root;
        super::retained_materialize::restore_retained_at(repo, root, &stage_fd, name_in_stage)?;
        root
    };
    let project = staging.path().join(name_in_stage);
    check_administration_names(&project)?;
    let directory = identity(&fs::metadata(&project)?);
    let admin = project.join(".avc");
    fs::create_dir(&admin)?;
    let token: Vec<u8> = repo
        .connection
        .query_row("SELECT randomblob(16)", [], |row| row.get(0))?;
    {
        let mut marker = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(admin.join("link"))?;
        marker.write_all(LINK_MAGIC)?;
        marker.write_all(&token)?;
        marker.write_all(primary_bytes)?;
        sync_file(&marker)?;
    }
    sync_directory(&admin)?;
    sync_directory(&project)?;
    stage_fd.sync_all()?;

    // Registration is durable before the user-visible directory can exist.
    // An interrupted or contended publication can strand a detached row; only
    // its exact path, directory identity and marker can use it. It owns no branch.
    let tx = repo
        .connection
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    if database_identity(primary)? != database {
        return Err(invalid(
            "primary AVC store changed before worktree registration",
        ));
    }
    if let Some(update) = &mut update {
        update.install_objects(&tx)?;
    }
    tx.execute(
        "INSERT INTO worktrees (token, project, directory, database_file) VALUES (?1, ?2, ?3, ?4)",
        params![
            &token,
            destination_bytes,
            directory.as_slice(),
            database.as_slice()
        ],
    )?;
    let worktree = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO selection VALUES (?1, ?2, 0, ?3)",
        params![
            worktree,
            root.to_bytes()?.as_slice(),
            revision.to_bytes()?.as_slice()
        ],
    )?;
    tx.commit()?;
    durability_fence(&repo.connection)?;

    renameat_with(
        &stage_fd,
        "project",
        &parent_fd,
        name,
        RenameFlags::NOREPLACE,
    )
    .map_err(|error| rename_error(&destination, error))?;
    stage_fd.sync_all()?;
    staging.close()?;
    parent_fd.sync_all()?;
    if let Start::Branch(name, key) = start {
        // Use the registration we just created, not whatever might now be
        // named by the path. Attach rechecks the frozen tip and owner, and
        // refuses if another process advanced this worktree's generation.
        repo.worktree = worktree;
        return repo
            .change_branch(BranchAction::Attach, name, 0, key)
            .map(|receipt| Added::Selection(receipt.after))
            .map_err(|error| Error::WorktreeAttach {
                path: destination,
                error: Box::new(error),
            });
    }
    let initial = Selection {
        root,
        revision: Some(revision),
        generation: 0,
    };
    if let Some(update) = update {
        return update
            .finish(repo, worktree, initial, &destination, primary, database)
            .map(|receipt| Added::Update(Box::new(receipt)))
            .map_err(|error| Error::WorktreeAttach {
                path: destination,
                error: Box::new(error),
            });
    }
    Ok(Added::Selection(initial))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn check_administration_names(project: &Path) -> Result<()> {
    for entry in fs::read_dir(project)? {
        if crate::capture::administrative(entry?.file_name().as_encoded_bytes()) {
            return Err(invalid(
                "source contains top-level .avc or .git administration content",
            ));
        }
    }
    // Also rule out a filesystem alias not covered by the ASCII name check.
    require_absent(&project.join(".git"))?;
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn rename_error(destination: &Path, error: rustix::io::Errno) -> Error {
    if matches!(
        error,
        rustix::io::Errno::EXIST | rustix::io::Errno::NOTEMPTY
    ) {
        Error::AlreadyExists(destination.to_owned())
    } else {
        Error::Io(error.into())
    }
}
