//! Transient identity proof through the caller's existing Core-owned SQLite lane.
//! Enrollment and turn/lifecycle admission are separate integration gates.

use rusqlite::{Connection, MAIN_DB};
use std::{collections::HashSet, path::Path};

pub(crate) const MAX_ANCESTRY_EDGES: usize = 32;
pub(crate) type GuardianPredicate = fn(Option<&str>, Option<&str>) -> bool;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedRelation {
    pub child_thread_id: String,
    pub parent_thread_id: String,
    pub root_session_id: String,
    pub parent_workspace: String,
    pub ancestry_depth: usize,
}

#[derive(Debug)]
pub(crate) enum RelationError {
    InvalidIdentity,
    WritableConnection,
    ExistingTransaction,
    MissingThread,
    AmbiguousThread,
    MissingOpenEdge,
    AmbiguousOpenEdge,
    ArchivedThread,
    GuardianThread,
    InvalidWorkspace,
    RootMismatch,
    Cycle,
    AncestryLimit,
    Database(rusqlite::Error),
}

impl From<rusqlite::Error> for RelationError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

struct ThreadRow {
    cwd: Option<String>,
    archived: i64,
    thread_source: Option<String>,
    source: Option<String>,
}

fn canonical_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
            }
        })
}

fn thread(connection: &Connection, id: &str) -> Result<ThreadRow, RelationError> {
    let mut query = connection.prepare(
        "SELECT cwd, archived, thread_source, source FROM threads WHERE id = ?1 LIMIT 2",
    )?;
    let mut rows = query.query([id])?;
    let first = rows.next()?.ok_or(RelationError::MissingThread)?;
    let result = ThreadRow {
        cwd: first.get(0)?,
        archived: first.get(1)?,
        thread_source: first.get(2)?,
        source: first.get(3)?,
    };
    if rows.next()?.is_some() {
        return Err(RelationError::AmbiguousThread);
    }
    Ok(result)
}

fn open_parent(connection: &Connection, child: &str) -> Result<String, RelationError> {
    let mut query = connection.prepare(
        "SELECT parent_thread_id FROM thread_spawn_edges \
         WHERE child_thread_id = ?1 AND status = 'open' LIMIT 2",
    )?;
    let mut rows = query.query([child])?;
    let parent: String = rows.next()?.ok_or(RelationError::MissingOpenEdge)?.get(0)?;
    if rows.next()?.is_some() {
        return Err(RelationError::AmbiguousOpenEdge);
    }
    if !canonical_uuid(&parent) {
        return Err(RelationError::InvalidIdentity);
    }
    Ok(parent)
}

fn eligible(row: &ThreadRow, guardian: GuardianPredicate) -> Result<(), RelationError> {
    if row.archived != 0 {
        return Err(RelationError::ArchivedThread);
    }
    if guardian(row.thread_source.as_deref(), row.source.as_deref()) {
        return Err(RelationError::GuardianThread);
    }
    Ok(())
}

