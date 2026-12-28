//! Keyset-paged My Files queries, filter counts and storage totals across File tables.
//!
//! Scenario IDs: `meson-file-page-keyset-happy`, `meson-file-page-counts-agree`,
//! `meson-storage-summary-matches-scan`, `meson-file-page-deep-timing`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod support;

use chrono::{DateTime, Duration, TimeZone, Utc};
use meson::generated::{
    E2eMesonFile, E2eMesonOwnedFile, FileFields, FileFileStatus, FileModel, FileQueryAll,
};
use meson::{
    file_tables, storage_by_owner, storage_summary, FileCountField, FileFilters, FilePageQuery,
    FileSortField, StorageSummary,
};
use std::collections::{BTreeMap, HashSet};
use std::time::Instant;
use support::{as_user, owner_rid, peer_rid, setup_valence, OWNER_USER_ID};
use valence::{
    DataUsePurpose, Model, QueryCore, RecordId, RecordPredicate, SortDirection, Valence,
};

const TABLES: [&str; 2] = ["e2e_meson_file", "e2e_meson_owned_file"];
const MIMES: [&str; 5] = [
    "image/png",
    "image/jpeg",
    "application/pdf",
    "text/plain",
    "video/mp4",
];
const STATUSES: [FileFileStatus; 3] = [
    FileFileStatus::Available,
    FileFileStatus::PendingVirusScan,
    FileFileStatus::Quarantined,
];

fn list_purpose() -> DataUsePurpose {
    valence::use_!(
        r"**Test:** Fixture **My Files** page list for `tests` so the suite can arrange and assert persistence behavior. CI and developers running the suite only."
    )
}

fn count_purpose() -> DataUsePurpose {
    valence::use_!(
        r"**Test:** Fixture **My Files** filter counts for `tests` so the suite can arrange and assert persistence behavior. CI and developers running the suite only."
    )
}

fn storage_purpose() -> DataUsePurpose {
    valence::use_!(
        r"**Test:** Fixture **Storage** totals for `tests` so the suite can arrange and assert persistence behavior. CI and developers running the suite only."
    )
}

fn base_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
}

/// Seed `n` rows for `owner`, alternating between the two fixture tables, with repeated
/// names, sizes, MIME types, statuses and upload times so every sort has ties.
async fn seed_rows(system: &Valence, owner: RecordId, prefix: &str, n: usize) {
    let purpose = valence::use_!(
        r"**Test:** Fixture **File** save for `tests` so the suite can arrange and assert persistence behavior. CI and developers running the suite only."
    );
    for i in 0..n {
        let name = format!("file-{:03}.dat", (i * 7) % 300);
        let mime = MIMES[i % MIMES.len()].to_string();
        let size = ((i * 37) % 1000) as i64;
        let status = STATUSES[i % STATUSES.len()].clone();
        let at = base_time() + Duration::seconds((i % 400) as i64);
        let id = format!("{prefix}-{i:05}");
        if i % 2 == 0 {
            let row = E2eMesonFile::new(
                name.clone(),
                "dat".into(),
                mime,
                size,
                name,
                status,
                owner.clone(),
                at,
                None,
            )
            .expect("E2eMesonFile::new");
            E2eMesonFile::upsert(&id, row, system, purpose)
                .await
                .expect("upsert e2e_meson_file");
        } else {
            let row = E2eMesonOwnedFile::new(
                name.clone(),
                "dat".into(),
                mime,
                size,
                name,
                status,
                owner.clone(),
                at,
                None,
            )
            .expect("E2eMesonOwnedFile::new");
            E2eMesonOwnedFile::upsert(&id, row, system, purpose)
                .await
                .expect("upsert e2e_meson_owned_file");
        }
    }
}

/// Every File row readable by `v`, read table by table with an id keyset (the row scan
/// the paged results are checked against).
async fn scan_all(v: &Valence) -> Vec<(String, FileModel)> {
    let mut out = Vec::new();
    for table in file_tables() {
        let mut last: Option<RecordId> = None;
        loop {
            let (mut core, _) = FileQueryAll::query(v, list_purpose()).into_parts();
            core.table = table.clone();
            let mut core: QueryCore = core;
            if let Some(last) = last.clone() {
                core = core.where_record("id".to_string(), RecordPredicate::GreaterThan(last));
            }
            let rows: Vec<FileModel> = core
                .order_by("id".to_string(), SortDirection::Asc)
                .limit(500)
                .execute(v, list_purpose())
                .await
                .expect("scan");
            let done = rows.len() < 500;
            last = rows.last().and_then(|r| r.id.clone());
            out.extend(rows.into_iter().map(|r| (table.clone(), r)));
            if done {
                break;
            }
        }
    }
    out
}

