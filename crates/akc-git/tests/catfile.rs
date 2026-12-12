//! Resident `cat-file` behaviour: exact bytes, large blobs, batch order,
//! missing objects, non-blob objects and error reporting.

mod common;

use std::collections::BTreeMap;

use akc_git::{CatFile, CatFileOptions, GitError, list_tree};
use common::TempRepo;

fn blob_oids(repo: &TempRepo) -> Vec<(String, String)> {
    list_tree(repo.path(), "HEAD")
        .expect("list tree")
        .into_iter()
        .filter(|entry| entry.is_blob())
        .map(|entry| (entry.path, entry.oid))
        .collect()
}

#[test]
fn reads_text_and_binary_blobs_exactly() {
    let repo = TempRepo::new();
    let text = "KEY=value\nsecond line\n";
    let binary: Vec<u8> = vec![0, 1, 2, 3, 255, 0, 7, 0];
    repo.write("config.txt", text);
    repo.write("logo.png", &binary);
    repo.commit("fixture");
    let entries = blob_oids(&repo);

    let mut cat = CatFile::open(repo.path()).expect("open cat-file");
    for (path, oid) in &entries {
        let expected: &[u8] = if path == "config.txt" {
            text.as_bytes()
        } else {
            &binary
        };
        assert_eq!(cat.read_blob(oid).expect("read blob"), expected, "{path}");
    }
}

#[test]
fn batch_reads_stream_every_blob_in_order() {
    let repo = TempRepo::new();
    let mut expected = BTreeMap::new();
    for index in 0..120 {
        let path = format!("src/file-{index:03}.txt");
        let contents = format!("file-{index}-{}", "x".repeat(index + 1));
        repo.write(&path, &contents);
        expected.insert(path, contents.into_bytes());
    }
    // A blob larger than any OS pipe buffer proves the reader streams bodies
    // instead of buffering one write at a time.
    let large: Vec<u8> = (0..3 * 1024 * 1024)
        .map(|index| (index % 251) as u8)
        .collect();
    repo.write("large.bin", &large);
    expected.insert("large.bin".to_owned(), large.clone());
    repo.commit("fixture");

    let entries = blob_oids(&repo);
    let oids: Vec<String> = entries.iter().map(|(_, oid)| oid.clone()).collect();
    let mut cat = CatFile::open(repo.path()).expect("open cat-file");

    let stream = cat.iter_blobs(oids.clone()).expect("stream blobs");
    let mut seen = 0;
    for (index, item) in stream.enumerate() {
        let blob = item.expect("blob");
        assert_eq!(
            blob.oid, oids[index],
            "responses must stay in request order"
        );
        let (path, _) = entries
            .iter()
            .find(|(_, oid)| *oid == blob.oid)
            .expect("oid belongs to a listed path");
        assert_eq!(&blob.data, expected.get(path).expect("expected bytes"));
        seen += 1;
    }
    assert_eq!(seen, oids.len(), "every blob must be streamed");

    // The reader is usable again once a stream is fully drained.
    let first = cat.read_blob(&oids[0]).expect("read after stream");
    assert_eq!(
        &first,
        expected.get(&entries[0].0).expect("first entry bytes")
    );

    let mut batch = cat.read_blobs(&oids[..5]).expect("read_blobs");
    assert_eq!(batch.len(), 5);
    for (blob, (path, oid)) in batch.iter_mut().zip(entries.iter().take(5)) {
        assert_eq!(&blob.oid, oid);
        assert_eq!(&blob.data, expected.get(path).expect("bytes"));
    }
}

#[test]
fn missing_objects_and_non_blobs_are_reported_without_breaking_the_reader() {
    let repo = TempRepo::new();
    repo.write("config.txt", "KEY=value\n");
    repo.commit("fixture");
    let mut cat = CatFile::open(repo.path()).expect("open cat-file");

    let missing = "0".repeat(40);
    match cat.read_blob(&missing) {
        Err(GitError::ObjectMissing { oid }) => assert_eq!(oid, missing),
        other => panic!("expected ObjectMissing, got {other:?}"),
    }

    let tree = repo.tree_oid();
    match cat.read_blob(&tree) {
        Err(GitError::NotBlob { oid, kind }) => {
            assert_eq!(oid, tree);
            assert_eq!(kind, "tree");
        }
        other => panic!("expected NotBlob, got {other:?}"),
    }

    // Both errors consumed their payload, so the stream is still aligned.
    let entries = blob_oids(&repo);
    assert_eq!(
        cat.read_blob(&entries[0].1).expect("read after errors"),
        b"KEY=value\n"
    );
}

