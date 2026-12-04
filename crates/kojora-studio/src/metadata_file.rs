use serde::de::DeserializeOwned;
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

const STAGING_ATTEMPTS: u8 = 16;

pub(super) fn read_json<T: DeserializeOwned>(source: impl Read, limit: u64) -> io::Result<T> {
    let mut bytes = Vec::new();
    // Check for an extra byte even when the file passed an earlier metadata check.
    let length = source
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if length as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "metadata file exceeds size limit",
        ));
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

pub(super) fn validate_ids(
    source: &str,
    next_id: u64,
    ids: impl IntoIterator<Item = u64>,
) -> io::Result<()> {
    if next_id == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{source} has a zero next ID"),
        ));
    }
    let mut seen = BTreeSet::new();
    for id in ids {
        if !(1..next_id).contains(&id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{source} ID {id} must be positive and below next ID {next_id}"),
            ));
        }
        if !seen.insert(id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{source} contains duplicate ID {id}"),
            ));
        }
    }
    Ok(())
}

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
    fn allocated_ids_allow_gaps_and_check_cursor_boundaries() -> io::Result<()> {
        validate_ids("fixture", 1, [])?;
        validate_ids("fixture", u64::MAX, [1, u64::MAX - 1])?;
        let malformed: [(u64, &[u64]); 3] = [(0, &[]), (2, &[0]), (u64::MAX, &[u64::MAX])];
        for (next, ids) in malformed {
            let error = validate_ids("fixture", next, ids.iter().copied()).err();
            assert_eq!(
                error.map(|error| error.kind()),
                Some(io::ErrorKind::InvalidData)
            );
        }
        Ok(())
    }

    #[test]
    fn json_read_enforces_the_byte_limit_even_with_valid_trailing_whitespace() -> io::Result<()> {
        let data = b"null ";
        assert_eq!(read_json::<Option<u64>>(&data[..], 5)?, None);

        let mut oversized = &b"null   "[..];
        let result = read_json::<Option<u64>>(&mut oversized, 5);
        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(io::ErrorKind::InvalidData)
        );
        assert_eq!(oversized, b" ");
        Ok(())
    }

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
