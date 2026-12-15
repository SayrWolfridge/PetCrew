use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde::Serialize;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Serialize)]
pub struct BackgroundCheck {
    check_id: String,
    title: String,
    schedule: String,
    target_thread_id: String,
    state: &'static str,
}

fn journal() -> Result<PathBuf, String> {
    let local = std::env::var_os("LOCALAPPDATA")
        .ok_or_else(|| "Локальный профиль PetCrew недоступен".to_owned())?;
    Ok(PathBuf::from(local)
        .join("opencode-bridge")
        .join("relay")
        .join("background-checks.sqlite"))
}

fn open(path: &PathBuf, write: bool) -> Result<Connection, String> {
    let mode = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let connection = Connection::open_with_flags(path, mode)
        .map_err(|_| "Журнал фоновых проверок недоступен".to_owned())?;
    connection
        .busy_timeout(Duration::from_secs(2))
        .map_err(|_| "Журнал фоновых проверок занят".to_owned())?;
    Ok(connection)
}

fn list(connection: &Connection) -> rusqlite::Result<Vec<BackgroundCheck>> {
    let mut statement = connection.prepare(
        "SELECT c.check_id,c.title,c.schedule,c.target_thread_id,c.enabled,
           EXISTS(SELECT 1 FROM events e WHERE e.route_id=c.check_id
                  AND e.state IN ('submitting','queued','uncertain'))
         FROM background_checks c ORDER BY c.title,c.check_id",
    )?;
    let rows = statement.query_map([], |row| {
        let enabled = row.get::<_, bool>(4)?;
        let waiting = row.get::<_, bool>(5)?;
        Ok(BackgroundCheck {
            check_id: row.get(0)?,
            title: row.get(1)?,
            schedule: row.get(2)?,
            target_thread_id: row.get(3)?,
            state: if enabled {
                "active"
            } else if waiting {
                "stopping"
            } else {
                "inactive"
            },
        })
    })?;
    rows.collect()
}

fn set_enabled(
    connection: &mut Connection,
    check_id: &str,
    enabled: bool,
) -> Result<Vec<BackgroundCheck>, String> {
    let failure = || "Не удалось изменить активность проверки".to_owned();
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| failure())?;
    let checks = list(&transaction).map_err(|_| failure())?;
    let Some(check) = checks.iter().find(|check| check.check_id == check_id) else {
        return Err("Фоновая проверка отсутствует".into());
    };
    if enabled && check.state == "stopping" {
        return Err("Проверка ещё останавливается".into());
    }
    transaction
        .execute(
            "UPDATE background_checks SET enabled=? WHERE check_id=?",
            (enabled, check_id),
        )
        .map_err(|_| failure())?;
    let checks = list(&transaction).map_err(|_| failure())?;
    transaction.commit().map_err(|_| failure())?;
    Ok(checks)
}

#[tauri::command]
pub fn list_background_checks() -> Result<Vec<BackgroundCheck>, String> {
    let path = journal()?;
    if !path
        .try_exists()
        .map_err(|_| "Журнал фоновых проверок недоступен".to_owned())?
    {
        return Ok(Vec::new());
    }
    list(&open(&path, false)?).map_err(|_| "Не удалось прочитать список фоновых проверок".into())
}

#[tauri::command]
pub fn disable_background_check(check_id: String) -> Result<Vec<BackgroundCheck>, String> {
    change_background_check(check_id, false)
}

#[tauri::command]
pub fn enable_background_check(check_id: String) -> Result<Vec<BackgroundCheck>, String> {
    change_background_check(check_id, true)
}

fn change_background_check(
    check_id: String,
    enabled: bool,
) -> Result<Vec<BackgroundCheck>, String> {
    if check_id.is_empty()
        || check_id.len() > 64
        || !check_id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_.-".contains(&c))
    {
        return Err("Неверный идентификатор фоновой проверки".into());
    }
    set_enabled(&mut open(&journal()?, true)?, &check_id, enabled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disables_only_the_selected_check_and_keeps_unresolved_delivery() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE background_checks (check_id TEXT, title TEXT, schedule TEXT,
                                             target_thread_id TEXT, enabled INTEGER);
             CREATE TABLE events (route_id TEXT, state TEXT);
             INSERT INTO background_checks VALUES ('a','A','09:30','same-thread',1),('b','B','10:00','other',1);
             INSERT INTO events VALUES ('a','uncertain');"
        ).unwrap();
        let result = set_enabled(&mut db, "a", false).unwrap();
        assert_eq!(
            (
                result[0].state,
                result[0].title.as_str(),
                result[0].target_thread_id.as_str()
            ),
            ("stopping", "A", "same-thread")
        );
        assert_eq!(result[1].state, "active");
        assert!(set_enabled(&mut db, "a", true).is_err());
        db.execute("UPDATE events SET state='received' WHERE route_id='a'", [])
            .unwrap();
        assert_eq!(list(&db).unwrap()[0].state, "inactive");
        let result = set_enabled(&mut db, "a", true).unwrap();
        assert_eq!(
            (
                result[0].state,
                result[0].title.as_str(),
                result[0].schedule.as_str(),
                result[0].target_thread_id.as_str()
            ),
            ("active", "A", "09:30", "same-thread")
        );
        assert_eq!(result[1].state, "active");
        let retained: String = db
            .query_row("SELECT state FROM events WHERE route_id='a'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(retained, "received");
        assert!(set_enabled(&mut db, "absent", false).is_err());
    }
}
