use std::fs::{self, DirBuilder, File, Metadata, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use vivarium_core::PlatformError;

use crate::{io_error, other, random_hex};

const START: &[u8] = b"# >>> vivarium (managed) >>>";
const END: &[u8] = b"# <<< vivarium (managed) <<<";
const BLOCK: &[u8] = b"\
# >>> vivarium (managed) >>>\n\
/.vivarium/worktrees/\n\
/.vivarium/lock\n\
/.vivarium/codex-notify-*.toml\n\
/.vivarium/codex-notify-*.tmp\n\
# <<< vivarium (managed) <<<\n";

/// The caller holds the Git common directory's worktree lock.
pub(super) fn update(common: &Path) -> Result<(), PlatformError> {
    let info = common.join("info");
    let common_mode = fs::metadata(common)
        .map_err(|e| io_error(common, e))?
        .mode();
    let created = match DirBuilder::new().mode(common_mode & 0o777).create(&info) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(io_error(&info, e)),
    };
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(&info)
        .map_err(|e| io_error(&info, e))?;
    if created {
        // Keep group access in Git's shared repositories despite the umask.
        if common_mode & libc::S_ISGID != 0 {
            dir.set_permissions(Permissions::from_mode(common_mode & 0o2777))
                .map_err(|e| io_error(&info, e))?;
        }
        File::open(common)
            .and_then(|parent| parent.sync_all())
            .map_err(|e| io_error(common, e))?;
    }

    // Pin info/ so replacing the directory name cannot redirect the update.
    let anchored = Path::new("/proc/self/fd").join(dir.as_raw_fd().to_string());
    let exclude = anchored.join("exclude");
    let display = info.join("exclude");
    let mut bytes = Vec::new();
    let original = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&exclude)
    {
        Ok(mut file) => {
            let metadata = file.metadata().map_err(|e| io_error(&display, e))?;
            if !metadata.is_file() {
                return Err(other(format!(
                    "expected a regular file at {}",
                    display.display()
                )));
            }
            file.read_to_end(&mut bytes)
                .map_err(|e| io_error(&display, e))?;
            Some(metadata)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(io_error(&display, e)),
    };
    let range = managed_range(&bytes)
        .map_err(|message| other(format!("{}: {message}", display.display())))?;
    let block = if !range.is_empty() && !bytes[range.clone()].ends_with(b"\n") {
        &BLOCK[..BLOCK.len() - 1]
    } else {
        BLOCK
    };
    if bytes[range.clone()] == *block {
        return Ok(());
    }
    let mode = match &original {
        Some(metadata) => metadata.mode() & 0o777,
        None => dir.metadata().map_err(|e| io_error(&info, e))?.mode() & 0o666,
    };
    let temp = anchored.join(format!("vivarium-exclude-{}.tmp", random_hex()?));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)
        .map_err(|e| io_error(&display, e))?;
    let result = (|| {
        file.write_all(&bytes[..range.start])
            .and_then(|()| file.write_all(block))
            .and_then(|()| file.write_all(&bytes[range.end..]))
            .and_then(|()| file.set_permissions(Permissions::from_mode(mode)))
            .and_then(|()| file.sync_all())
            .map_err(|e| io_error(&display, e))?;
        // Editors need not take Vivarium's lock. Abort if one changed the file
        // while we prepared the replacement.
        let unchanged = match (original.as_ref(), fs::symlink_metadata(&exclude)) {
            (Some(before), Ok(after)) => revision(before) == revision(&after),
            (None, Err(e)) if e.kind() == io::ErrorKind::NotFound => true,
            _ => false,
        };
        if !unchanged {
            return Err(other(format!(
                "{} changed during update",
                display.display()
            )));
        }
        fs::rename(&temp, &exclude).map_err(|e| io_error(&display, e))?;
        dir.sync_all().map_err(|e| io_error(&info, e))
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

fn revision(metadata: &Metadata) -> (u64, u64, u64, i64, i64) {
    (
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    )
}

fn managed_range(bytes: &[u8]) -> Result<Range<usize>, &'static str> {
    // Keep a UTF-8 BOM at the start. Insert a new block before user rules so
    // their precedence and the last line's original ending are preserved.
    const BOM: &[u8] = b"\xef\xbb\xbf";
    let first = if bytes.starts_with(BOM) { BOM.len() } else { 0 };
    let mut next = first;
    let mut start = None;
    let mut range = None;
    for line in bytes[first..].split_inclusive(|&byte| byte == b'\n') {
        let offset = next;
        next += line.len();
        let marker = line
            .strip_suffix(b"\n")
            .map_or(line, |line| line.strip_suffix(b"\r").unwrap_or(line));
        match marker {
            START if start.is_none() && range.is_none() => start = Some(offset),
            END if start.is_some() => range = start.take().map(|begin| begin..next),
            START | END => return Err("malformed or duplicate Vivarium exclude markers"),
            _ => {}
        }
    }
    if start.is_some() {
        return Err("unclosed Vivarium exclude block");
    }
    Ok(range.unwrap_or(first..first))
}
