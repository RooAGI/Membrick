//! A saved file that is read in place instead of copied into memory.
//!
//! The system loads the parts that are read and can drop them again when
//! memory is needed, since the file still has them.

use std::fs::File;
use std::sync::Arc;

pub(crate) struct MappedFile {
    map: memmap2::Mmap,
}

impl MappedFile {
    /// Map `file`, which must never change after it is written. Record files
    /// follow this rule: a checkpoint writes new files under new names and
    /// deletes the old ones, it never edits one.
    pub(crate) fn map(file: &File) -> std::io::Result<Arc<Self>> {
        // SAFETY: the caller passes a file that is never changed in place. A
        // deleted file stays readable until it is unmapped, and Windows
        // refuses to delete it before that.
        let map = unsafe { memmap2::Mmap::map(file)? };
        Ok(Arc::new(Self { map }))
    }
}

impl std::ops::Deref for MappedFile {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.map
    }
}
