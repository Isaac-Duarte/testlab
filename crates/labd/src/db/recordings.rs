//! Console recording persistence (`console_recordings` table).

use lab_core::{ConsoleProtocol, ConsoleRecording, LabResult};
use sqlx::FromRow;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{Db, DbExt, dec, enc, fmt_ts, parse_ts, uuid};

#[derive(FromRow)]
struct RecordingRow {
    id: String,
    machine_id: String,
    machine_name: String,
    started_by: String,
    started_at: String,
    ended_at: Option<String>,
    duration_secs: Option<i64>,
    size_bytes: i64,
    protocol: String,
    file_path: String,
    capped: i64,
}

impl RecordingRow {
    fn into_model_and_path(self) -> LabResult<(ConsoleRecording, String)> {
        let rec = ConsoleRecording {
            id: uuid(&self.id)?,
            machine_id: uuid(&self.machine_id)?,
            machine_name: self.machine_name,
            started_by: self.started_by,
            started_at: parse_ts(&self.started_at)?,
            ended_at: self.ended_at.as_deref().map(parse_ts).transpose()?,
            duration_secs: self.duration_secs.map(|d| d.max(0) as u64),
            size_bytes: self.size_bytes.max(0) as u64,
            protocol: dec::<ConsoleProtocol>(&self.protocol)?,
            capped: self.capped != 0,
        };
        Ok((rec, self.file_path))
    }
}

/// Insert a new in-progress or completed console recording row.
pub async fn insert_recording(db: &Db, rec: &ConsoleRecording, file_path: &str) -> LabResult<()> {
    sqlx::query(
        "INSERT INTO console_recordings
            (id, machine_id, machine_name, started_by, started_at, ended_at,
             duration_secs, size_bytes, protocol, file_path, capped)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(rec.id.to_string())
    .bind(rec.machine_id.to_string())
    .bind(&rec.machine_name)
    .bind(&rec.started_by)
    .bind(fmt_ts(rec.started_at))
    .bind(rec.ended_at.map(fmt_ts))
    .bind(rec.duration_secs.map(|d| d as i64))
    .bind(rec.size_bytes as i64)
    .bind(enc(&rec.protocol)?)
    .bind(file_path)
    .bind(i64::from(rec.capped))
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// Mark a recording finished with its final end time, duration, byte size, and cap flag.
pub async fn finish_recording(
    db: &Db,
    id: Uuid,
    ended_at: OffsetDateTime,
    duration_secs: u64,
    size_bytes: u64,
    capped: bool,
) -> LabResult<()> {
    sqlx::query(
        "UPDATE console_recordings
         SET ended_at = ?, duration_secs = ?, size_bytes = ?, capped = ?
         WHERE id = ?",
    )
    .bind(fmt_ts(ended_at))
    .bind(duration_secs as i64)
    .bind(size_bytes as i64)
    .bind(i64::from(capped))
    .bind(id.to_string())
    .execute(db)
    .await
    .db()?;
    Ok(())
}

/// List all recordings for `machine_id`, newest first.
pub async fn list_machine_recordings(
    db: &Db,
    machine_id: Uuid,
) -> LabResult<Vec<ConsoleRecording>> {
    let rows: Vec<RecordingRow> = sqlx::query_as(
        "SELECT id, machine_id, machine_name, started_by, started_at, ended_at,
                duration_secs, size_bytes, protocol, file_path, capped
         FROM console_recordings
         WHERE machine_id = ?
         ORDER BY started_at DESC",
    )
    .bind(machine_id.to_string())
    .fetch_all(db)
    .await
    .db()?;
    rows.into_iter()
        .map(|r| r.into_model_and_path().map(|(rec, _)| rec))
        .collect()
}

/// Load a single recording by `id` along with its stored `file_path`.
pub async fn get_recording(db: &Db, id: Uuid) -> LabResult<Option<(ConsoleRecording, String)>> {
    let row: Option<RecordingRow> = sqlx::query_as(
        "SELECT id, machine_id, machine_name, started_by, started_at, ended_at,
                duration_secs, size_bytes, protocol, file_path, capped
         FROM console_recordings
         WHERE id = ?",
    )
    .bind(id.to_string())
    .fetch_optional(db)
    .await
    .db()?;
    row.map(RecordingRow::into_model_and_path).transpose()
}

/// List stored file paths for all recordings belonging to `machine_id` (for disk cleanup).
pub async fn list_machine_recording_paths(db: &Db, machine_id: Uuid) -> LabResult<Vec<String>> {
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT file_path FROM console_recordings WHERE machine_id = ?")
            .bind(machine_id.to_string())
            .fetch_all(db)
            .await
            .db()?;
    Ok(rows.into_iter().map(|(p,)| p).collect())
}

/// Delete a recording row by `id`. Returns `true` if a row was deleted.
pub async fn delete_recording(db: &Db, id: Uuid) -> LabResult<bool> {
    let res = sqlx::query("DELETE FROM console_recordings WHERE id = ?")
        .bind(id.to_string())
        .execute(db)
        .await
        .db()?;
    Ok(res.rows_affected() > 0)
}

/// Return recordings left with `ended_at IS NULL` (e.g. after an unclean shutdown).
pub async fn list_unfinished_recordings(db: &Db) -> LabResult<Vec<(ConsoleRecording, String)>> {
    let rows: Vec<RecordingRow> = sqlx::query_as(
        "SELECT id, machine_id, machine_name, started_by, started_at, ended_at,
                duration_secs, size_bytes, protocol, file_path, capped
         FROM console_recordings
         WHERE ended_at IS NULL",
    )
    .fetch_all(db)
    .await
    .db()?;
    rows.into_iter()
        .map(RecordingRow::into_model_and_path)
        .collect()
}
