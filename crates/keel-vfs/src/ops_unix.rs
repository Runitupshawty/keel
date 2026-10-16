//! Portable file primitives for macOS/Linux behind the shared `copy_file` / `rename_noreplace`.
use anyhow::{Context, Result};
use std::{
    fs, io,
    io::{Read, Write},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

/// The device and inode of `path` (a final link itself, not its target).
pub(crate) fn file_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::symlink_metadata(path).ok()?;
    Some((m.dev(), m.ino()))
}

/// Rename that fails instead of replacing an existing `to`; EXDEV maps to `CrossesDevices`.
/// A case-only rename on a case-insensitive filesystem (`a.txt` -> `A.txt` on APFS) finds
/// `to` already there as the same file, and is allowed.
pub(crate) fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(from)?;
    if fs::symlink_metadata(to).is_ok() {
        if same_file::is_same_file(from, to)? {
            return fs::rename(from, to);
        }
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    if meta.is_file() {
        // link() refuses an existing target atomically, so two writers racing for one
        // name cannot both win (plain rename replaces); the old name goes afterwards.
        match fs::hard_link(from, to) {
            Ok(()) => return fs::remove_file(from),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(e),
            // No hard links here (FAT, some network mounts): check-then-rename it is.
            Err(_) => {}
        }
    }
    fs::rename(from, to)
}

/// Chunked copy (1 MiB) of `src` over `dst`, calling `on_bytes(copied_so_far)` per chunk.
pub(crate) fn copy_file(
    src: &Path,
    dst: &Path,
    on_bytes: &dyn Fn(u64),
    cancel: &AtomicBool,
) -> Result<()> {
    let ctx = || format!("copy {} to {}", src.display(), dst.display());
    // Copy-on-write clone (APFS, Btrfs, XFS): instant, no data read. `dst` is a fresh
    // staging name, so reflink's "target must not exist" always holds.
    if reflink_copy::reflink(src, dst).is_ok() {
        let meta = fs::metadata(src).with_context(ctx)?;
        // Read-only handle: clonefile already copied a 0444 mode (e.g. .git/objects), which
        // refuses a write open; the owner may set explicit times on any handle.
        fs::File::open(dst)
            .and_then(|f| f.set_modified(meta.modified()?))
            .with_context(ctx)?;
        fs::set_permissions(dst, meta.permissions()).with_context(ctx)?;
        on_bytes(meta.len());
        return Ok(());
    }
    let mut input = fs::File::open(src).with_context(ctx)?;
    let mut output = fs::File::create(dst).with_context(ctx)?;
    let mut buf = vec![0; 1 << 20];
    let mut done = 0u64;
    loop {
        anyhow::ensure!(!cancel.load(Ordering::Relaxed), "operation cancelled");
        let n = match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e).with_context(ctx),
        };
        output.write_all(&buf[..n]).with_context(ctx)?;
        done += n as u64;
        on_bytes(done);
    }
    let meta = input.metadata()?;
    output.set_permissions(meta.permissions())?;
    output.set_modified(meta.modified()?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, SystemTime};

    #[test]
    fn copies_a_read_only_file_by_clone() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
        fs::write(&src, b"object").unwrap();
        let past = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        fs::File::options()
            .write(true)
            .open(&src)
            .unwrap()
            .set_modified(past)
            .unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o444)).unwrap();

        copy_file(&src, &dst, &|_| {}, &AtomicBool::new(false)).unwrap();

        assert_eq!(fs::read(&dst).unwrap(), b"object");
        let meta = fs::metadata(&dst).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o444);
        assert_eq!(meta.modified().unwrap(), past);
    }
}
