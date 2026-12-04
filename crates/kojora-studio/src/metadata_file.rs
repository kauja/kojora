use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

const STAGING_ATTEMPTS: u8 = 16;

pub(super) fn replace(root: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let destination = root.join(name);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);

    for slot in 0..STAGING_ATTEMPTS {
        let staging = staging_path(root, name, slot);
        let mut file = match options.open(&staging) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        let written = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        return written
            .and_then(|()| fs::rename(&staging, &destination))
            .map_err(|error| match fs::remove_file(&staging) {
                Ok(()) => error,
                Err(cleanup) if cleanup.kind() == io::ErrorKind::NotFound => error,
                Err(cleanup) => io::Error::new(
                    error.kind(),
                    format!(
                        "could not replace {name} ({error}) or remove its staging file ({cleanup})"
                    ),
                ),
            });
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("no free staging file for {name}"),
    ))
}

fn staging_path(root: &Path, name: &str, slot: u8) -> PathBuf {
    root.join(format!(".{name}-{}-{slot}.tmp", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::temporary_root;

    #[test]
    fn replaces_metadata_without_removing_an_occupied_staging_file() -> io::Result<()> {
        let root = temporary_root("metadata-collision")?;
        let name = "checks.json";
        let prior = staging_path(&root, name, 0);
        fs::write(&prior, b"older staged metadata")?;
        fs::write(root.join(name), b"original metadata")?;

        replace(&root, name, b"new metadata")?;

        assert_eq!(fs::read(root.join(name))?, b"new metadata");
        assert_eq!(fs::read(prior)?, b"older staged metadata");
        assert!(!staging_path(&root, name, 1).exists());
        fs::remove_dir_all(root)
    }

    #[test]
    fn failed_replacement_removes_only_the_staging_file_it_created() -> io::Result<()> {
        let root = temporary_root("metadata-replacement-failure")?;
        let name = "state.json";
        let prior = staging_path(&root, name, 0);
        fs::write(&prior, b"older staged metadata")?;
        fs::create_dir(root.join(name))?;

        assert!(replace(&root, name, b"new metadata").is_err());

        assert!(root.join(name).is_dir());
        assert_eq!(fs::read(prior)?, b"older staged metadata");
        assert!(!staging_path(&root, name, 1).exists());
        fs::remove_dir_all(root)
    }

    #[test]
    fn occupied_staging_slots_leave_the_committed_file_and_each_slot_intact() -> io::Result<()> {
        let root = temporary_root("metadata-slots-full")?;
        let name = "checks.json";
        for slot in 0..STAGING_ATTEMPTS {
            fs::write(staging_path(&root, name, slot), [slot])?;
        }
        fs::write(root.join(name), b"original metadata")?;

        let result = replace(&root, name, b"new metadata");
        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(io::ErrorKind::AlreadyExists)
        );
        assert_eq!(fs::read(root.join(name))?, b"original metadata");
        for slot in 0..STAGING_ATTEMPTS {
            assert_eq!(fs::read(staging_path(&root, name, slot))?, [slot]);
        }
        fs::remove_dir_all(root)
    }
}
