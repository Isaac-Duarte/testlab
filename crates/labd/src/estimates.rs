//! Duration estimates from this host's history. Successful jobs record how long they ran
//! (`JobCtx::time_as`), per kind of work and OS variant; an estimate is the median of the
//! last [`RUNS`] of them, or the catalog's typical figure until there are any. The catalog
//! API returns them with each OS (`CatalogOs::ready`, `build`, `snapshot`, `make_image`).

use lab_core::{CatalogResponse, Estimate, EstimateSource, ImageSetup, LabResult, OsFamily};

use crate::db::{self, Db};
use crate::error::internal;

/// What is timed (`job_timings.kind`).
pub const CREATE: &str = "create";
pub const BUILD: &str = "build";
pub const SNAPSHOT: &str = "snapshot";
pub const MAKE_IMAGE: &str = "make_image";

/// Runs an estimate is the median of.
pub const RUNS: u32 = 10;
/// Runs kept per kind and key.
const KEEP: i64 = 20;

/// Typical figures until a host has history.
pub const SNAPSHOT_SECS: u64 = 20;
pub const MAKE_IMAGE_SECS: u64 = crate::images::custom::TYPICAL_MINUTES as u64 * 60;
pub const LINUX_MAKE_IMAGE_SECS: u64 = crate::images::custom::LINUX_TYPICAL_MINUTES as u64 * 60;
const BUILD_DEFAULT_MIN: u64 = 15;

/// Record a successful run (and retain only the most recent 20 runs of its kind and key).
pub async fn record(db: &Db, kind: &str, key: &str, seconds: u64) -> LabResult<()> {
    sqlx::query(
        "INSERT INTO job_timings (kind, key, seconds, finished_at) VALUES (?1, ?2, ?3, ?4)",
    )
    .bind(kind)
    .bind(key)
    .bind(seconds as i64)
    .bind(db::fmt_ts(db::now()))
    .execute(db)
    .await
    .map_err(internal)?;
    sqlx::query(
        "DELETE FROM job_timings WHERE kind = ?1 AND key = ?2 AND id NOT IN
           (SELECT id FROM job_timings WHERE kind = ?1 AND key = ?2 ORDER BY id DESC LIMIT ?3)",
    )
    .bind(kind)
    .bind(key)
    .bind(KEEP)
    .execute(db)
    .await
    .map_err(internal)?;
    Ok(())
}

/// The median of the last [`RUNS`] runs, if there are any.
pub async fn from_history(db: &Db, kind: &str, key: &str) -> LabResult<Option<Estimate>> {
    let mut secs: Vec<i64> = sqlx::query_scalar(
        "SELECT seconds FROM job_timings WHERE kind = ?1 AND key = ?2 ORDER BY id DESC LIMIT ?3",
    )
    .bind(kind)
    .bind(key)
    .bind(i64::from(RUNS))
    .fetch_all(db)
    .await
    .map_err(internal)?;
    if secs.is_empty() {
        return Ok(None);
    }
    secs.sort_unstable();
    let n = secs.len();
    let median = if n % 2 == 1 {
        secs[n / 2]
    } else {
        i64::midpoint(secs[n / 2 - 1], secs[n / 2])
    };
    Ok(Some(Estimate {
        seconds: median.max(0) as u64,
        source: EstimateSource::History,
        runs: n as u32,
    }))
}

fn catalog(seconds: u64) -> Estimate {
    Estimate {
        seconds,
        source: EstimateSource::Catalog,
        runs: 0,
    }
}

async fn or_catalog(db: &Db, kind: &str, key: &str, seconds: u64) -> LabResult<Estimate> {
    Ok(from_history(db, kind, key)
        .await?
        .unwrap_or_else(|| catalog(seconds)))
}

/// Fill in every OS's estimates.
pub async fn fill(db: &Db, resp: &mut CatalogResponse) -> LabResult<()> {
    for o in &mut resp.os {
        o.ready = or_catalog(db, CREATE, &o.id, u64::from(o.minutes) * 60).await?;
        o.snapshot = or_catalog(db, SNAPSHOT, &o.id, SNAPSHOT_SECS).await?;
        o.build = match o.setup {
            ImageSetup::Build => Some(
                or_catalog(
                    db,
                    BUILD,
                    &o.id,
                    o.build_minutes.map_or(BUILD_DEFAULT_MIN, u64::from) * 60,
                )
                .await?,
            ),
            // A download: only what this host has seen (no typical figure).
            ImageSetup::Download => from_history(db, BUILD, &o.id).await?,
            ImageSetup::Manual => None,
        };
        o.make_image = match (o.os, o.setup) {
            (OsFamily::Windows, ImageSetup::Build) => {
                Some(or_catalog(db, MAKE_IMAGE, &o.id, MAKE_IMAGE_SECS).await?)
            }
            (OsFamily::Linux, ImageSetup::Download | ImageSetup::Build) => {
                Some(or_catalog(db, MAKE_IMAGE, &o.id, LINUX_MAKE_IMAGE_SECS).await?)
            }
            _ => None,
        };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn median_of_recent_runs_else_none() {
        let dir = tempfile::tempdir().unwrap();
        let db = db::open(&dir.path().join("t.db")).await.unwrap();
        assert_eq!(from_history(&db, CREATE, "x").await.unwrap(), None);
        for s in [360, 30, 400] {
            record(&db, CREATE, "x", s).await.unwrap();
        }
        let e = from_history(&db, CREATE, "x").await.unwrap().unwrap();
        assert_eq!(
            (e.seconds, e.source, e.runs),
            (360, EstimateSource::History, 3)
        );
        record(&db, CREATE, "x", 500).await.unwrap();
        assert_eq!(
            from_history(&db, CREATE, "x")
                .await
                .unwrap()
                .unwrap()
                .seconds,
            380
        );
        // Other kinds and keys are separate.
        assert_eq!(from_history(&db, SNAPSHOT, "x").await.unwrap(), None);
        assert_eq!(from_history(&db, CREATE, "y").await.unwrap(), None);
        // Only the last RUNS count, and only KEEP are kept.
        for _ in 0..30 {
            record(&db, CREATE, "x", 60).await.unwrap();
        }
        let e = from_history(&db, CREATE, "x").await.unwrap().unwrap();
        assert_eq!((e.seconds, e.runs), (60, RUNS));
        let kept: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM job_timings")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(kept, KEEP);
    }
}