fn sort_text(sort: FileSortField, row: &FileModel) -> (i64, String) {
    match sort {
        FileSortField::Name => (0, row.file_name().clone()),
        FileSortField::Table => (0, String::new()),
        FileSortField::Mime => (0, row.mime_type().clone()),
        FileSortField::Size => (*row.size_bytes(), String::new()),
        FileSortField::Status => (0, row.file_status().as_str().to_string()),
        FileSortField::Uploaded => (row.uploaded_at().timestamp_micros(), String::new()),
    }
}

fn row_key(table: &str, row: &FileModel) -> String {
    format!("{table}:{}", row.id.as_ref().unwrap().id())
}

fn expected_order(
    rows: &[(String, FileModel)],
    sort: FileSortField,
    dir: SortDirection,
) -> Vec<String> {
    let mut keyed: Vec<_> = rows
        .iter()
        .map(|(t, r)| {
            (
                sort_text(sort, r),
                t.clone(),
                r.id.as_ref().unwrap().id().to_string(),
            )
        })
        .collect();
    keyed.sort();
    if dir == SortDirection::Desc {
        keyed.reverse();
    }
    keyed
        .into_iter()
        .map(|(_, t, id)| format!("{t}:{id}"))
        .collect()
}

/// Walk every page of `query` and return the row keys in page order.
async fn walk(v: &Valence, mut query: FilePageQuery) -> (Vec<String>, u64) {
    let mut keys = Vec::new();
    let mut total = None;
    loop {
        let page = FileQueryAll::page(v, list_purpose(), query.clone())
            .await
            .expect("page");
        assert_eq!(*total.get_or_insert(page.total), page.total, "total moved");
        assert!(page.rows.len() <= query.limit as usize);
        for row in &page.rows {
            assert_eq!(row.uploaded_by(), &query.owner, "foreign row on a page");
            keys.push(row_key(row.id.as_ref().unwrap().table(), row));
        }
        match page.next_cursor {
            Some(c) => query.cursor = Some(c),
            None => break,
        }
    }
    (keys, total.unwrap_or(0))
}

fn owner_rows(all: &[(String, FileModel)], owner: &RecordId) -> Vec<(String, FileModel)> {
    all.iter()
        .filter(|(_, r)| r.uploaded_by() == owner)
        .cloned()
        .collect()
}

#[tokio::test]
async fn meson_file_page_keyset_happy() {
    let system = setup_valence().await;
    seed_rows(&system, owner_rid(), "own", 2500).await;
    seed_rows(&system, peer_rid(), "peer", 60).await;
    let owner_v = as_user(&system, OWNER_USER_ID);

    let all = scan_all(&system).await;
    let mine = owner_rows(&all, &owner_rid());
    assert_eq!(mine.len(), 2500);
    for table in TABLES {
        assert!(mine.iter().filter(|(t, _)| t == table).count() > 1000);
    }

    for sort in [
        FileSortField::Name,
        FileSortField::Table,
        FileSortField::Mime,
        FileSortField::Size,
        FileSortField::Status,
        FileSortField::Uploaded,
    ] {
        for dir in [SortDirection::Asc, SortDirection::Desc] {
            let mut query = FilePageQuery::new(owner_rid());
            query.sort = sort;
            query.direction = dir;
            query.limit = 97;
            let (keys, total) = walk(&owner_v, query).await;
            assert_eq!(total, 2500, "{sort:?} {dir:?} total");
            let unique: HashSet<_> = keys.iter().collect();
            assert_eq!(unique.len(), keys.len(), "{sort:?} {dir:?} repeated a row");
            assert_eq!(
                keys,
                expected_order(&mine, sort, dir),
                "{sort:?} {dir:?} order"
            );
        }
    }

    // Filters page the same way: images that are available, 100..=800 bytes.
    let mut query = FilePageQuery::new(owner_rid());
    query.sort = FileSortField::Name;
    query.direction = SortDirection::Asc;
    query.limit = 200;
    query.filters = FileFilters {
        mime_prefixes: vec!["image".into()],
        statuses: vec![FileFileStatus::Available],
        size_min: Some(100),
        size_max: Some(800),
        ..FileFilters::default()
    };
    let want: Vec<_> = mine
        .iter()
        .filter(|(_, r)| {
            r.mime_type().starts_with("image/")
                && *r.file_status() == FileFileStatus::Available
                && (100..=800).contains(r.size_bytes())
        })
        .cloned()
        .collect();
    let (keys, total) = walk(&owner_v, query).await;
    assert_eq!(total as usize, want.len());
    assert_eq!(
        keys,
        expected_order(&want, FileSortField::Name, SortDirection::Asc)
    );

    // A cursor from one sort is refused by another.
    let mut by_name = FilePageQuery::new(owner_rid());
    by_name.sort = FileSortField::Name;
    let cursor = FileQueryAll::page(&owner_v, list_purpose(), by_name)
        .await
        .expect("page")
        .next_cursor
        .expect("more pages");
    let mut by_size = FilePageQuery::new(owner_rid());
    by_size.sort = FileSortField::Size;
    by_size.cursor = Some(cursor);
    assert!(matches!(
        FileQueryAll::page(&owner_v, list_purpose(), by_size).await,
        Err(valence::Error::Validation(_))
    ));
}

