//! A journaled single-file restore. This does not change saved source or history.
use super::*;

struct RestorePlan {
    key: String,
    worktree: i64,
    path: Vec<Vec<u8>>,
    generation: u64,
    root: Id,
    source_revision: Option<Id>,
    before: Option<Id>,
    physical: [u8; 64],
    witness: Witness,
}

impl RestorePlan {
    fn checksum(&self) -> Result<blake3::Hash> {
        let path = self.path.join(&b'/');
        let mut hash = blake3::Hasher::new();
        hash.update(b"AVCRSTR03");
        hash.update(self.key.as_bytes());
        hash.update(&self.worktree.to_le_bytes());
        hash.update(&(path.len() as u64).to_le_bytes());
        hash.update(&path);
        hash.update(&self.generation.to_le_bytes());
        hash.update(&self.root.to_bytes()?);
        for id in [self.source_revision, self.before] {
            hash.update(&[u8::from(id.is_some())]);
            if let Some(id) = id {
                hash.update(&id.to_bytes()?);
            }
        }
        hash.update(&self.physical);
        hash.update(&self.witness.encode());
        Ok(hash.finalize())
    }

    fn read(repo: &Repository, key: &str) -> Result<Option<(Self, i64)>> {
        check_key(key)?;
        let row = repo.connection.query_row(
            "SELECT path, generation, root, source_revision, before_blob, physical, witness, checksum, state
             FROM file_restores WHERE request_key = ?1 AND worktree = ?2",
            params![key, repo.worktree],
            |row| Ok((
                row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?, row.get::<_, [u8; 33]>(2)?,
                row.get::<_, Option<[u8; 33]>>(3)?, row.get::<_, Option<[u8; 33]>>(4)?,
                row.get::<_, [u8; 64]>(5)?, row.get::<_, [u8; FILE_WITNESS]>(6)?,
                row.get::<_, [u8; 32]>(7)?, row.get::<_, i64>(8)?
            )),
        ).optional()?;
        let Some((
            path,
            generation,
            root,
            source_revision,
            before,
            physical,
            witness,
            checksum,
            state,
        )) = row
        else {
            return Ok(None);
        };
        let path = path
            .split(|b| *b == b'/')
            .map(<[u8]>::to_vec)
            .collect::<Vec<_>>();
        crate::engine::validate_path(&path)?;
        let plan = Self {
            key: key.to_owned(),
            worktree: repo.worktree,
            path,
            generation: u64::try_from(generation)
                .map_err(|_| invalid("invalid restore generation"))?,
            root: Id::from_bytes(&root)?,
            source_revision: source_revision
                .as_ref()
                .map(|bytes| Id::from_bytes(bytes))
                .transpose()?,
            before: before
                .as_ref()
                .map(|bytes| Id::from_bytes(bytes))
                .transpose()?,
            physical,
            witness: Witness::decode(&witness)?,
        };
        if plan.checksum()?.as_bytes() != &checksum
            || !matches!(
                plan.root.kind,
                crate::MAP_LEAF_KIND | crate::MAP_BRANCH_KIND
            )
            || plan
                .source_revision
                .is_some_and(|id| id.kind != crate::REVISION_KIND)
            || plan.before.is_some_and(|id| id.kind != crate::BLOB_KIND)
            || plan.witness.before.is_some() != plan.before.is_some()
            || (state == 3) != plan.witness.after.is_none()
            || plan.witness.before == plan.witness.after
        {
            return Err(invalid("invalid file restore plan"));
        }
        Ok(Some((plan, state)))
    }

    fn require_basis(&self, connection: &Connection) -> Result<()> {
        let selection = selection(connection, self.worktree)?;
        if selection.generation != self.generation || selection.root != self.root {
            return Err(invalid("saved source changed during file restore"));
        }
        require_no_draft(connection, self.worktree)
    }

