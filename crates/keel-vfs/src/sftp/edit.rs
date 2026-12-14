use super::*;
use std::sync::Weak;

/// A private working copy, independent of preview cache hits and eviction. Editors can
/// replace the file on save, so never hold its handle open between operations.
pub struct EditCopy {
    local: PathBuf,
    remote: VPath,
    provider: Weak<dyn Provider>,
    stamp: (SystemTime, u64),
    original: [u8; 32],
    dirty: bool,
}

fn stamp(path: &Path) -> Result<(SystemTime, u64)> {
    let meta = path.symlink_metadata()?;
    anyhow::ensure!(meta.is_file(), "not a regular file: {}", path.display());
    Ok((meta.modified()?, meta.len()))
}

fn digest(mut reader: impl Read) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    io::copy(&mut reader, &mut hash)?;
    Ok(hash.finalize().into())
}

impl EditCopy {
    pub fn open(
        provider: Arc<dyn Provider>,
        path: &VPath,
        progress: &dyn Fn(Progress),
    ) -> Result<Self> {
        let before = provider.stat(path)?;
        anyhow::ensure!(before.kind == Kind::File, "not a regular file");
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
        let dir = builder.prefix("keel-edit-").tempdir()?;
        let local = dir.path().join(local_name(path.name()));
        download_into(
            &*provider,
            &before,
            &local,
            progress,
            &AtomicBool::new(false),
        )?;
        let copy = Self {
            stamp: stamp(&local)?,
            original: digest(fs::File::open(&local)?)?,
            local,
            remote: path.clone(),
            provider: Arc::downgrade(&provider),
            dirty: false,
        };
        let _ = dir.keep();
        Ok(copy)
    }

    pub fn local(&self) -> &Path {
        &self.local
    }

    pub fn remote(&self) -> &VPath {
        &self.remote
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Retry on the next poll if the editor is still replacing or locking the file.
    pub fn changed(&mut self) -> Result<bool> {
        let current = stamp(&self.local)?;
        if self.stamp == current {
            return Ok(false);
        }
        self.dirty = digest(fs::File::open(&self.local)?)? != self.original;
        self.stamp = current;
        Ok(self.dirty)
    }

    pub fn upload(&mut self, provider: &Arc<dyn Provider>) -> Result<()> {
        anyhow::ensure!(
            self.provider.ptr_eq(&Arc::downgrade(provider)),
            "remote settings changed"
        );
        let path = &self.remote;
        let local = stamp(&self.local)?;
        anyhow::ensure!(local == self.stamp, "file changed since the last save");
        let mut file = fs::File::open(&self.local)?;
        let mut upload = provider.write(path)?;
        let mut buffer = vec![0; 1024 * 1024];
        let mut hash = Sha256::new();
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            upload.write_all(&buffer[..n])?;
            hash.update(&buffer[..n]);
        }
        // SFTP stages until flush. Check the original bytes just before committing:
        // SFTP v3 timestamps alone miss same-size changes within one second.
        let current = provider.stat(path)?;
        anyhow::ensure!(
            current.kind == Kind::File
                && !current.is_link
                && digest(provider.read(path)?)? == self.original,
            "remote file changed; refusing to overwrite it"
        );
        anyhow::ensure!(stamp(&self.local)? == local, "file changed during upload");
        upload.flush()?;
        self.original = hash.finalize().into();
        self.stamp = local;
        self.dirty = false;
        Ok(())
    }
}

impl Drop for EditCopy {
    fn drop(&mut self) {
        // Never recursively remove siblings the editor or user may have created.
        if !self.dirty && stamp(&self.local).ok() == Some(self.stamp) {
            let _ = fs::remove_file(&self.local);
            let _ = fs::remove_dir(self.local.parent().unwrap());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryProvider;

    #[test]
    fn editor_replacement_and_reopen_use_independent_copies() -> Result<()> {
        let server = Arc::new(MemoryProvider::new());
        let provider: Arc<dyn Provider> = server.clone();
        let path = VPath::parse("memory://host/file.txt")?;
        server.put(&path.path, b"original");
        let mut copy = EditCopy::open(provider.clone(), &path, &|_| {})?;
        let local = copy.local().to_owned();
        let mut replacement = tempfile::NamedTempFile::new_in(local.parent().unwrap())?;
        replacement.write_all(b"saved")?;
        replacement.persist(&local)?;
        assert!(copy.changed()?);
        assert!(!copy.changed()?);

        let held = fs::File::open(&local)?;
        let reopened = EditCopy::open(provider.clone(), &path, &|_| {})?;
        assert_ne!(reopened.local(), local);
        assert_eq!(fs::read(reopened.local())?, b"original");
        drop(held);

        copy.upload(&provider)?;
        assert_eq!(server.get(&path.path).unwrap(), b"saved");
        fs::write(&local, b"again!")?;
        assert!(copy.changed()?);
        copy.upload(&provider)?;
        assert_eq!(server.get(&path.path).unwrap(), b"again!");
        drop(copy);
        assert!(!local.exists());
        Ok(())
    }

    #[test]
    fn conflicting_edit_preserves_both_versions() -> Result<()> {
        let server = Arc::new(MemoryProvider::new());
        let provider: Arc<dyn Provider> = server.clone();
        let path = VPath::parse("memory://host/file.txt")?;
        server.put_at(&path.path, b"first", 42);
        let mut copy = EditCopy::open(provider.clone(), &path, &|_| {})?;
        let local = copy.local().to_owned();
        fs::write(&local, b"edited")?;
        assert!(copy.changed()?);
        server.put_at(&path.path, b"other", 42);
        assert!(copy.upload(&provider).is_err());
        assert_eq!(server.get(&path.path).unwrap(), b"other");
        drop(copy);
        assert_eq!(fs::read(&local)?, b"edited");
        fs::remove_dir_all(local.parent().unwrap())?;
        Ok(())
    }
}
