//! Duration estimates from this host's history. Successful jobs record how long they ran
//! (`JobCtx::time_as`), per kind of work and OS variant; an estimate is the median of the
//! last [`RUNS`] of them, or the catalog's typical figure until there are any. The catalog
//! API returns them with each OS (`CatalogOs::ready`, `build`, `snapshot`, `make_image`).

use std::collections::HashMap;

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
        "INSERT INTO job_timings (kind, key, seconds, finished_at) VALUES ($1, $2, $3, $4)",
    )
    .bind(kind)
    .bind(key)
    .bind(seconds as i64)
    .bind(db::now())
    .execute(db)
    .await
    .map_err(internal)?;
    sqlx::query(
        "DELETE FROM job_timings WHERE kind = $1 AND key = $2 AND id NOT IN
           (SELECT id FROM job_timings WHERE kind = $1 AND key = $2 ORDER BY id DESC LIMIT $3)",
    )
    .bind(kind)
    .bind(key)
    .bind(KEEP)
    .execute(db)
    .await
    .map_err(internal)?;
    Ok(())
}

fn median_estimate(mut secs: Vec<i64>) -> Option<Estimate> {
    if secs.is_empty() {
        return None;
    }
    secs.sort_unstable();
    let n = secs.len();
    let median = if n % 2 == 1 {
        secs[n / 2]
    } else {
        i64::midpoint(secs[n / 2 - 1], secs[n / 2])
    };
    Some(Estimate {
        seconds: median.max(0) as u64,
        source: EstimateSource::History,
        runs: n as u32,
    })
}

/// The median of the last [`RUNS`] runs, if there are any.
pub async fn from_history(db: &Db, kind: &str, key: &str) -> LabResult<Option<Estimate>> {
    let secs: Vec<i64> = sqlx::query_scalar(
        "SELECT seconds FROM job_timings WHERE kind = $1 AND key = $2 ORDER BY id DESC LIMIT $3",
    )
    .bind(kind)
    .bind(key)
    .bind(i64::from(RUNS))
    .fetch_all(db)
    .await
    .map_err(internal)?;
    Ok(median_estimate(secs))
}

fn catalog(seconds: u64) -> Estimate {
    Estimate {
        seconds,
        source: EstimateSource::Catalog,
        runs: 0,
    }
}