#[tokio::test]
async fn meson_file_page_counts_agree() {
    let system = setup_valence().await;
    seed_rows(&system, owner_rid(), "own", 600).await;
    seed_rows(&system, peer_rid(), "peer", 40).await;
    let owner_v = as_user(&system, OWNER_USER_ID);
    let mine = owner_rows(&scan_all(&system).await, &owner_rid());

    let base = FilePageQuery::new(owner_rid());
    let total = FileQueryAll::page(&owner_v, list_purpose(), base.clone())
        .await
        .expect("page")
        .total;
    assert_eq!(total, 600);

    for field in [
        FileCountField::Table,
        FileCountField::MimePrefix,
        FileCountField::Status,
    ] {
        let counts = base
            .counts_by(&owner_v, count_purpose(), field)
            .await
            .expect("counts");
        let mut want: BTreeMap<String, u64> = BTreeMap::new();
        for (t, r) in &mine {
            let key = match field {
                FileCountField::Table => t.clone(),
                FileCountField::MimePrefix => r.mime_type().split('/').next().unwrap().into(),
                FileCountField::Status => r.file_status().as_str().into(),
            };
            *want.entry(key).or_default() += 1;
        }
        let got: BTreeMap<String, u64> = counts.iter().map(|c| (c.key.clone(), c.files)).collect();
        assert_eq!(got, want, "{field:?} counts match a row scan");
        assert_eq!(
            got.values().sum::<u64>(),
            total,
            "{field:?} counts sum to total"
        );

        // Each count equals the total of a page filtered to that value.
        for c in &counts {
            let mut q = base.clone();
            match field {
                FileCountField::Table => q.filters.tables = vec![c.key.clone()],
                FileCountField::MimePrefix => q.filters.mime_prefixes = vec![c.key.clone()],
                FileCountField::Status => {
                    q.filters.statuses = STATUSES
                        .iter()
                        .filter(|s| s.as_str() == c.key)
                        .cloned()
                        .collect();
                }
            }
            let page = FileQueryAll::page(&owner_v, list_purpose(), q)
                .await
                .expect("filtered page");
            assert_eq!(page.total, c.files, "{field:?}={} total", c.key);
        }
    }

    // A status filter narrows the type counts but not the status menu itself.
    let mut available = base.clone();
    available.filters.statuses = vec![FileFileStatus::Available];
    let avail_total = FileQueryAll::page(&owner_v, list_purpose(), available.clone())
        .await
        .expect("page")
        .total;
    let by_mime = available
        .counts_by(&owner_v, count_purpose(), FileCountField::MimePrefix)
        .await
        .expect("mime counts");
    assert_eq!(by_mime.iter().map(|c| c.files).sum::<u64>(), avail_total);
    let by_status = available
        .counts_by(&owner_v, count_purpose(), FileCountField::Status)
        .await
        .expect("status counts");
    assert_eq!(by_status.len(), STATUSES.len());
    assert_eq!(by_status.iter().map(|c| c.files).sum::<u64>(), 600);

    // Name search and upload range filter the same way in pages and counts.
    let mut narrow = base.clone();
    narrow.filters.name_query = Some("-01".into());
    narrow.filters.uploaded_from = Some(base_time() + Duration::seconds(100));
    narrow.filters.uploaded_to = Some(base_time() + Duration::seconds(300));
    let want = mine
        .iter()
        .filter(|(_, r)| {
            r.file_name().contains("-01")
                && *r.uploaded_at() >= base_time() + Duration::seconds(100)
                && *r.uploaded_at() < base_time() + Duration::seconds(300)
        })
        .count() as u64;
    assert!(want > 0);
    let page = FileQueryAll::page(&owner_v, list_purpose(), narrow.clone())
        .await
        .expect("page");
    assert_eq!(page.total, want);
    let counts = narrow
        .counts_by(&owner_v, count_purpose(), FileCountField::Table)
        .await
        .expect("counts");
    assert_eq!(counts.iter().map(|c| c.files).sum::<u64>(), want);
}

