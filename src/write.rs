//! Chunked write session with sorted batched commits.

use ekv::{Database, flash::Flash};
use embassy_sync::blocking_mutex::raw::RawMutex;
use heapless::{String, Vec};

use crate::error::Error;
use crate::fs::EkvFs;
use crate::key::{self, KEY_BUF_CAP};

/// Chunks flushed in one `ekv` commit.
pub const CHUNK_BATCH: usize = 8;

struct BufferedChunk<const CHUNK_SIZE: usize> {
    index: usize,
    len: u16,
    data: [u8; CHUNK_SIZE],
}

/// In-progress chunked write of one path.
///
/// Call [`WriteBatch::write_chunk`] for each piece, then [`WriteBatch::commit`].
/// Dropping the batch without commit leaves flushed chunks until
/// [`EkvFs::prepare_write`] or [`EkvFs::delete_file`] removes them.
pub struct WriteBatch<'a, F: Flash, M: RawMutex, const MAX_PATH_LEN: usize, const CHUNK_SIZE: usize>
{
    db: &'a Database<F, M>,
    path: String<MAX_PATH_LEN>,
    chunks: Vec<BufferedChunk<CHUNK_SIZE>, CHUNK_BATCH>,
}

impl<'a, F: Flash, M: RawMutex, const MAX_PATH_LEN: usize, const CHUNK_SIZE: usize>
    WriteBatch<'a, F, M, MAX_PATH_LEN, CHUNK_SIZE>
{
    pub(crate) fn new(db: &'a Database<F, M>, path: String<MAX_PATH_LEN>) -> Self {
        Self {
            db,
            path,
            chunks: Vec::new(),
        }
    }

    /// Path this batch writes.
    pub fn path(&self) -> &str {
        self.path.as_str()
    }

    /// Stages one chunk. A full batch flushes as one sorted commit.
    pub async fn write_chunk(&mut self, index: usize, data: &[u8]) -> Result<(), Error> {
        if data.len() > CHUNK_SIZE {
            return Err(Error::ChunkTooLong);
        }
        if self.chunks.is_full() {
            self.flush().await?;
        }
        let mut chunk = BufferedChunk {
            index,
            len: data.len() as u16,
            data: [0u8; CHUNK_SIZE],
        };
        chunk.data[..data.len()].copy_from_slice(data);
        self.chunks.push(chunk).map_err(|_| Error::Database)?;
        if self.chunks.is_full() {
            self.flush().await?;
        }
        Ok(())
    }

    /// Writes any buffered chunks in lexicographic key order.
    pub async fn flush(&mut self) -> Result<(), Error> {
        if self.chunks.is_empty() {
            return Ok(());
        }
        self.chunks.sort_unstable_by(|a, b| {
            let mut ka = String::<KEY_BUF_CAP>::new();
            let mut kb = String::<KEY_BUF_CAP>::new();
            let _ = key::format_chunk_key(&mut ka, self.path.as_str(), a.index);
            let _ = key::format_chunk_key(&mut kb, self.path.as_str(), b.index);
            ka.as_str().cmp(kb.as_str())
        });
        let mut tx = self.db.write_transaction().await;
        for chunk in self.chunks.iter() {
            let mut key_buf = String::<KEY_BUF_CAP>::new();
            key::format_chunk_key(&mut key_buf, self.path.as_str(), chunk.index)?;
            tx.write(key_buf.as_bytes(), &chunk.data[..usize::from(chunk.len)])
                .await
                .map_err(Error::from_db)?;
        }
        tx.commit().await.map_err(Error::from_db)?;
        self.chunks.clear();
        Ok(())
    }

    /// Flushes remaining chunks and writes `m:{path}`.
    pub async fn commit(mut self, size: usize, chunks: usize) -> Result<(), Error> {
        self.flush().await?;
        let fs = EkvFs::<F, M, MAX_PATH_LEN, CHUNK_SIZE>::new(self.db);
        fs.commit_meta(self.path.as_str(), size, chunks).await
    }

    /// Drops the buffer and range-deletes staged chunks plus meta.
    pub async fn discard(mut self) -> Result<(), Error> {
        self.chunks.clear();
        let fs = EkvFs::<F, M, MAX_PATH_LEN, CHUNK_SIZE>::new(self.db);
        fs.prepare_write(self.path.as_str()).await
    }
}
