use super::*;

fn stage(bytes: &[u8]) -> File {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(bytes).unwrap();
    file
}

#[test]
fn verified_publish_and_receipt_are_one_transaction() {
    let base = tempfile::tempdir().unwrap();
    let receiver = tempfile::tempdir().unwrap();
    let mut sender = Repository::init(base.path()).unwrap();
    let mut holder = Repository::init(receiver.path()).unwrap();
    let revision = sender
        .commit("Ada", "authored", 0, "commit")
        .unwrap()
        .after
        .revision
        .unwrap();
    let mut archive = Vec::new();
    sender.export_history(&mut archive).unwrap();
    let name = "main".parse().unwrap();
    let request = Publication {
        principal: &[1; 32],
        key: "publish",
        name: &name,
        revision,
        expected: None,
    };
    let untouched = holder.status().unwrap();
    holder.connection.execute_batch("CREATE TEMP TRIGGER fail_ack BEFORE INSERT ON native_publications BEGIN SELECT RAISE(ABORT, 'denied durable result'); END;").unwrap();
    let error = holder
        .receive_publication(stage(&archive), &request, Format::History)
        .unwrap_err();
    assert!(
        error.to_string().contains("denied durable result"),
        "{error}"
    );
    assert!(holder.reference(&name).unwrap().is_none());
    assert!(holder.revision(revision).is_err());
    assert_eq!(
        holder
            .publication_status(request.principal, request.key)
            .unwrap(),
        None
    );
    holder
        .connection
        .execute_batch("DROP TRIGGER fail_ack")
        .unwrap();
    holder
        .receive_publication(stage(&archive), &request, Format::History)
        .unwrap();
    // A caller that did not retain the publish response can recover it after
    // reopening, without either the archive or the original lease being live.
    drop(holder);
    let mut holder = Repository::open(receiver.path()).unwrap();
    let accepted = match holder
        .publication_status(request.principal, request.key)
        .unwrap()
        .unwrap()
    {
        Outcome::Published(receipt) => receipt,
        _ => panic!("expected accepted result"),
    };
    assert_eq!(
        (accepted.after.revision, accepted.after.generation),
        (revision, 1)
    );
    assert_eq!(holder.status().unwrap(), untouched);
    let mut damaged = archive.clone();
    damaged.pop();
    assert!(
        holder
            .receive_publication(stage(&damaged), &request, Format::History)
            .is_err()
    );
    assert_eq!(
        holder
            .receive_publication(stage(&archive), &request, Format::History)
            .unwrap(),
        Outcome::Published(accepted.clone())
    );
    assert_eq!(holder.reference(&name).unwrap(), Some(accepted.after));
}

#[test]
fn uploaded_duplicates_cannot_repair_a_damaged_retained_tip() {
    let base = tempfile::tempdir().unwrap();
    let receiver = tempfile::tempdir().unwrap();
    let path = base.path().canonicalize().unwrap();
    fs::write(path.join("source"), b"retained source").unwrap();
    let scope = CaptureScope::recursive(&path, vec![vec![b"source".to_vec()]]).unwrap();
    let mut sender = Repository::init(&path).unwrap();
    let selected = sender.capture(&scope, 0, "capture").unwrap().after;
    let mut authored = sender
        .commit("Ada", "authored", selected.generation, "commit")
        .unwrap()
        .after;
    let name = "main".parse().unwrap();
    let mut request = Publication {
        principal: &[1; 32],
        key: "first",
        name: &name,
        revision: authored.revision.unwrap(),
        expected: None,
    };
    let mut holder = Repository::init(receiver.path()).unwrap();
    let mut archive = Vec::new();
    sender.export_history(&mut archive).unwrap();
    assert!(matches!(
        holder
            .receive_publication(stage(&archive), &request, Format::History)
            .unwrap(),
        Outcome::Published(_)
    ));
    let tip = holder.reference(&name).unwrap();
    holder
        .connection
        .execute_batch("DROP TRIGGER objects_no_delete")
        .unwrap();
    let blob = Id::hash(crate::BLOB_KIND, b"retained source").unwrap();
    holder
        .connection
        .execute(
            "DELETE FROM objects WHERE id = ?1",
            [blob.to_bytes().unwrap().as_slice()],
        )
        .unwrap();
    authored = sender
        .commit("Ada", "child", authored.generation, "child")
        .unwrap()
        .after;
    request.revision = authored.revision.unwrap();
    request.expected = tip;
    request.key = "second";
    archive.clear();
    sender.export_history(&mut archive).unwrap();
    assert!(
        matches!(holder.receive_publication(stage(&archive), &request, Format::History), Err(Error::MissingObject(id)) if id == blob)
    );
    assert!(holder.revision(request.revision).is_err());
    assert_eq!(holder.reference(&name).unwrap(), tip);
    assert_eq!(
        holder
            .publication_status(request.principal, request.key)
            .unwrap(),
        None
    );
}
