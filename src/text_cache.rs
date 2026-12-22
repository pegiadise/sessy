//! The sessions' searchable text, in one memory-mapped file. Text is only
//! ever added at the end; the index (`index`) knows which parts belong to
//! which transcript.

use crate::cache_dir::private_file;
use memmap2::Mmap;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

/// A stretch of the file: whole lines of one transcript's text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub offset: u64,
    pub len: u64,
}

/// Put `span` at the end of `spans`, as one with the last when it follows on
/// from it.
pub fn push_span(spans: &mut Vec<Span>, span: Span) {
    if span.len == 0 {
        return;
    }
    match spans.last_mut() {
        Some(last) if last.offset + last.len == span.offset => last.len += span.len,
        _ => spans.push(span),
    }
}

/// The file, mapped for reading. Empty when it's missing or empty.
#[derive(Default)]
pub struct TextCache {
    mmap: Option<Mmap>,
}

impl TextCache {
    pub fn open(path: &Path) -> Self {
        let mmap = File::open(path)
            .ok()
            .filter(|f| f.metadata().is_ok_and(|m| m.len() > 0))
            // SAFETY: the file is sessy's own. It's never cut shorter than
            // an index in use says it is, so what's read stays mapped.
            .and_then(|f| unsafe { Mmap::map(&f).ok() });
        Self { mmap }
    }

    pub fn len(&self) -> u64 {
        self.mmap.as_ref().map_or(0, |m| m.len() as u64)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The text at `span`; empty when the file doesn't reach that far.
    pub fn slice(&self, span: Span) -> &[u8] {
        let range = usize::try_from(span.offset)
            .ok()
            .zip(usize::try_from(span.offset.saturating_add(span.len)).ok());
        match (&self.mmap, range) {
            (Some(mmap), Some((from, to))) => mmap.get(from..to).unwrap_or_default(),
            _ => &[],
        }
    }

    /// The text at each of `spans`.
    pub fn slices(&self, spans: &[Span]) -> Vec<&[u8]> {
        spans.iter().map(|&s| self.slice(s)).collect()
    }
}

/// The file, open for adding text. One at a time (see `index::lock_cache`).
pub struct TextWriter {
    file: File,
    /// Where text goes next.
    end: u64,
}

impl TextWriter {
    pub fn create(path: &Path) -> std::io::Result<Self> {
        let file = private_file().write(true).create(true).truncate(true).open(path)?;
        Ok(Self { file, end: 0 })
    }

    /// Carry on after the first `end` bytes. Anything past them was written
    /// by an instance that couldn't record it: wiped, not cut off, since
    /// reading a mapped file past its end kills the reader.
    pub fn open(path: &Path, end: u64) -> std::io::Result<Self> {
        let file = private_file().write(true).open(path)?;
        let len = file.metadata()?.len();
        let mut writer = Self { file, end };
        // Best effort: it's written over next anyway.
        let _ = writer.zero(end, len);
        Ok(writer)
    }

    pub fn end(&self) -> u64 {
        self.end
    }

    pub fn append(&mut self, text: &[u8]) -> std::io::Result<Span> {
        self.write_at(self.end, text)?;
        let span = Span { offset: self.end, len: text.len() as u64 };
        self.end += span.len;
        Ok(span)
    }

    /// Overwrite text that's no longer anyone's. The file keeps its length:
    /// other instances may have it mapped.
    pub fn wipe(&mut self, span: Span) -> std::io::Result<()> {
        self.zero(span.offset, span.offset.saturating_add(span.len).min(self.end))
    }

    fn zero(&mut self, from: u64, to: u64) -> std::io::Result<()> {
        const ZEROS: &[u8] = &[0; 64 << 10];
        let mut at = from;
        while at < to {
            let n = ZEROS.len().min((to - at) as usize);
            self.write_at(at, &ZEROS[..n])?;
            at += n as u64;
        }
        Ok(())
    }

    fn write_at(&mut self, at: u64, bytes: &[u8]) -> std::io::Result<()> {
        self.file.seek(SeekFrom::Start(at))?;
        self.file.write_all(bytes)
    }

    /// Wait until everything is on disk.
    pub fn sync(&self) -> std::io::Result<()> {
        self.file.sync_data()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn text_is_read_back_where_it_was_put() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("text.bin");
        let mut w = TextWriter::create(&path).unwrap();
        let a = w.append(b"hello").unwrap();
        let b = w.append(b"world!").unwrap();
        let cache = TextCache::open(&path);
        assert_eq!(cache.slice(a), b"hello");
        assert_eq!(cache.slice(b), b"world!");
        assert_eq!(cache.slice(Span { offset: 11, len: 1 }), b"", "past the end");
        assert_eq!(cache.slice(Span { offset: u64::MAX, len: 9 }), b"");
    }

    #[test]
    fn reopening_carries_on_after_what_was_recorded() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("text.bin");
        let mut w = TextWriter::create(&path).unwrap();
        let a = w.append(b"kept").unwrap();
        let lost = w.append(b" lost").unwrap();
        // Another instance still has it mapped, and looks after it's gone.
        let mapped = TextCache::open(&path);
        let mut w = TextWriter::open(&path, a.len).unwrap();
        assert_eq!(mapped.slice(lost), [0; 5]);
        let b = w.append(b"new").unwrap();
        assert_eq!(b.offset, 4);
        assert_eq!(std::fs::read(&path).unwrap(), b"keptnew\0\0");
    }

    #[test]
    fn wiped_text_is_gone_and_the_rest_stays_put() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("text.bin");
        let mut w = TextWriter::create(&path).unwrap();
        let secret = w.append(&b"secret".repeat(20_000)).unwrap();
        let kept = w.append(b"kept").unwrap();
        w.wipe(secret).unwrap();
        let cache = TextCache::open(&path);
        assert!(cache.slice(secret).iter().all(|&b| b == 0));
        assert_eq!(cache.slice(kept), b"kept");
    }

    #[test]
    fn neighbouring_spans_become_one() {
        let mut spans = Vec::new();
        push_span(&mut spans, Span { offset: 0, len: 5 });
        push_span(&mut spans, Span { offset: 5, len: 2 });
        push_span(&mut spans, Span { offset: 7, len: 0 });
        push_span(&mut spans, Span { offset: 9, len: 1 });
        assert_eq!(spans, [Span { offset: 0, len: 7 }, Span { offset: 9, len: 1 }]);
    }

    #[test]
    fn a_missing_file_is_empty() {
        let dir = tempdir().unwrap();
        let cache = TextCache::open(&dir.path().join("does_not_exist.bin"));
        assert!(cache.is_empty());
        assert_eq!(cache.slice(Span { offset: 0, len: 5 }), b"");
    }
}