#[test]
fn blobs_above_the_in_flight_budget_are_rejected_and_the_reader_stays_usable() {
    let repo = TempRepo::new();
    repo.write("small.txt", "small");
    let big = vec![7u8; 256 * 1024];
    repo.write("big.bin", &big);
    repo.commit("fixture");
    let entries = blob_oids(&repo);
    let big_oid = entries
        .iter()
        .find(|(path, _)| path == "big.bin")
        .expect("big blob")
        .1
        .clone();
    let small_oid = entries
        .iter()
        .find(|(path, _)| path == "small.txt")
        .expect("small blob")
        .1
        .clone();

    let options = CatFileOptions::default()
        .with_max_inflight_bytes(64 * 1024)
        .with_window(4);
    let mut cat = CatFile::open_with_options(repo.path(), options).expect("open cat-file");

    match cat.read_blob(&big_oid) {
        Err(GitError::BlobTooLarge { oid, size, limit }) => {
            assert_eq!(oid, big_oid);
            assert_eq!(size, big.len() as u64);
            assert_eq!(limit, 64 * 1024);
        }
        other => panic!("expected BlobTooLarge, got {other:?}"),
    }
    assert_eq!(
        cat.read_blob(&small_oid).expect("small after big"),
        b"small"
    );

    let mut stream = cat
        .iter_blobs(vec![big_oid.clone(), small_oid.clone()])
        .expect("stream");
    assert!(matches!(
        stream.next(),
        Some(Err(GitError::BlobTooLarge { .. }))
    ));
    assert_eq!(
        stream.next().expect("second item").expect("small").data,
        b"small"
    );
    assert!(stream.next().is_none());
}

#[test]
fn aborting_a_stream_leaves_a_clear_pending_read_error() {
    let repo = TempRepo::new();
    repo.write("a.txt", "aaaa");
    repo.write("b.txt", "bbbb");
    repo.commit("fixture");
    let entries = blob_oids(&repo);
    let oids: Vec<String> = entries.iter().map(|(_, oid)| oid.clone()).collect();
    let mut cat = CatFile::open(repo.path()).expect("open cat-file");

    {
        let mut stream = cat.iter_blobs(oids).expect("stream");
        assert!(stream.next().expect("first").is_ok());
        // Dropping the stream leaves the second response in flight.
    }
    match cat.read_blob("0".repeat(40).as_str()) {
        Err(GitError::PendingReads { pending }) => assert_eq!(pending, 1),
        other => panic!("expected PendingReads, got {other:?}"),
    }
}

#[test]
fn a_missing_repository_produces_a_clear_process_error() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut cat = CatFile::open(dir.path()).expect("spawn cat-file");
    match cat.read_blob(&"0".repeat(40)) {
        Err(GitError::CatFileClosed { detail }) => {
            assert!(!detail.trim().is_empty(), "the error must explain the exit");
        }
        other => panic!("expected CatFileClosed, got {other:?}"),
    }
}

#[test]
fn zero_limits_are_rejected() {
    let repo = TempRepo::new();
    repo.write("a.txt", "aaaa");
    repo.commit("fixture");

    let window_result =
        CatFile::open_with_options(repo.path(), CatFileOptions::default().with_window(0));
    assert!(
        matches!(window_result, Err(GitError::InvalidOption { .. })),
        "expected InvalidOption for the window"
    );
    let budget_result = CatFile::open_with_options(
        repo.path(),
        CatFileOptions::default().with_max_inflight_bytes(0),
    );
    assert!(
        matches!(budget_result, Err(GitError::InvalidOption { .. })),
        "expected InvalidOption for the budget"
    );
}
