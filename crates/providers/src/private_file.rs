//! Files with secrets. On Linux and macOS a new file is readable by everybody unless its rights say otherwise. On Windows
//! the folders these files are in belong to the user already.

use std::{fs, io, path::Path};

/// Writes a file that only its owner can read.
pub(crate) fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        // A file that is already there would keep its rights and its owner.
        match fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?.write_all(bytes)
    }
    #[cfg(not(unix))]
    fs::write(path, bytes)
}

/// Puts a file that only its owner can read in the place of `path`. After a crash either the old or the new one is there.
#[cfg(not(windows))]
pub(crate) fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let new = path.with_added_extension("new");
    let replaced =
        write(&new, bytes).and_then(|()| fs::File::open(&new)?.sync_all()).and_then(|()| fs::rename(&new, path));
    if replaced.is_err() {
        let _ = fs::remove_file(&new);
    }
    replaced
}

/// Creates `path` and its parents. Only their owner can open the new ones.
pub(crate) fn create_dir_all(path: &Path) -> io::Result<()> {
    let mut folders = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut folders, 0o700);
    folders.recursive(true).create(path)
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::{symlink, PermissionsExt};

    use super::*;
    use crate::temp_dir::TempDir;

    fn rights(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn only_the_owner_can_read_a_file_with_secrets() {
        let root = TempDir::new();
        let file = root.join("new/folder/secret");
        create_dir_all(file.parent().unwrap()).unwrap();
        write(&file, b"one").unwrap();
        assert_eq!([rights(&root.join("new")), rights(file.parent().unwrap()), rights(&file)], [0o700, 0o700, 0o600]);

        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        write(&file, b"two").unwrap();
        assert_eq!((rights(&file), fs::read(&file).unwrap()), (0o600, b"two".to_vec()));
    }

    /// The temporary folder is shared: a link somebody put there must not choose where a secret goes.
    #[test]
    fn a_secret_does_not_follow_a_link() {
        let root = TempDir::new();
        let (link, elsewhere) = (root.join("link"), root.join("elsewhere"));
        fs::write(&elsewhere, "kept").unwrap();
        symlink(&elsewhere, &link).unwrap();
        write(&link, b"secret").unwrap();
        assert_eq!(fs::read(&elsewhere).unwrap(), b"kept");
        assert_eq!((rights(&link), fs::read(&link).unwrap()), (0o600, b"secret".to_vec()));
    }
}
