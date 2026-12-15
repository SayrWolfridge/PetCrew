//! Durable, metadata-only dispositions for explicitly reviewed async questions.
//!
//! Records are keyed by the exact provider thread, rollout generation and
//! confirmed call/index identity. This module deliberately has no access to
//! question text, answers, tool payloads, or caller-supplied filesystem paths.

use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use std::{
    collections::HashSet,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub(crate) static ARCHIVE_LOCK: Mutex<()> = Mutex::new(());

const VERSION: u32 = 1;
const MAX_RECORDS: usize = 4096;
const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_THREAD_BYTES: usize = 512;
const MAX_CALL_ID_BYTES: usize = 256;

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QuestionIdentity {
    pub(crate) call_id: String,
    pub(crate) index: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Disposition {
    pub(crate) thread_id: String,
    pub(crate) generation: String,
    pub(crate) item: QuestionIdentity,
    pub(crate) archived_at_unix_ms: u128,
    pub(crate) reason: String,
    pub(crate) authority: String,
    pub(crate) evidence_digest: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct ArchiveFile {
    version: u32,
    records: Vec<Disposition>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ArchiveHistory {
    records: Vec<Disposition>,
}

#[derive(Debug)]
pub(crate) enum ArchiveError {
    Io(io::Error),
    Malformed,
    Capacity,
    Invalid,
    Conflict,
}

impl ArchiveHistory {
    pub(crate) fn read(path: &Path) -> Result<Self, ArchiveError> {
        let metadata = match fs::metadata(path) {
            Ok(value) => value,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(ArchiveError::Io(error)),
        };
        if metadata.len() > MAX_FILE_BYTES {
            return Err(ArchiveError::Malformed);
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        fs::File::open(path)
            .map_err(ArchiveError::Io)?
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(ArchiveError::Io)?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(ArchiveError::Malformed);
        }
        let file: ArchiveFile =
            serde_json::from_slice(&bytes).map_err(|_| ArchiveError::Malformed)?;
        if file.version != VERSION
            || file.records.len() > MAX_RECORDS
            || file.records.iter().any(|record| !valid(record))
        {
            return Err(ArchiveError::Malformed);
        }
        let mut unique = HashSet::new();
        if file
            .records
            .iter()
            .any(|record| !unique.insert(key(record)))
        {
            return Err(ArchiveError::Malformed);
        }
        Ok(Self {
            records: file.records,
        })
    }

    pub(crate) fn records(&self) -> &[Disposition] {
        &self.records
    }

    pub(crate) fn contains(
        &self,
        thread_id: &str,
        generation: &str,
        item: &QuestionIdentity,
    ) -> bool {
        self.records.iter().any(|record| {
            record.thread_id == thread_id && record.generation == generation && &record.item == item
        })
    }

    /// Validate the complete batch, then persist a complete replacement before
    /// exposing any new suppression. Identical replay is a successful no-op.
    pub(crate) fn archive_batch(
        &mut self,
        path: &Path,
        incoming: &[Disposition],
    ) -> Result<bool, ArchiveError> {
        if incoming.is_empty()
            || incoming.len() > 64
            || incoming.iter().any(|record| !valid(record))
        {
            return Err(ArchiveError::Invalid);
        }
        let mut seen = HashSet::new();
        if incoming.iter().any(|record| !seen.insert(key(record))) {
            return Err(ArchiveError::Invalid);
        }
        let mut next = self.records.clone();
        let mut changed = false;
        for record in incoming {
            if let Some(existing) = next.iter().find(|existing| key(existing) == key(record)) {
                if existing.reason != record.reason
                    || existing.authority != record.authority
                    || existing.evidence_digest != record.evidence_digest
                {
                    return Err(ArchiveError::Conflict);
                }
            } else {
                next.push(record.clone());
                changed = true;
            }
        }
        if !changed {
            return Ok(false);
        }
        if next.len() > MAX_RECORDS {
            return Err(ArchiveError::Capacity);
        }
        persist_atomic(
            path,
            &ArchiveFile {
                version: VERSION,
                records: next.clone(),
            },
        )?;
        self.records = next;
        Ok(true)
    }
}

pub(crate) fn archive_path() -> Option<&'static Path> {
    super::INPUT_ATTENTION_ARCHIVE_PATH
        .get()
        .map(PathBuf::as_path)
}

fn key(record: &Disposition) -> (&str, &str, &str, usize) {
    (
        &record.thread_id,
        &record.generation,
        &record.item.call_id,
        record.item.index,
    )
}

fn valid(record: &Disposition) -> bool {
    !record.thread_id.is_empty()
        && record.thread_id.len() <= MAX_THREAD_BYTES
        && record.thread_id.trim() == record.thread_id
        && record.generation.len() == 64
        && record
            .generation
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
        && !record.item.call_id.is_empty()
        && record.item.call_id.len() <= MAX_CALL_ID_BYTES
        && record.item.call_id.trim() == record.item.call_id
        && record.item.index < 32
        && record.archived_at_unix_ms > 0
        && record.reason == "superseded"
        && record.authority == "user_reviewed"
        && record.evidence_digest.len() == 64
        && record
            .evidence_digest
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
}

fn persist_atomic(path: &Path, file: &ArchiveFile) -> Result<(), ArchiveError> {
    let parent = path.parent().ok_or(ArchiveError::Invalid)?;
    fs::create_dir_all(parent).map_err(ArchiveError::Io)?;
    let bytes = serde_json::to_vec(file).map_err(|_| ArchiveError::Invalid)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(ArchiveError::Capacity);
    }
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temp: PathBuf = parent.join(format!(
        ".input-attention-archive-{}-{nonce}.tmp",
        std::process::id()
    ));
    let write_result = (|| {
        use std::io::Write;
        let mut handle = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        handle.write_all(&bytes)?;
        handle.sync_all()?;
        replace_file(&temp, path)?;
        Ok::<(), io::Error>(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    write_result.map_err(ArchiveError::Io)
}

#[cfg(not(windows))]
fn replace_file(source: &Path, destination: &Path) -> io::Result<()> {
    fs::rename(source, destination)
}

#[cfg(windows)]
fn replace_file(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "Kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, replacement: *const u16, flags: u32) -> i32;
    }
    let existing = source
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let replacement = destination
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let result = unsafe { MoveFileExW(existing.as_ptr(), replacement.as_ptr(), 0x1 | 0x8) };
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(call: &str, index: usize) -> Disposition {
        Disposition {
            thread_id: "thread-1".into(),
            generation: "a".repeat(64),
            item: QuestionIdentity {
                call_id: call.into(),
                index,
            },
            archived_at_unix_ms: 1,
            reason: "superseded".into(),
            authority: "user_reviewed".into(),
            evidence_digest: "b".repeat(64),
        }
    }

    #[test]
    fn persists_exact_partial_archive_and_generation_isolation() {
        let dir = TestDir::new();
        let path = dir.path().join("archive.json");
        let mut history = ArchiveHistory::default();
        assert!(history.archive_batch(&path, &[record("call", 1)]).unwrap());
        assert!(history.contains("thread-1", &"a".repeat(64), &record("call", 1).item));
        assert!(!history.contains("thread-1", &"c".repeat(64), &record("call", 1).item));
        let mut replay = record("call", 1);
        replay.archived_at_unix_ms = 2;
        assert!(!ArchiveHistory::read(&path)
            .unwrap()
            .archive_batch(&path, &[replay])
            .unwrap());
        assert!(!std::str::from_utf8(&fs::read(path).unwrap())
            .unwrap()
            .contains("question"));
    }

    #[test]
    fn rejects_duplicate_and_conflicting_batches_without_mutation() {
        let dir = TestDir::new();
        let path = dir.path().join("archive.json");
        let mut history = ArchiveHistory::default();
        assert!(matches!(
            history.archive_batch(&path, &[record("x", 0), record("x", 0)]),
            Err(ArchiveError::Invalid)
        ));
        assert!(history.records().is_empty());
        history.archive_batch(&path, &[record("x", 0)]).unwrap();
        let mut conflict = record("x", 0);
        conflict.evidence_digest = "c".repeat(64);
        assert!(matches!(
            history.archive_batch(&path, &[conflict]),
            Err(ArchiveError::Conflict)
        ));
        assert_eq!(history.records().len(), 1);
    }

    #[test]
    fn successive_archives_atomically_replace_existing_history() {
        let dir = TestDir::new();
        let path = dir.path().join("archive.json");
        let mut history = ArchiveHistory::default();
        history.archive_batch(&path, &[record("first", 0)]).unwrap();
        history
            .archive_batch(&path, &[record("second", 1)])
            .unwrap();
        let restored = ArchiveHistory::read(&path).unwrap();
        assert_eq!(restored.records().len(), 2);
        assert!(restored.contains("thread-1", &"a".repeat(64), &record("first", 0).item));
        assert!(restored.contains("thread-1", &"a".repeat(64), &record("second", 1).item));
    }

    #[test]
    fn malformed_and_oversized_history_fails_closed() {
        let dir = TestDir::new();
        let path = dir.path().join("archive.json");
        fs::write(&path, b"{broken").unwrap();
        assert!(matches!(
            ArchiveHistory::read(&path),
            Err(ArchiveError::Malformed)
        ));
        let mut oversized = vec![b' '; (MAX_FILE_BYTES + 1) as usize];
        fs::write(&path, &oversized).unwrap();
        assert!(matches!(
            ArchiveHistory::read(&path),
            Err(ArchiveError::Malformed)
        ));
        oversized.clear();
    }

    #[test]
    fn failed_persistence_keeps_in_memory_projection_unchanged() {
        let dir = TestDir::new();
        let path = dir.path().join("missing-parent").join("archive.json");
        let mut history = ArchiveHistory::default();
        assert!(history.archive_batch(&path, &[record("x", 0)]).is_ok());
        // A path whose parent is a regular file deterministically rejects creation.
        let blocker = dir.path().join("blocker");
        fs::write(&blocker, b"x").unwrap();
        let blocked_path = blocker.join("archive.json");
        let before = history.records().to_vec();
        assert!(history
            .archive_batch(&blocked_path, &[record("y", 0)])
            .is_err());
        assert_eq!(history.records(), before);
    }

    struct TestDir(PathBuf);
    impl TestDir {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "petcrew-archive-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}