    fn acquire(&self, ctx: &mut Context, before: Option<(Id, Vec<u8>)>) -> Result<()> {
        let records = match before {
            Some((id, bytes)) => ctx.repo.prepare_objects(BTreeMap::from([(id, bytes)]))?,
            None => Vec::new(),
        };
        let source_revision = self.source_revision.map(|id| id.to_bytes()).transpose()?;
        let before_blob = self.before.map(|id| id.to_bytes()).transpose()?;
        ctx.guard(&ctx.repo.connection)?;
        let tx = ctx
            .repo
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_no_pending(&tx, Some(self.worktree))?;
        self.require_basis(&tx)?;
        insert_objects(&tx, records)?;
        tx.execute(
            "INSERT INTO file_restores (request_key, worktree, path, generation, root, source_revision, before_blob, physical, witness, checksum, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![self.key, self.worktree, self.path.join(&b'/'), self.generation as i64,
                self.root.to_bytes()?.as_slice(), source_revision.as_ref().map(|id| id.as_slice()),
                before_blob.as_ref().map(|id| id.as_slice()), self.physical.as_slice(),
                self.witness.encode().as_slice(), self.checksum()?.as_bytes().as_slice(),
                if self.witness.after.is_none() { 3 } else { 0 }
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn finish(&self, ctx: &mut Context, stage: Option<&Stage>) -> Result<()> {
        let tx = ctx
            .repo
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        guard(
            &ctx.workspace,
            &ctx.directory,
            &ctx.primary,
            ctx.database,
            &tx,
            self.worktree,
        )?;
        let state = if let Some(stage) = stage {
            ctx.workspace.guard_stage(stage)?;
            1
        } else {
            2
        };
        self.require_basis(&tx)?;
        if tx.execute(
            "UPDATE file_restores SET state = ?1 WHERE request_key = ?2 AND state = 0 AND checksum = ?3",
            params![state, self.key, self.checksum()?.as_bytes().as_slice()],
        )? != 1 {
            return Err(invalid("file restore lease changed"));
        }
        tx.commit()?;
        Ok(())
    }

    fn pending(ctx: &Context) -> Result<Self> {
        let key: String = ctx
            .repo
            .connection
            .query_row(
                "SELECT request_key FROM file_restores WHERE worktree = ?1 AND state = 0",
                [ctx.repo.worktree],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| invalid("no pending file restore in this directory"))?;
        let (plan, state) =
            Self::read(&ctx.repo, &key)?.ok_or_else(|| invalid("missing file restore plan"))?;
        if state != 0 || &plan.physical[..48] != ctx.physical_scope().as_flattened() {
            return Err(invalid(
                "file restore belongs to a different physical worktree or store",
            ));
        }
        plan.require_basis(&ctx.repo.connection)?;
        durability_fence(&ctx.repo.connection)?;
        Ok(plan)
    }
}

fn stage_name(key: &str) -> String {
    format!("restore-{key}")
}

fn source_root(repo: &Repository, saved_root: Id, revision: Option<Id>) -> Result<Id> {
    match revision {
        Some(id) => Ok(repo.revision(id)?.root),
        None => Ok(saved_root),
    }
}

fn load_file(repo: &Repository, root: Id, path: &[Vec<u8>]) -> Result<(Engine, Entry)> {
    let mut statement = repo
        .connection
        .prepare("SELECT length, payload FROM objects WHERE id = ?1")?;
    let after = crate::engine::read_path_scoped(root, path, |id| {
        query_payload(&mut statement, id, |bytes| {
            Ok(crate::engine::decode_path_node(id, bytes)?)
        })?
        .ok_or(Error::MissingObject(id))
    })?;
    let Entry::File { blob, .. } = after else {
        return Err(invalid(
            "file restore requires a regular file in the chosen source",
        ));
    };
    // The scratch Engine holds only concrete blobs, never partial Map roots.
    let mut engine = Engine::new();
    let bytes = query_payload(&mut statement, blob, |bytes| Ok(bytes.to_vec()))?
        .ok_or(Error::MissingObject(blob))?;
    if engine.blob(bytes)? != blob {
        return Err(invalid("file restore source blob hash mismatch"));
    }
    Ok((engine, after))
}

pub(in crate::repository::branch_switch) fn start(
    project: &Path,
    path: &[Vec<u8>],
    revision: Option<Id>,
    key: &str,
) -> Result<bool> {
    check_key(key)?;
    if path.is_empty() {
        return Err(invalid("file restore requires a nonempty path"));
    }
    crate::engine::validate_path(path)?;
    let mut ctx = Context::open(project)?;
    if let Some((prior, state)) = RestorePlan::read(&ctx.repo, key)? {
        if prior.path != path || prior.source_revision != revision {
            return Err(Error::RequestKeyReuse(key.to_owned()));
        }
        durability_fence(&ctx.repo.connection)?;
        return match state {
            1 => Ok(true),
            3 => Ok(false),
            0 => Err(Error::RestorePending),
            _ => Err(invalid("file restore was aborted; use a new request key")),
        };
    }
    let prepared = prepare(&mut ctx, path, revision, key)?;
    if let Some(stage) = &prepared.stage {
        apply(
            &mut ctx,
            &prepared.plan,
            stage,
            &prepared.engine,
            prepared.before,
            prepared.after,
        )?;
        Ok(true)
    } else {
        Ok(false)
    }
}

struct PreparedRestore {
    plan: RestorePlan,
    stage: Option<Stage>,
    engine: Engine,
    before: Entry,
    after: Entry,
}

fn prepare(
    ctx: &mut Context,
    path: &[Vec<u8>],
    revision: Option<Id>,
    key: &str,
) -> Result<PreparedRestore> {
    require_no_pending(&ctx.repo.connection, Some(ctx.repo.worktree))?;
    require_no_draft(&ctx.repo.connection, ctx.repo.worktree)?;
    let selection = ctx.repo.status()?;
    let root = source_root(&ctx.repo, selection.root, revision)?;
    let (mut engine, after) = load_file(&ctx.repo, root, path)?;
    let dest = ctx.workspace.destination(path)?;
    let (before, before_binding, before_object) = match dest.snapshot_file()? {
        Some((binding, bytes)) => {
            let blob = engine.blob(bytes.clone())?;
            let entry = Entry::File {
                blob,
                executable: binding.mode & 0o100 != 0,
            };
            dest.verify(binding, &engine, &entry)?;
            (entry, Some(binding), Some((blob, bytes)))
        }
        None => {
            if !path.last().expect("validated path").is_ascii() {
                return Err(invalid(
                    "restore cannot safely create a file with this spelling",
                ));
            }
            (Entry::Absent, None, None)
        }
    };
    let mut physical = [0; 64];
    physical[..48].copy_from_slice(ctx.physical_scope().as_flattened());
    let (stage, after_binding) = if before == after {
        (None, None)
    } else {
        dest.sync_parent()?;
        let stage = ctx.workspace.create_stage(&stage_name(key))?;
        let exec = matches!(
            after,
            Entry::File {
                executable: true,
                ..
            }
        );
        let after_binding =
            stage.write_entry("0", &engine, &after, staged_mode(before_binding, exec))?;
        stage.write(
            "paths.txt",
            format!("File restore {key}\n\n0: {}\n", display_path(path)).as_bytes(),
            0o600,
        )?;
        ctx.workspace.sync_stage(&stage)?;
        physical = ctx.physical(&stage);
        (Some(stage), Some(after_binding))
    };
    let plan = RestorePlan {
        key: key.to_owned(),
        worktree: ctx.repo.worktree,
        path: path.to_vec(),
        generation: selection.generation,
        root: selection.root,
        source_revision: revision,
        before: before_object.as_ref().map(|(id, _)| *id),
        physical,
        witness: Witness {
            parent: dest.parent_id(),
            before: before_binding,
            after: after_binding,
        },
    };
    plan.acquire(ctx, before_object)?;
    Ok(PreparedRestore {
        plan,
        stage,
        engine,
        before,
        after,
    })
}

fn apply(
    ctx: &mut Context,
    plan: &RestorePlan,
    stage: &Stage,
    engine: &Engine,
    before: Entry,
    after: Entry,
) -> Result<()> {
    let change = Difference {
        path: plan.path.clone(),
        before,
        after,
    };
    let dest = ctx.workspace.destination(&plan.path)?;
    if !orientation(&dest, stage, "0", &plan.witness, engine, &change)? {
        ctx.guard(&ctx.repo.connection)?;
        dest.effect(stage, "0", plan.witness.before.is_some(), true)?;
    }
    dest.sync(stage)?;
    if !orientation(&dest, stage, "0", &plan.witness, engine, &change)? {
        return Err(invalid("file restore did not reach the planned state"));
    }
    plan.finish(ctx, Some(stage))
}

pub(in crate::repository::branch_switch) fn resume(project: &Path) -> Result<String> {
    let mut ctx = Context::open(project)?;
    let plan = RestorePlan::pending(&ctx)?;
    let stage = ctx.workspace.open_stage(&stage_name(&plan.key))?;
    if ctx.physical(&stage) != plan.physical {
        return Err(invalid("file restore escrow was replaced"));
    }
    let root = source_root(&ctx.repo, plan.root, plan.source_revision)?;
    let (mut engine, after) = load_file(&ctx.repo, root, &plan.path)?;
    let before = if let Some(id) = plan.before {
        let blob = engine.blob(ctx.repo.read_object(id)?)?;
        if blob != id {
            return Err(invalid("invalid retained file restore bytes"));
        }
        Entry::File {
            blob,
            executable: plan.witness.before.expect("checked witness").mode & 0o100 != 0,
        }
    } else {
        Entry::Absent
    };
    apply(&mut ctx, &plan, &stage, &engine, before, after)?;
    Ok(plan.key)
}

pub(in crate::repository::branch_switch) fn abort(project: &Path) -> Result<String> {
    let mut ctx = Context::open(project)?;
    let plan = RestorePlan::pending(&ctx)?;
    plan.finish(&mut ctx, None)?;
    Ok(plan.key)
}

pub(in crate::repository::branch_switch) fn before(
    repo: &Repository,
    key: &str,
) -> Result<Option<Vec<u8>>> {
    let (plan, _) = RestorePlan::read(repo, key)?
        .ok_or_else(|| invalid("no such file restore in this worktree"))?;
    let bytes = plan.before.map(|id| repo.read_object(id)).transpose()?;
    durability_fence(&repo.connection)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, process::Command};

    const KEY: &str = "local-00000000000000000000000000001000";

    #[test]
    fn exit_file_restore_child() {
        let Some(worktree) = std::env::var_os("AVC_RESTORE_TEST_WORKTREE") else {
            return;
        };
        let root = Path::new(&worktree);
        let mut ctx = Context::open(root).unwrap();
        let revision = std::env::var("AVC_RESTORE_TEST_REVISION")
            .ok()
            .map(|id| id.parse().unwrap());
        let prepared = prepare(&mut ctx, &[b"file".to_vec()], revision, KEY).unwrap();
        let action = std::env::var("AVC_RESTORE_TEST_EFFECT").unwrap();
        if action != "stage" {
            let dest = ctx.workspace.destination(&prepared.plan.path).unwrap();
            let stage = prepared.stage.as_ref().unwrap();
            let before = prepared.plan.witness.before.is_some();
            if action == "raced-create" {
                assert!(!before);
                // Model a new file arriving after the last pre-effect lookup.
                // Even identical contents are not the inode authorized by the plan.
                fs::write(root.join("file"), b"saved").unwrap();
                assert!(dest.effect(stage, "0", false, true).is_err());
            } else {
                dest.effect(stage, "0", before, true).unwrap();
            }
        }
        // No Rust drops, directory sync, post-effect check or result update.
        std::process::exit(86);
    }

    fn interrupt(root: &Path, action: &str, revision: Option<Id>) {
        let mut child = Command::new(std::env::current_exe().unwrap());
        if let Some(id) = revision {
            child.env("AVC_RESTORE_TEST_REVISION", id.to_string());
        }
        let status = child
            .args([
                "--exact",
                "repository::branch_switch::unix::restore::tests::exit_file_restore_child",
            ])
            .env("AVC_RESTORE_TEST_WORKTREE", root)
            .env("AVC_RESTORE_TEST_EFFECT", action)
            .output()
            .unwrap();
        assert_eq!(status.status.code(), Some(86), "{status:?}");
    }

    #[test]
    fn restore_missing_file_recovers_both_orientations_and_never_replaces_a_creation() {
        for action in ["stage", "install", "raced-create"] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let file = root.join("file");
            fs::write(&file, b"saved").unwrap();
            let mut repo = Repository::init(&root).unwrap();
            let scope = CaptureScope::new(&root, vec![vec![b"file".to_vec()]]).unwrap();
            let saved = repo.capture(&scope, 0, "capture").unwrap().after;
            fs::remove_file(&file).unwrap();
            interrupt(&root, action, None);
            let slot = root.join(".avc").join(stage_name(KEY)).join("0");
            assert_eq!(repo.file_before_restore(KEY).unwrap(), None);
            assert_eq!(file.exists(), action != "stage");
            if action == "raced-create" {
                assert!(Repository::resume_file_restore(&root).is_err());
                assert_eq!(fs::read(&slot).unwrap(), b"saved");
                assert_ne!(
                    std::os::unix::fs::MetadataExt::ino(&fs::metadata(&slot).unwrap()),
                    std::os::unix::fs::MetadataExt::ino(&fs::metadata(&file).unwrap())
                );
                assert_eq!(Repository::abort_file_restore(&root).unwrap(), KEY);
                assert!(slot.exists());
            } else {
                assert_eq!(Repository::resume_file_restore(&root).unwrap(), KEY);
                assert!(!slot.exists());
            }
            assert_eq!(fs::read(&file).unwrap(), b"saved");
            assert_eq!(repo.status().unwrap(), saved);
        }
    }

