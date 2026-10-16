//! Resumable staging files shared by host writes and Spacedrop (see `WriteAt`).
use crate::WriteAt;
use anyhow::{bail, ensure, Result};
use parking_lot::Mutex;
use std::{
    collections::HashSet,
    io::{Seek, SeekFrom, Write},
    path::PathBuf,
    sync::LazyLock,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

/// Pieces up to this size are read whole first, then written in one blocking step (cheap
/// small files); bigger ones stream.
const SMALL: u64 = 256 << 10;

/// Staging files being written now (one writer each).
static WRITING: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);

/// A written piece. Unless `done` is set, dropping it puts the staging file back at the
/// piece's offset (removes it when that is 0), also when the request is dropped.
pub(crate) struct Piece {
    pub path: PathBuf,
    pub offset: u64,
    pub done: bool,
    /// BLAKE3 of the whole staged file, when this piece was all of it (no re-read).
    hash: Option<[u8; 32]>,
}
impl Drop for Piece {
    fn drop(&mut self) {
        if !self.done {
            if self.offset == 0 {
                let _ = std::fs::remove_file(&self.path);
            } else if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&self.path) {
                let _ = f.set_len(self.offset);
            }
        }
        WRITING.lock().remove(&self.path);
    }
}
impl Piece {
    /// Blocking: the staging file's BLAKE3 must be `expect`; else it is dropped whole.
    pub fn verify(&mut self, expect: Option<[u8; 32]>) -> Result<()> {
        if let Some(expect) = expect {
            let got = match self.hash {
                Some(h) => h,
                None => {
                    let mut h = blake3::Hasher::new();
                    h.update_reader(std::fs::File::open(&self.path)?)?;
                    *h.finalize().as_bytes()
                }
            };
            if got != expect {
                self.offset = 0;
                bail!("content check failed");
            }
        }
        Ok(())
    }
}

/// Appends `body` (exactly `at.size` bytes) to `staging` at `at.offset`, which must be
/// its length (0 starts over). A non-final piece comes back done; a final one stays
/// armed for the caller to verify and publish (then set `done`).
pub(crate) async fn write_piece(
    staging: PathBuf,
    mut body: Box<dyn AsyncRead + Send + Unpin>,
    at: WriteAt,
) -> Result<Piece> {
    ensure!(
        WRITING.lock().insert(staging.clone()),
        "this file is being written already"
    );
    // Armed (done = false) once the piece is known to start at the staged end.
    let mut piece = Piece {
        path: staging,
        offset: at.offset,
        done: true,
        hash: None,
    };
    if at.size <= SMALL {
        let mut buf = Vec::with_capacity(at.size as usize);
        (&mut body).take(at.size).read_to_end(&mut buf).await?;
        ensure!(
            buf.len() as u64 == at.size && body.read(&mut [0u8]).await? == 0,
            "body size mismatch"
        );
        return tokio::task::spawn_blocking(move || write_small(piece, &buf, at)).await?;
    }
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(at.offset == 0)
        .open(&piece.path)
        .await?;
    let len = file.metadata().await?.len();
    ensure!(
        len == at.offset,
        "offset {} != staged length {len}",
        at.offset
    );
    piece.done = false;
    let mut guard = Streaming(Some((file, piece)));
    let (file, _) = guard.0.as_mut().expect("just set");
    let streamed: Result<()> = async {
        file.seek(SeekFrom::Start(at.offset)).await?;
        let copied = tokio::io::copy(&mut body, file).await?;
        ensure!(copied == at.size, "body size mismatch");
        // Earlier pieces were synced when they were written: an empty one adds nothing to flush.
        if copied > 0 {
            file.sync_all().await?;
        }
        Ok(())
    }
    .await;
    if streamed.is_err() {
        // The last write may still be in flight: it lands before the piece truncates.
        let _ = file.flush().await;
    }
    let (file, mut piece) = guard.0.take().expect("just set");
    drop(file);
    streamed?;
    piece.done = !at.final_;
    Ok(piece)
}