/// The connection is owned/discovered/opened by Core. The guardian callback is Core's
/// existing exact metadata policy. Success grants identity evidence only.
pub(crate) fn verify_relation(
    connection: &Connection,
    child_thread_id: &str,
    root_session_id: &str,
    guardian: GuardianPredicate,
) -> Result<VerifiedRelation, RelationError> {
    if !canonical_uuid(child_thread_id)
        || !canonical_uuid(root_session_id)
        || child_thread_id == root_session_id
    {
        return Err(RelationError::InvalidIdentity);
    }
    if !connection.is_readonly(MAIN_DB)? {
        return Err(RelationError::WritableConnection);
    }
    if !connection.is_autocommit() {
        return Err(RelationError::ExistingTransaction);
    }
    // Deferred transaction pins one snapshot on its first read and closes through RAII
    // on every error. It performs no write, opens no other database, changes no pragma.
    let snapshot = connection.unchecked_transaction()?;
    let child = thread(&snapshot, child_thread_id)?;
    eligible(&child, guardian)?;
    let parent_id = open_parent(&snapshot, child_thread_id)?;
    if parent_id == child_thread_id {
        return Err(RelationError::Cycle);
    }
    let parent = thread(&snapshot, &parent_id)?;
    eligible(&parent, guardian)?;
    let workspace = parent.cwd.ok_or(RelationError::InvalidWorkspace)?;
    if workspace.trim().is_empty() || !Path::new(&workspace).is_absolute() {
        return Err(RelationError::InvalidWorkspace);
    }

    let mut seen = HashSet::from([child_thread_id.to_owned()]);
    let mut current = parent_id.clone();
    let mut depth = 1;
    loop {
        if !seen.insert(current.clone()) {
            return Err(RelationError::Cycle);
        }
        // Exact ancestor rows corroborate the chain; child/direct-parent policy above
        // preserves the accepted admission population.
        thread(&snapshot, &current)?;
        if current == root_session_id {
            let incoming: bool = snapshot.query_row(
                "SELECT EXISTS(SELECT 1 FROM thread_spawn_edges WHERE child_thread_id = ?1)",
                [&current],
                |row| row.get(0),
            )?;
            if incoming {
                return Err(RelationError::RootMismatch);
            }
            break;
        }
        if depth >= MAX_ANCESTRY_EDGES {
            return Err(RelationError::AncestryLimit);
        }
        current = match open_parent(&snapshot, &current) {
            Err(RelationError::MissingOpenEdge) => return Err(RelationError::RootMismatch),
            other => other?,
        };
        depth += 1;
    }
    let proof = VerifiedRelation {
        child_thread_id: child_thread_id.to_owned(),
        parent_thread_id: parent_id,
        root_session_id: root_session_id.to_owned(),
        parent_workspace: workspace,
        ancestry_depth: depth,
    };
    snapshot.commit()?;
    Ok(proof)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::OpenFlags;
    use sha2::{Digest, Sha256};
    use std::{fs, path::PathBuf, sync::Mutex, time::Duration};

    const ROOT: &str = "01a00000-0000-7000-8000-000000000001";
    const PARENT: &str = "01a00000-0000-7000-8000-000000000002";
    const CHILD: &str = "01a00000-0000-7000-8000-000000000003";
    const OTHER: &str = "01a00000-0000-7000-8000-000000000004";

    // Fixture mirrors existing hub policy; production supplies that function directly.
    fn guardian(thread_source: Option<&str>, source: Option<&str>) -> bool {
        matches!(thread_source, Some("subagent" | "guardian_review"))
            && source
                .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                .and_then(|s| s.get("subagent")?.get("other")?.as_str().map(str::to_owned))
                .as_deref()
                == Some("guardian")
    }

    struct Fixture {
        directory: PathBuf,
        path: PathBuf,
        writer: Option<Connection>,
    }

    impl Fixture {
        fn new(wal: bool) -> Self {
            Self::create(wal, None)
        }

        fn new_with_workspace(wal: bool, workspace: &Path) -> Self {
            Self::create(wal, Some(workspace))
        }

        fn create(wal: bool, workspace: Option<&Path>) -> Self {
            let directory = std::env::temp_dir().join(format!(
                "petcrew-native-relation-{}-{:032x}",
                std::process::id(),
                rand::random::<u128>()
            ));
            let cwd = workspace.unwrap_or(&directory).to_str().unwrap().to_owned();
            fs::create_dir(&directory).unwrap();
            let path = directory.join("fixture.sqlite");
            let writer = Connection::open(&path).unwrap();
            if wal {
                writer.pragma_update(None, "journal_mode", "WAL").unwrap();
                writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
            }
            // Deliberately relax uniqueness for explicit corruption fixtures.
            writer.execute_batch(
                "CREATE TABLE threads(id TEXT, cwd TEXT, archived INTEGER, thread_source TEXT, source TEXT);
                 CREATE TABLE thread_spawn_edges(parent_thread_id TEXT, child_thread_id TEXT, status TEXT);",
            ).unwrap();
            for id in [ROOT, PARENT, CHILD, OTHER] {
                writer
                    .execute(
                        "INSERT INTO threads VALUES (?1, ?2, 0, 'cli', 'cli')",
                        rusqlite::params![id, &cwd],
                    )
                    .unwrap();
            }
            writer
                .execute(
                    "INSERT INTO thread_spawn_edges VALUES (?1, ?2, 'open')",
                    [ROOT, CHILD],
                )
                .unwrap();
            Self {
                directory,
                path,
                writer: Some(writer),
            }
        }

        fn writer(&self) -> &Connection {
            self.writer.as_ref().unwrap()
        }

        fn reader(&self) -> Connection {
            let reader = Connection::open_with_flags(
                &self.path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .unwrap();
            reader.busy_timeout(Duration::from_millis(20)).unwrap();
            reader
        }

        fn check(&self) -> Result<VerifiedRelation, RelationError> {
            verify_relation(&self.reader(), CHILD, ROOT, guardian)
        }

        fn sql(&self, sql: &str) {
            self.writer().execute_batch(sql).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.writer.take();
            fs::remove_dir_all(&self.directory).unwrap();
        }
    }

    #[test]
    fn relation_direct_and_nested_parent_workspace() {
        let fixture = Fixture::new(false);
        let direct = fixture.check().unwrap();
        assert_eq!(direct.parent_thread_id, ROOT);
        assert_eq!(direct.ancestry_depth, 1);
        fixture
            .writer()
            .execute(
                "UPDATE thread_spawn_edges SET parent_thread_id=?1 WHERE child_thread_id=?2",
                [PARENT, CHILD],
            )
            .unwrap();
        fixture
            .writer()
            .execute(
                "INSERT INTO thread_spawn_edges VALUES (?1, ?2, 'open')",
                [ROOT, PARENT],
            )
            .unwrap();
        let nested = fixture.check().unwrap();
        assert_eq!(nested.parent_thread_id, PARENT);
        assert_eq!(nested.root_session_id, ROOT);
        assert_eq!(nested.ancestry_depth, 2);
        assert_eq!(nested.parent_workspace, fixture.directory.to_str().unwrap());
    }

    #[test]
    fn relation_malformed_and_distinct_ids() {
        let fixture = Fixture::new(false);
        for child in ["child", "", "01A00000-0000-7000-8000-000000000003", ROOT] {
            assert!(matches!(
                verify_relation(&fixture.reader(), child, ROOT, guardian),
                Err(RelationError::InvalidIdentity)
            ));
        }
        assert!(matches!(
            verify_relation(&fixture.reader(), CHILD, "root", guardian),
            Err(RelationError::InvalidIdentity)
        ));
        fixture.sql("UPDATE thread_spawn_edges SET parent_thread_id='bogus'");
        assert!(matches!(
            fixture.check(),
            Err(RelationError::InvalidIdentity)
        ));
        fixture
            .writer()
            .execute("UPDATE thread_spawn_edges SET parent_thread_id=?1", [CHILD])
            .unwrap();
        assert!(matches!(fixture.check(), Err(RelationError::Cycle)));
    }

    #[test]
    fn relation_missing_closed_and_duplicate_edges() {
        let fixture = Fixture::new(false);
        fixture.sql("UPDATE thread_spawn_edges SET status='closed'");
        assert!(matches!(
            fixture.check(),
            Err(RelationError::MissingOpenEdge)
        ));
        fixture.sql("DELETE FROM thread_spawn_edges");
        assert!(matches!(
            fixture.check(),
            Err(RelationError::MissingOpenEdge)
        ));
        for parent in [ROOT, OTHER] {
            fixture
                .writer()
                .execute(
                    "INSERT INTO thread_spawn_edges VALUES (?1, ?2, 'open')",
                    [parent, CHILD],
                )
                .unwrap();
        }
        assert!(matches!(
            fixture.check(),
            Err(RelationError::AmbiguousOpenEdge)
        ));
    }

    #[test]
    fn relation_missing_and_duplicate_exact_rows() {
        for id in [CHILD, ROOT] {
            let fixture = Fixture::new(false);
            fixture
                .writer()
                .execute("DELETE FROM threads WHERE id=?1", [id])
                .unwrap();
            assert!(matches!(fixture.check(), Err(RelationError::MissingThread)));
        }
        for id in [CHILD, ROOT] {
            let fixture = Fixture::new(false);
            fixture
                .writer()
                .execute(
                    "INSERT INTO threads SELECT * FROM threads WHERE id=?1",
                    [id],
                )
                .unwrap();
            assert!(matches!(
                fixture.check(),
                Err(RelationError::AmbiguousThread)
            ));
        }
    }

    #[test]
    fn relation_archived_and_exact_guardian_policy_both_sides() {
        for id in [CHILD, ROOT] {
            let fixture = Fixture::new(false);
            fixture
                .writer()
                .execute("UPDATE threads SET archived=1 WHERE id=?1", [id])
                .unwrap();
            assert!(matches!(
                fixture.check(),
                Err(RelationError::ArchivedThread)
            ));
            fixture.writer().execute("UPDATE threads SET archived=0, thread_source='subagent', source=?1 WHERE id=?2", rusqlite::params![r#"{"subagent":{"other":"guardian"}}"#, id]).unwrap();
            assert!(matches!(
                fixture.check(),
                Err(RelationError::GuardianThread)
            ));
            fixture
                .writer()
                .execute("UPDATE threads SET source='not json' WHERE id=?1", [id])
                .unwrap();
            assert!(fixture.check().is_ok());
            fixture
                .writer()
                .execute(
                    "UPDATE threads SET thread_source='cli', source=?1 WHERE id=?2",
                    rusqlite::params![r#"{"subagent":{"other":"guardian"}}"#, id],
                )
                .unwrap();
            assert!(fixture.check().is_ok());
        }
    }

    #[test]
    fn relation_missing_empty_and_relative_workspace() {
        let fixture = Fixture::new(false);
        for cwd in [None, Some(""), Some("  "), Some("relative/path")] {
            fixture
                .writer()
                .execute(
                    "UPDATE threads SET cwd=?1 WHERE id=?2",
                    rusqlite::params![cwd, ROOT],
                )
                .unwrap();
            assert!(matches!(
                fixture.check(),
                Err(RelationError::InvalidWorkspace)
            ));
        }
    }

    #[test]
    fn relation_mismatched_root_and_closed_root_ancestry() {
        let fixture = Fixture::new(false);
        assert!(matches!(
            verify_relation(&fixture.reader(), CHILD, OTHER, guardian),
            Err(RelationError::RootMismatch)
        ));
        fixture
            .writer()
            .execute(
                "INSERT INTO thread_spawn_edges VALUES (?1, ?2, 'closed')",
                [OTHER, ROOT],
            )
            .unwrap();
        assert!(matches!(fixture.check(), Err(RelationError::RootMismatch)));
    }

    #[test]
    fn relation_cycle_and_bounded_ancestry() {
        let fixture = Fixture::new(false);
        fixture
            .writer()
            .execute(
                "UPDATE thread_spawn_edges SET parent_thread_id=?1",
                [PARENT],
            )
            .unwrap();
        fixture
            .writer()
            .execute(
                "INSERT INTO thread_spawn_edges VALUES (?1, ?2, 'open')",
                [CHILD, PARENT],
            )
            .unwrap();
        assert!(matches!(fixture.check(), Err(RelationError::Cycle)));
        fixture.sql("DELETE FROM thread_spawn_edges");
        let mut previous = CHILD.to_owned();
        for index in 0..MAX_ANCESTRY_EDGES {
            let id = format!("01a00000-0000-7000-9000-{:012x}", index);
            fixture
                .writer()
                .execute(
                    "INSERT INTO threads VALUES (?1, ?2, 0, 'cli', 'cli')",
                    rusqlite::params![id, fixture.directory.to_str().unwrap()],
                )
                .unwrap();
            fixture
                .writer()
                .execute(
                    "INSERT INTO thread_spawn_edges VALUES (?1, ?2, 'open')",
                    [&id, &previous],
                )
                .unwrap();
            previous = id;
        }
        fixture
            .writer()
            .execute(
                "INSERT INTO thread_spawn_edges VALUES (?1, ?2, 'open')",
                [ROOT, &previous],
            )
            .unwrap();
        assert!(matches!(fixture.check(), Err(RelationError::AncestryLimit)));
        fixture
            .writer()
            .execute(
                "DELETE FROM thread_spawn_edges WHERE child_thread_id=?1",
                [&previous],
            )
            .unwrap();
        fixture
            .writer()
            .execute(
                "UPDATE thread_spawn_edges SET parent_thread_id=?1 WHERE parent_thread_id=?2",
                [ROOT, &previous],
            )
            .unwrap();
        assert_eq!(fixture.check().unwrap().ancestry_depth, MAX_ANCESTRY_EDGES);
    }

    #[test]
    fn relation_database_schema_lock_and_rollback() {
        let fixture = Fixture::new(false);
        let reader = fixture.reader();
        fixture.sql("BEGIN EXCLUSIVE");
        assert!(matches!(
            verify_relation(&reader, CHILD, ROOT, guardian),
            Err(RelationError::Database(_))
        ));
        assert!(reader.is_autocommit());
        fixture.sql("ROLLBACK; DROP TABLE thread_spawn_edges");
        assert!(matches!(fixture.check(), Err(RelationError::Database(_))));
    }

    #[test]
    fn relation_caller_connection_contract_and_error_cleanup() {
        let fixture = Fixture::new(false);
        assert!(matches!(
            verify_relation(fixture.writer(), CHILD, ROOT, guardian),
            Err(RelationError::WritableConnection)
        ));
        let reader = fixture.reader();
        reader.execute_batch("BEGIN").unwrap();
        assert!(matches!(
            verify_relation(&reader, CHILD, ROOT, guardian),
            Err(RelationError::ExistingTransaction)
        ));
        reader.execute_batch("ROLLBACK").unwrap();
        fixture.sql("DELETE FROM thread_spawn_edges");
        assert!(verify_relation(&reader, CHILD, ROOT, guardian).is_err());
        assert!(reader.is_autocommit());
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct FileState {
        len: Option<u64>,
        sha256: Option<Vec<u8>>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct PhysicalState {
        main: FileState,
        wal: FileState,
        shm: FileState,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct LogicalRows {
        threads: Vec<(String, Option<String>, i64, Option<String>, Option<String>)>,
        edges: Vec<(String, String, String)>,
    }

    fn file_state(path: &Path) -> FileState {
        match fs::read(path) {
            Ok(bytes) => FileState {
                len: Some(bytes.len() as u64),
                sha256: Some(Sha256::digest(bytes).to_vec()),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => FileState {
                len: None,
                sha256: None,
            },
            Err(error) => panic!("cannot read fixture file {}: {error}", path.display()),
        }
    }

    fn physical_state(db: &Path, wal: &Path, shm: &Path) -> PhysicalState {
        PhysicalState {
            main: file_state(db),
            wal: file_state(wal),
            shm: file_state(shm),
        }
    }

    fn logical_rows(connection: &Connection) -> LogicalRows {
        let threads = {
            let mut query = connection
                .prepare(
                    "SELECT id, cwd, archived, thread_source, source FROM threads \
                     ORDER BY id, rowid",
                )
                .unwrap();
            query
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        let edges = {
            let mut query = connection
                .prepare(
                    "SELECT parent_thread_id, child_thread_id, status \
                     FROM thread_spawn_edges ORDER BY parent_thread_id, child_thread_id, status, rowid",
                )
                .unwrap();
            query
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        LogicalRows { threads, edges }
    }

    fn log_physical_state(label: &str, db: &Path, wal: &Path, shm: &Path) {
        fn entry(state: &FileState) -> String {
            match (&state.len, &state.sha256) {
                (Some(len), Some(hash)) => format!(
                    "exists=true,len={len},sha256={}",
                    hash.iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>()
                ),
                (None, None) => "exists=false".to_owned(),
                _ => unreachable!(),
            }
        }

        let state = physical_state(db, wal, shm);
        eprintln!(
            "WAL phase {label}: main [{}] WAL [{}] SHM [{}]",
            entry(&state.main),
            entry(&state.wal),
            entry(&state.shm)
        );
    }

    #[test]
    fn relation_wal_open_writer_existing_sidecars_and_closed_writer() {
        let mut fixture = Fixture::new(true);
        let wal = fixture.path.with_extension("sqlite-wal");
        let shm = fixture.path.with_extension("sqlite-shm");
        assert!(wal.exists() && shm.exists());
        log_physical_state("open-writer initial", &fixture.path, &wal, &shm);
        let before_reader_open = physical_state(&fixture.path, &wal, &shm);
        let reader = fixture.reader();
        log_physical_state(
            "open-writer after caller reader open",
            &fixture.path,
            &wal,
            &shm,
        );
        assert_eq!(
            physical_state(&fixture.path, &wal, &shm),
            before_reader_open
        );
        let ordinary_read: i64 = reader
            .query_row("SELECT count(*) FROM threads", [], |row| row.get(0))
            .unwrap();
        assert_eq!(ordinary_read, 4);
        let ordinary_rows = logical_rows(&reader);
        let ordinary_read_baseline = physical_state(&fixture.path, &wal, &shm);
        log_physical_state(
            "open-writer after ordinary read baseline",
            &fixture.path,
            &wal,
            &shm,
        );
        assert!(verify_relation(&reader, CHILD, ROOT, guardian).is_ok());
        log_physical_state("open-writer after verifier", &fixture.path, &wal, &shm);
        assert_eq!(
            physical_state(&fixture.path, &wal, &shm),
            ordinary_read_baseline
        );
        assert_eq!(logical_rows(&reader), ordinary_rows);
        drop(reader);
        log_physical_state(
            "open-writer after caller reader drop",
            &fixture.path,
            &wal,
            &shm,
        );
        fixture.writer.take();
        assert!(!wal.exists() && !shm.exists());
    }

    #[test]
    fn relation_wal_closed_writer_verifier_first_matches_ordinary_read_lane() {
        let shared_workspace = std::env::temp_dir().join("petcrew-native-relation-wal-read-lane");
        let mut ordinary_fixture = Fixture::new_with_workspace(true, &shared_workspace);
        let ordinary_wal = ordinary_fixture.path.with_extension("sqlite-wal");
        let ordinary_shm = ordinary_fixture.path.with_extension("sqlite-shm");
        ordinary_fixture.writer.take();
        let ordinary_before_open =
            physical_state(&ordinary_fixture.path, &ordinary_wal, &ordinary_shm);
        assert!(ordinary_before_open.wal.len.is_none());
        assert!(ordinary_before_open.shm.len.is_none());

        let ordinary_reader = ordinary_fixture.reader();
        log_physical_state(
            "closed-writer ordinary reader open",
            &ordinary_fixture.path,
            &ordinary_wal,
            &ordinary_shm,
        );
        assert_eq!(
            physical_state(&ordinary_fixture.path, &ordinary_wal, &ordinary_shm),
            ordinary_before_open
        );
        let ordinary_count: i64 = ordinary_reader
            .query_row("SELECT count(*) FROM threads", [], |row| row.get(0))
            .unwrap();
        assert_eq!(ordinary_count, 4);
        let ordinary_rows = logical_rows(&ordinary_reader);
        let ordinary_baseline =
            physical_state(&ordinary_fixture.path, &ordinary_wal, &ordinary_shm);
        assert!(ordinary_baseline.wal.len.is_some());
        assert!(ordinary_baseline.shm.len.is_some());
        log_physical_state(
            "closed-writer ordinary read baseline",
            &ordinary_fixture.path,
            &ordinary_wal,
            &ordinary_shm,
        );

        assert!(verify_relation(&ordinary_reader, CHILD, ROOT, guardian).is_ok());
        assert_eq!(
            physical_state(&ordinary_fixture.path, &ordinary_wal, &ordinary_shm),
            ordinary_baseline
        );
        assert_eq!(logical_rows(&ordinary_reader), ordinary_rows);
        drop(ordinary_reader);

        let mut verifier_fixture = Fixture::new_with_workspace(true, &shared_workspace);
        let expected_rows = logical_rows(verifier_fixture.writer());
        assert_eq!(expected_rows, ordinary_rows);
        verifier_fixture.writer.take();
        let verifier_wal = verifier_fixture.path.with_extension("sqlite-wal");
        let verifier_shm = verifier_fixture.path.with_extension("sqlite-shm");
        let verifier_before_open =
            physical_state(&verifier_fixture.path, &verifier_wal, &verifier_shm);
        assert!(verifier_before_open.wal.len.is_none());
        assert!(verifier_before_open.shm.len.is_none());

        let verifier_reader = verifier_fixture.reader();
        log_physical_state(
            "closed-writer verifier-first reader open",
            &verifier_fixture.path,
            &verifier_wal,
            &verifier_shm,
        );
        assert_eq!(
            physical_state(&verifier_fixture.path, &verifier_wal, &verifier_shm),
            verifier_before_open
        );
        assert!(verify_relation(&verifier_reader, CHILD, ROOT, guardian).is_ok());
        let verifier_first_baseline =
            physical_state(&verifier_fixture.path, &verifier_wal, &verifier_shm);
        log_physical_state(
            "closed-writer verifier-first read baseline",
            &verifier_fixture.path,
            &verifier_wal,
            &verifier_shm,
        );
        assert_eq!(verifier_first_baseline.main, verifier_before_open.main);
        assert_eq!(verifier_first_baseline.wal, ordinary_baseline.wal);
        assert_eq!(verifier_first_baseline.shm, ordinary_baseline.shm);
        assert_eq!(logical_rows(&verifier_reader), expected_rows);
        assert_eq!(logical_rows(&verifier_reader), ordinary_rows);
        assert_eq!(
            physical_state(&verifier_fixture.path, &verifier_wal, &verifier_shm),
            verifier_first_baseline
        );
        drop(verifier_reader);
    }

    static INTERLEAVED_WRITER: Mutex<Option<Connection>> = Mutex::new(None);
    fn interleaved_guardian(_: Option<&str>, _: Option<&str>) -> bool {
        if let Some(writer) = INTERLEAVED_WRITER.lock().unwrap().take() {
            writer
                .execute(
                    "UPDATE thread_spawn_edges SET parent_thread_id=?1 WHERE child_thread_id=?2",
                    [OTHER, CHILD],
                )
                .unwrap();
        }
        false
    }

    #[test]
    fn relation_reads_one_snapshot_across_committed_interleaved_writer() {
        let fixture = Fixture::new(true);
        *INTERLEAVED_WRITER.lock().unwrap() = Some(Connection::open(&fixture.path).unwrap());
        let reader = fixture.reader();
        let proof = verify_relation(&reader, CHILD, ROOT, interleaved_guardian).unwrap();
        assert_eq!(proof.parent_thread_id, ROOT);
        assert!(matches!(
            verify_relation(&reader, CHILD, ROOT, guardian),
            Err(RelationError::RootMismatch)
        ));
    }
}