    #[test]
    fn historical_restore_resumes_the_pinned_source_instead_of_the_saved_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let file = root.join("file");
        fs::write(&file, b"historical").unwrap();
        let mut repo = Repository::init(&root).unwrap();
        let scope = CaptureScope::new(&root, vec![vec![b"file".to_vec()]]).unwrap();
        let old = repo
            .commit_worktree(&scope, "Ada", "first", 0, "commit")
            .unwrap()
            .after;
        fs::write(&file, b"saved draft").unwrap();
        let saved = repo
            .capture(&scope, old.generation, "capture")
            .unwrap()
            .after;
        fs::write(&file, b"live").unwrap();
        interrupt(&root, "stage", old.revision);
        assert_eq!(fs::read(&file).unwrap(), b"live");
        assert_eq!(Repository::resume_file_restore(&root).unwrap(), KEY);
        assert_eq!(fs::read(&file).unwrap(), b"historical");
        assert_eq!(repo.status().unwrap(), saved);
    }

    #[test]
    fn process_exit_preserves_both_versions_and_exact_resume() {
        for point in ["staged", "exchanged", "raced-save"] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let file = root.join("file");
            fs::write(&file, b"saved").unwrap();
            let mut repo = Repository::init(&root).unwrap();
            let scope = CaptureScope::new(&root, vec![vec![b"file".to_vec()]]).unwrap();
            let saved = repo.capture(&scope, 0, "capture").unwrap().after;
            fs::write(&file, b"live before").unwrap();
            let mut editor = fs::OpenOptions::new().append(true).open(&file).unwrap();
            interrupt(
                &root,
                if point == "staged" {
                    "stage"
                } else {
                    "install"
                },
                None,
            );
            let inspection = StatusInspection::open(&root).unwrap();
            assert_eq!(inspection.pending_file_restore(), Some(KEY));
            assert!(inspection.pending_switch().is_none());
            assert_eq!(
                repo.file_before_restore(KEY).unwrap().as_deref(),
                Some(b"live before".as_slice())
            );
            assert!(matches!(
                repo.capture(&scope, saved.generation, "blocked"),
                Err(Error::RestorePending)
            ));
            let backup = root.join("recovery.sqlite");
            assert!(matches!(
                Repository::backup_to(&root, &backup),
                Err(Error::RestorePending)
            ));
            assert!(!backup.exists());
            // A later write through the editor's old descriptor must not be
            // discarded by resume or abort, even after the path was exchanged.
            if point == "raced-save" {
                editor.write_all(b" later editor save").unwrap();
                editor.sync_all().unwrap();
                assert!(Repository::resume_file_restore(&root).is_err());
                assert_eq!(Repository::abort_file_restore(&root).unwrap(), KEY);
                assert_eq!(
                    fs::read(root.join(".avc").join(stage_name(KEY)).join("0")).unwrap(),
                    b"live before later editor save"
                );
            } else {
                assert_eq!(Repository::resume_file_restore(&root).unwrap(), KEY);
                assert_eq!(
                    fs::read(root.join(".avc").join(stage_name(KEY)).join("0")).unwrap(),
                    b"live before"
                );
            }
            assert_eq!(fs::read(&file).unwrap(), b"saved");
            assert_eq!(
                repo.file_before_restore(KEY).unwrap().as_deref(),
                Some(b"live before".as_slice())
            );
            assert_eq!(repo.status().unwrap(), saved);
            assert!(Repository::pending_file_restore(&root).unwrap().is_none());
            assert_eq!(inspection.pending_file_restore(), Some(KEY));
            assert_eq!(inspection.report(None).unwrap().selected, saved);
            if point == "raced-save" {
                Repository::backup_to(&root, &backup).unwrap();
                let recovered = root.join("recovered");
                Repository::restore_backup(&backup, &recovered).unwrap();
                assert_eq!(
                    Repository::open(&recovered)
                        .unwrap()
                        .file_before_restore(KEY)
                        .unwrap()
                        .as_deref(),
                    Some(b"live before".as_slice())
                );
                assert!(!recovered.join("file").exists());
            }
        }
    }
}
