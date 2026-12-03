use super::*;
use std::os::unix::fs::MetadataExt;

fn archive() -> (Vec<u8>, Id, Id) {
    let sender = tempfile::tempdir().unwrap();
    let path = sender.path().canonicalize().unwrap();
    let payload = b"test file in the history archive";
    fs::write(path.join("file"), payload).unwrap();
    let mut repo = Repository::init(&path).unwrap();
    let scope = CaptureScope::recursive(&path, vec![vec![b"file".to_vec()]]).unwrap();
    let captured = repo.capture(&scope, 0, "capture").unwrap().after;
    let tip = repo
        .commit("Ada", "authored", captured.generation, "commit")
        .unwrap()
        .after;
    let mut bytes = Vec::new();
    repo.export_history(&mut bytes).unwrap();
    (
        bytes,
        tip.revision.unwrap(),
        Id::hash(crate::BLOB_KIND, payload).unwrap(),
    )
}

fn stage(bytes: &[u8]) -> File {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(bytes).unwrap();
    file
}

#[test]
fn staged_archive_reuses_its_inode_with_identical_digest_and_exact_membership() {
    let (bytes, tip, _) = archive();
    let mut reader = bytes.as_slice();
    let mut hash = blake3::Hasher::new();
    let streamed_header = Header::read(&mut reader, &mut hash, Format::History).unwrap();
    let mut streamed = Import::read(reader, &streamed_header, hash).unwrap();
    let file = stage(&bytes); // Deliberately positioned at EOF.
    let original = file.metadata().unwrap();
    let (header, mut staged) = Import::read_staged(file, Format::History).unwrap();
    let retained = staged.file.metadata().unwrap();
    assert_eq!(
        (original.dev(), original.ino()),
        (retained.dev(), retained.ino())
    );
    staged.require_pin(&header, tip).unwrap();
    assert_eq!(streamed.digest, staged.digest);
    assert_eq!(
        streamed.index.keys().collect::<Vec<_>>(),
        staged.index.keys().collect::<Vec<_>>()
    );
    for id in staged.index.keys().copied().collect::<Vec<_>>() {
        assert_eq!(streamed.payload(id).unwrap(), staged.payload(id).unwrap());
    }

    assert!(Import::read_staged(stage(&bytes[..bytes.len() - 1]), Format::History).is_err());
    let mut surplus = bytes.clone();
    surplus.push(0);
    assert!(Import::read_staged(stage(&surplus), Format::History).is_err());
    let mut checksum = bytes;
    *checksum.last_mut().unwrap() ^= 1;
    assert!(Import::read_staged(stage(&checksum), Format::History).is_err());
}

#[test]
fn staged_archive_rehashes_missing_payload_before_publication() {
    let (bytes, tip, blob) = archive();
    let dest = tempfile::tempdir().unwrap();
    let mut repo = Repository::init(dest.path()).unwrap();
    let prior = repo.status().unwrap();
    let file = stage(&bytes);
    let mut alias = file.try_clone().unwrap();
    let (header, staged) = Import::read_staged(file, Format::History).unwrap();
    let offset = staged.index[&blob].0;
    alias.seek(std::io::SeekFrom::Start(offset)).unwrap();
    alias.write_all(b"X").unwrap();
    drop(alias);
    let error = staged
        .publish(&mut repo, header, "import", None)
        .unwrap_err();
    assert!(error.to_string().contains("object hash mismatch"));
    assert_eq!(repo.status().unwrap(), prior);
    assert!(repo.revision(tip).is_err());
    assert!(repo.receipt("import").unwrap().is_none());
}