#[tokio::test]
async fn meson_storage_summary_matches_scan() {
    let system = setup_valence().await;
    seed_rows(&system, owner_rid(), "own", 500).await;
    seed_rows(&system, peer_rid(), "peer", 120).await;
    let owner_v = as_user(&system, OWNER_USER_ID);
    let all = scan_all(&system).await;

    let sum = |rows: &[(String, FileModel)]| StorageSummary {
        files: rows.len() as u64,
        bytes: rows.iter().map(|(_, r)| *r.size_bytes()).sum(),
    };

    let mine = storage_summary(&owner_v, storage_purpose(), Some(owner_rid()))
        .await
        .expect("owner summary");
    assert_eq!(mine, sum(&owner_rows(&all, &owner_rid())));

    let everyone = storage_summary(&system, storage_purpose(), None)
        .await
        .expect("system summary");
    assert_eq!(everyone, sum(&all));

    let by_owner = storage_by_owner(&system, storage_purpose())
        .await
        .expect("by owner");
    let want: Vec<(RecordId, StorageSummary)> = [owner_rid(), peer_rid()]
        .into_iter()
        .map(|o| (o.clone(), sum(&owner_rows(&all, &o))))
        .collect();
    let got: Vec<_> = by_owner.into_iter().map(|o| (o.owner, o.storage)).collect();
    assert_eq!(got.len(), 2);
    for (o, s) in &want {
        assert!(
            got.iter().any(|(go, gs)| go.id() == o.id() && gs == s),
            "{o} missing or wrong in {got:?}"
        );
    }

    // Totals across owners are for System jobs only.
    assert!(matches!(
        storage_summary(&owner_v, storage_purpose(), None).await,
        Err(valence::Error::Validation(_))
    ));
    assert!(matches!(
        storage_by_owner(&owner_v, storage_purpose()).await,
        Err(valence::Error::Validation(_))
    ));
}

#[tokio::test]
async fn meson_file_page_deep_timing() {
    let system = setup_valence().await;
    seed_rows(&system, owner_rid(), "own", 10_000).await;
    let owner_v = as_user(&system, OWNER_USER_ID);

    let mut query = FilePageQuery::new(owner_rid());
    query.limit = 50;

    let started = Instant::now();
    let first = FileQueryAll::page(&owner_v, list_purpose(), query.clone())
        .await
        .expect("page 1");
    let page_one = started.elapsed();
    assert_eq!(first.rows.len(), 50);
    assert_eq!(first.total, 10_000);

    let mut cursor = first.next_cursor;
    for _ in 2..200 {
        query.cursor = cursor;
        cursor = FileQueryAll::page(&owner_v, list_purpose(), query.clone())
            .await
            .expect("page")
            .next_cursor;
    }
    query.cursor = cursor;
    let started = Instant::now();
    let last = FileQueryAll::page(&owner_v, list_purpose(), query)
        .await
        .expect("page 200");
    let page_two_hundred = started.elapsed();
    assert_eq!(last.rows.len(), 50);
    assert!(last.next_cursor.is_none(), "page 200 is the last page");

    eprintln!(
        "meson-file-page-deep-timing: 10,000 rows, 50 per page: page 1 {page_one:?}, page 200 {page_two_hundred:?}"
    );
}