/// Fill in every OS's estimates in a single batched `GROUP BY` query.
pub async fn fill(db: &Db, resp: &mut CatalogResponse) -> LabResult<()> {
    if resp.os.is_empty() {
        return Ok(());
    }
    let keys: Vec<String> = resp.os.iter().map(|o| o.id.clone()).collect();
    let kinds: Vec<&str> = vec![CREATE, BUILD, SNAPSHOT, MAKE_IMAGE];
    let rows: Vec<(String, String, Vec<i64>)> = sqlx::query_as(
        "WITH ranked AS (
             SELECT kind, key, seconds,
                    ROW_NUMBER() OVER (PARTITION BY kind, key ORDER BY id DESC) AS rn
             FROM job_timings
             WHERE key = ANY($1) AND kind = ANY($2)
         )
         SELECT kind, key, ARRAY_AGG(seconds ORDER BY seconds) AS secs
         FROM ranked
         WHERE rn <= $3
         GROUP BY kind, key",
    )
    .bind(&keys)
    .bind(&kinds)
    .bind(i64::from(RUNS))
    .fetch_all(db)
    .await
    .map_err(internal)?;

    let mut history: HashMap<(String, String), Estimate> = HashMap::with_capacity(rows.len());
    for (kind, key, secs) in rows {
        if let Some(est) = median_estimate(secs) {
            history.insert((kind, key), est);
        }
    }

    let lookup = |kind: &str, key: &str| -> Option<Estimate> {
        history.get(&(kind.to_owned(), key.to_owned())).cloned()
    };
    let lookup_or = |kind: &str, key: &str, fallback: u64| -> Estimate {
        lookup(kind, key).unwrap_or_else(|| catalog(fallback))
    };

    for o in &mut resp.os {
        o.ready = lookup_or(CREATE, &o.id, u64::from(o.minutes) * 60);
        o.snapshot = lookup_or(SNAPSHOT, &o.id, SNAPSHOT_SECS);
        o.build = match o.setup {
            ImageSetup::Build => Some(lookup_or(
                BUILD,
                &o.id,
                o.build_minutes.map_or(BUILD_DEFAULT_MIN, u64::from) * 60,
            )),
            // A download: only what this host has seen (no typical figure).
            ImageSetup::Download => lookup(BUILD, &o.id),
            ImageSetup::Manual => None,
        };
        o.make_image = match (o.os, o.setup) {
            (OsFamily::Windows, ImageSetup::Build) => {
                Some(lookup_or(MAKE_IMAGE, &o.id, MAKE_IMAGE_SECS))
            }
            (OsFamily::Linux, ImageSetup::Download | ImageSetup::Build) => {
                Some(lookup_or(MAKE_IMAGE, &o.id, LINUX_MAKE_IMAGE_SECS))
            }
            _ => None,
        };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::images::{FakeImages, ImageCatalog as _};

    #[tokio::test]
    async fn median_of_recent_runs_else_none() {
        let db = db::TestDb::create().await.unwrap();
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
            .fetch_one(&*db)
            .await
            .unwrap();
        assert_eq!(kept, KEEP);
    }

    #[tokio::test]
    async fn batched_fill_matches_per_image_from_history() {
        let db = db::TestDb::create().await.unwrap();
        let base = FakeImages.catalog(&db).await.unwrap();
        assert!(base.os.len() >= 3);

        // Seed history across odd counts, even counts, > RUNS counts, and multiple kinds.
        let ids: Vec<String> = base.os.iter().map(|o| o.id.clone()).collect();
        for s in [120, 40, 200] {
            record(&db, CREATE, &ids[0], s).await.unwrap();
        }
        for s in [10, 20, 30, 40] {
            record(&db, SNAPSHOT, &ids[0], s).await.unwrap();
        }
        for s in 1..=15_u64 {
            record(&db, BUILD, &ids[1], s * 10).await.unwrap();
        }
        for s in [300, 600] {
            record(&db, MAKE_IMAGE, &ids[0], s).await.unwrap();
            record(&db, MAKE_IMAGE, &ids[2], s + 50).await.unwrap();
        }
        // Unrelated kind and unrelated key should be ignored.
        record(&db, "other_kind", &ids[0], 999).await.unwrap();
        record(&db, CREATE, "nonexistent-os", 999).await.unwrap();

        // Compute batched result.
        let mut batched = base.clone();
        fill(&db, &mut batched).await.unwrap();

        // Compute reference per-item result using individual `from_history` calls.
        let mut expected = base;
        for o in &mut expected.os {
            o.ready = from_history(&db, CREATE, &o.id)
                .await
                .unwrap()
                .unwrap_or_else(|| catalog(u64::from(o.minutes) * 60));
            o.snapshot = from_history(&db, SNAPSHOT, &o.id)
                .await
                .unwrap()
                .unwrap_or_else(|| catalog(SNAPSHOT_SECS));
            o.build = match o.setup {
                ImageSetup::Build => Some(
                    from_history(&db, BUILD, &o.id)
                        .await
                        .unwrap()
                        .unwrap_or_else(|| {
                            catalog(o.build_minutes.map_or(BUILD_DEFAULT_MIN, u64::from) * 60)
                        }),
                ),
                ImageSetup::Download => from_history(&db, BUILD, &o.id).await.unwrap(),
                ImageSetup::Manual => None,
            };
            o.make_image = match (o.os, o.setup) {
                (OsFamily::Windows, ImageSetup::Build) => Some(
                    from_history(&db, MAKE_IMAGE, &o.id)
                        .await
                        .unwrap()
                        .unwrap_or_else(|| catalog(MAKE_IMAGE_SECS)),
                ),
                (OsFamily::Linux, ImageSetup::Download | ImageSetup::Build) => Some(
                    from_history(&db, MAKE_IMAGE, &o.id)
                        .await
                        .unwrap()
                        .unwrap_or_else(|| catalog(LINUX_MAKE_IMAGE_SECS)),
                ),
                _ => None,
            };
        }

        assert_eq!(batched.os.len(), expected.os.len());
        for (got, want) in batched.os.iter().zip(expected.os.iter()) {
            assert_eq!(got.id, want.id);
            assert_eq!(got.ready, want.ready, "ready mismatch for {}", got.id);
            assert_eq!(
                got.snapshot, want.snapshot,
                "snapshot mismatch for {}",
                got.id
            );
            assert_eq!(got.build, want.build, "build mismatch for {}", got.id);
            assert_eq!(
                got.make_image, want.make_image,
                "make_image mismatch for {}",
                got.id
            );
        }
    }
}