/// A streaming piece's file and the piece: tokio's file hands each write to a detached
/// blocking task, so the piece (truncate, release `WRITING`) goes only once that write
/// landed, also when the request is dropped mid-stream.
struct Streaming(Option<(tokio::fs::File, Piece)>);
impl Drop for Streaming {
    fn drop(&mut self) {
        let Some((mut file, piece)) = self.0.take() else {
            return;
        };
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _ = file.flush().await;
                drop(piece);
            });
        }
    }
}

/// `write_piece` for a small piece already in memory (blocking).
fn write_small(mut piece: Piece, buf: &[u8], at: WriteAt) -> Result<Piece> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(at.offset == 0)
        .open(&piece.path)?;
    let len = file.metadata()?.len();
    ensure!(
        len == at.offset,
        "offset {} != staged length {len}",
        at.offset
    );
    piece.done = false;
    file.seek(SeekFrom::Start(at.offset))?;
    file.write_all(buf)?;
    // Earlier pieces were synced when they were written: an empty one adds nothing to flush.
    if !buf.is_empty() {
        file.sync_all()?;
    }
    if at.offset == 0 {
        piece.hash = Some(*blake3::hash(buf).as_bytes());
    }
    piece.done = !at.final_;
    Ok(piece)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        pin::Pin,
        task::{Context, Poll},
        time::{Duration, Instant},
    };
    use tokio::io::ReadBuf;

    /// Yields `left` bytes, then errors (`fail`) or never ends.
    struct Body {
        left: usize,
        fail: bool,
    }
    impl AsyncRead for Body {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if self.left == 0 {
                return match self.fail {
                    true => Poll::Ready(Err(std::io::Error::other("connection lost"))),
                    false => Poll::Pending,
                };
            }
            let n = buf.remaining().min(self.left);
            buf.put_slice(&vec![7u8; n]);
            self.left -= n;
            Poll::Ready(Ok(()))
        }
    }

    const OFFSET: u64 = 1000;

    /// A staging file holding a first piece of `OFFSET` bytes.
    async fn first_piece(dir: &std::path::Path) -> PathBuf {
        let path = dir.join("0");
        let at = WriteAt {
            offset: 0,
            size: OFFSET,
            final_: false,
            expect: None,
        };
        let body = Box::new(std::io::Cursor::new(vec![1u8; OFFSET as usize]));
        write_piece(path.clone(), body, at).await.unwrap();
        path
    }

    fn streaming(body: Body) -> (Box<dyn AsyncRead + Send + Unpin>, WriteAt) {
        let at = WriteAt {
            offset: OFFSET,
            size: 64 << 20,
            final_: false,
            expect: None,
        };
        (Box::new(body), at)
    }

    async fn settled(path: &std::path::Path) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while WRITING.lock().contains(path) {
            assert!(Instant::now() < deadline, "WRITING never released");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let len = || std::fs::metadata(path).unwrap().len();
        assert_eq!(len(), OFFSET);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(len(), OFFSET, "a write landed after the truncate");
    }

    // Repeated: the in-flight write races the truncate.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_streaming_piece_leaves_the_file_at_its_offset() {
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..20 {
            let path = first_piece(dir.path()).await;
            let (body, at) = streaming(Body {
                left: 1 << 30,
                fail: false,
            });
            let task = tokio::spawn(write_piece(path.clone(), body, at));
            while std::fs::metadata(&path).unwrap().len() <= OFFSET + (256 << 10) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            task.abort();
            assert!(task.await.is_err_and(|e| e.is_cancelled()));
            settled(&path).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_body_error_mid_stream_truncates_after_the_last_write() {
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..20 {
            let path = first_piece(dir.path()).await;
            let (body, at) = streaming(Body {
                left: 1 << 20,
                fail: true,
            });
            let err = write_piece(path.clone(), body, at).await.err().unwrap();
            assert!(err.to_string().contains("connection lost"), "{err:#}");
            assert!(!WRITING.lock().contains(&path), "released on return");
            settled(&path).await;
        }
    }
}
