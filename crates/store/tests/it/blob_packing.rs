//! Which bodies are packed when they are written, and the packing of the files of earlier versions.

use std::fs;
use std::path::Path;

use harness_store::{Store, StoreConfig};
use harness_types::BlobRef;

fn text(n: usize) -> Vec<u8> {
    format!("text {n}, the same words again and again; ").repeat(4_000).into_bytes()
}

/// Bytes that no packing makes shorter.
fn noise(len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    blake3::Hasher::new().finalize_xof().fill(&mut bytes);
    bytes
}

fn put(store: &Store, content: &[u8], media_type: &str) -> BlobRef {
    store.put_blob(content, media_type).unwrap()
}

fn file_len(root: &Path, blob: &BlobRef) -> u64 {
    fs::metadata(root.join("blobs").join(&blob.blake3)).unwrap().len()
}

fn reads_back(store: &Store, blob: &BlobRef, content: &[u8]) -> bool {
    store.get_blob(&blob.blake3).unwrap().as_deref() == Some(content)
}

#[test]
fn a_body_is_written_packed_only_if_that_saves_space() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(StoreConfig::new(tmp.path())).unwrap();
    let words = text(1);
    let blob = put(&store, &words, "application/json");
    assert!(file_len(tmp.path(), &blob) < blob.bytes / 10);
    assert!(reads_back(&store, &blob, &words));

    // Noise with words after it: the start of a long body decides.
    for content in [noise(100_000), [noise(200_000), words].concat()] {
        let blob = put(&store, &content, "application/octet-stream");
        assert_eq!(file_len(tmp.path(), &blob), blob.bytes);
        assert!(reads_back(&store, &blob, &content));
    }
}

#[test]
fn the_files_of_earlier_versions_are_packed_one_after_the_other_and_a_restart_goes_on() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(StoreConfig::new(tmp.path())).unwrap();
    let path = |blob: &BlobRef| tmp.path().join("blobs").join(&blob.blake3);
    let mut texts: Vec<(BlobRef, Vec<u8>)> =
        (0..6).map(|n| (put(&store, &text(n), "application/json"), text(n))).collect();
    texts.sort_by(|a, b| a.0.blake3.cmp(&b.0.blake3));
    for (blob, content) in &texts {
        fs::write(path(blob), content).unwrap();
    }
    let picture = put(&store, &text(6), "image/bmp");
    fs::write(path(&picture), text(6)).unwrap();
    let packed = |blob: &BlobRef| file_len(tmp.path(), blob) < blob.bytes;

    // One file per call, because each is longer than the budget.
    for call in 0..2 {
        assert!(store.pack_old_blob_files(1).unwrap());
        assert_eq!(texts.iter().map(|(blob, _)| packed(blob)).filter(|packed| *packed).count(), call + 1);
        assert!(packed(&texts[call].0), "in the order of the hashes");
    }

    // A file before the place where the packing stands is not looked at again, also after a restart.
    fs::write(path(&texts[0].0), &texts[0].1).unwrap();
    let damaged = [b"!", &texts[3].1[1..]].concat();
    fs::write(path(&texts[3].0), &damaged).unwrap();
    fs::remove_file(path(&texts[4].0)).unwrap();
    store.shutdown().unwrap();
    let store = Store::open(StoreConfig::new(tmp.path())).unwrap();
    assert!(!store.pack_old_blob_files(u64::MAX).unwrap());
    assert!(!packed(&texts[0].0));
    assert!(packed(&texts[2].0) && packed(&texts[5].0));
    for n in [0, 1, 2, 5] {
        assert!(reads_back(&store, &texts[n].0, &texts[n].1));
    }

    // What cannot be packed stays as it is.
    assert!(fs::read(path(&texts[3].0)).unwrap() == damaged);
    assert!(!path(&texts[4].0).exists());
    assert!(!packed(&picture));
    let names = fs::read_dir(tmp.path().join("blobs")).unwrap().map(|file| file.unwrap().file_name());
    assert_eq!(names.count(), 6, "five texts and the picture, no temporary file");
}
