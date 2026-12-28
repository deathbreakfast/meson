//! Owner-scoped reads over every File table: one file by id, type-ahead names, and
//! keyset-paged lists with filter counts for My Files.
//!
//! Each call runs one query per File table through [`FileQueryAll`], so Valence's read
//! privacy still applies to every row, and each table can use its own indexes.
//!
//! # Paging
//!
//! [`FileQueryAll::page`] returns one page of an owner's files across every File table.
//! Each table is read with its own query, ordered by the sort field and then `id`, and
//! the results are merged by sort key, table name and id. The next page starts after
//! the last row through a keyset cursor (`(sort > x) OR (sort = x AND id > y)`), never
//! OFFSET, so page 200 costs about the same as page 1.
//!
//! ```no_run
//! use meson::generated::{FileFileStatus, FileQueryAll};
//! use meson::query_page::{FileCountField, FilePageQuery, FileSortField};
//! # async fn demo(v: &valence::Valence, owner: valence::RecordId) -> valence::Result<()> {
//! let list = valence::use_!(r"When you open **My Files**, Meson loads **one page of your files** (name, type, size, status and upload time) so you can browse them, largest first.");
//! let mut query = FilePageQuery::new(owner);
//! query.sort = FileSortField::Size;
//! query.filters.statuses = vec![FileFileStatus::Available];
//! let page = FileQueryAll::page(v, list, query.clone()).await?;
//! if let Some(cursor) = page.next_cursor {
//!     query.cursor = Some(cursor);
//!     let _next = FileQueryAll::page(v, list, query.clone()).await?;
//! }
//! let counts = valence::use_!(r"**My Files** counts **your files by type** so each filter shows how many files it would leave.");
//! let _by_type = query.counts_by(v, counts, FileCountField::MimePrefix).await?;
//! # Ok(())
//! # }
//! ```

use crate::generated::{FileFields, FileFileStatus, FileModel, FileQueryAll};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use valence::{
    DataUsePurpose, DateTimePredicate, Error, IntPredicate, KeysetValue, QueryCore, RecordId,
    RecordPredicate, SortDirection, StringPredicate, Valence, WhereClause,
};

/// Most names [`suggest_names`] returns.
pub const MAX_NAME_SUGGESTIONS: usize = 10;

/// Rows read per table while collecting distinct suggestions.
const SUGGEST_ROWS_PER_TABLE: u32 = 50;

/// Every table that implements File, from the trait registry.
pub fn file_tables() -> Vec<String> {
    valence::TraitRegistry::global()
        .tables_for_trait("File")
        .into_iter()
        .map(|t| t.to_string())
        .collect()
}

/// Owner-scoped File query over one table.
pub(crate) fn owned_table_query<'a>(
    base: &FileQueryAll<'a>,
    table: &str,
    owner: &RecordId,
) -> FileQueryAll<'a> {
    let (mut core, v) = base.clone().into_parts();
    core.table = table.to_string();
    FileQueryAll::from_parts(core, v).where_uploaded_by(RecordPredicate::Equals(owner.clone()))
}

/// Load one of `owner`'s files by its full id (`table:id`), reading only that id's table.
///
/// Returns `None` when the row is missing, belongs to someone else, is hidden by the
/// table's read policy, or the id's table isn't a File table. Callers should answer all of
/// those the same way, so a foreign id never reveals that it exists.
///
/// # Errors
///
/// Valence query failures.
pub async fn get_by_id(
    v: &Valence,
    purpose: DataUsePurpose,
    owner: &RecordId,
    id: &RecordId,
) -> valence::Result<Option<FileModel>> {
    if !file_tables().iter().any(|t| t == id.table()) {
        return Ok(None);
    }
    let base = FileQueryAll::query(v, purpose);
    let (core, v) = owned_table_query(&base, id.table(), owner).into_parts();
    let core = core.where_string(
        "id".to_string(),
        StringPredicate::Equals(id.id().to_string()),
    );
    FileQueryAll::from_parts(core, v).first().await
}

/// File names of `owner`'s files that start with `prefix`, for type-ahead.
///
/// Returns at most `limit` distinct names (capped at [`MAX_NAME_SUGGESTIONS`]), sorted.
/// An empty prefix returns nothing. Matching is case-insensitive for ASCII on SQLite and
/// case-sensitive on Postgres.
///
/// # Errors
///
/// Valence query failures.
pub async fn suggest_names(
    v: &Valence,
    purpose: DataUsePurpose,
    owner: &RecordId,
    prefix: &str,
    limit: usize,
) -> valence::Result<Vec<String>> {
    let limit = limit.min(MAX_NAME_SUGGESTIONS);
    if prefix.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let base = FileQueryAll::query(v, purpose);
    let mut names = BTreeSet::new();
    for table in file_tables() {
        let rows = owned_table_query(&base, &table, owner)
            .where_file_name(StringPredicate::StartsWith(prefix.to_string()))
            .order_by_file_name(valence::SortDirection::Asc)
            .limit(SUGGEST_ROWS_PER_TABLE)
            .await?;
        names.extend(rows.into_iter().map(|row| {
            use crate::generated::FileFields;
            row.file_name().clone()
        }));
    }
    Ok(names.into_iter().take(limit).collect())
}

/// Most rows one [`FileQueryAll::page`] call returns.
pub const MAX_PAGE_LIMIT: u32 = 200;

/// Page size [`FilePageQuery::new`] starts with.
pub const DEFAULT_PAGE_LIMIT: u32 = 50;

/// Field a [`FilePageQuery`] sorts on. Ties always break on table name, then id.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileSortField {
    /// `file_name`, in the database's text order (byte order on SQLite).
    Name,
    /// The File table the row lives in.
    Table,
    /// `mime_type`.
    Mime,
    /// `size_bytes`.
    Size,
    /// `file_status`.
    Status,
    /// `uploaded_at`, the default.
    #[default]
    Uploaded,
}

impl FileSortField {
    /// Column the sort reads, or `None` for [`Self::Table`].
    const fn column(self) -> Option<&'static str> {
        match self {
            Self::Name => Some("file_name"),
            Self::Table => None,
            Self::Mime => Some("mime_type"),
            Self::Size => Some("size_bytes"),
            Self::Status => Some("file_status"),
            Self::Uploaded => Some("uploaded_at"),
        }
    }

    /// Sort-key value of `row`.
    fn key_of(self, row: &FileModel) -> SortKey {
        match self {
            Self::Name => SortKey::Text(row.file_name().clone()),
            Self::Table => SortKey::None,
            Self::Mime => SortKey::Text(row.mime_type().clone()),
            Self::Size => SortKey::Int(*row.size_bytes()),
            Self::Status => SortKey::Text(row.file_status().as_str().to_string()),
            Self::Uploaded => SortKey::Time(*row.uploaded_at()),
        }
    }
}

/// Filters for [`FilePageQuery`]. Empty lists and `None` filter nothing.
#[derive(Debug, Clone, Default)]
pub struct FileFilters {
    /// Only these File tables.
    pub tables: Vec<String>,
    /// MIME type prefixes such as `image` or `application/pdf`. A prefix with no `/`
    /// matches that type and every subtype (`image` matches `image/png`).
    pub mime_prefixes: Vec<String>,
    /// Smallest `size_bytes`, inclusive.
    pub size_min: Option<i64>,
    /// Largest `size_bytes`, inclusive.
    pub size_max: Option<i64>,
    /// Earliest `uploaded_at`, inclusive.
    pub uploaded_from: Option<DateTime<Utc>>,
    /// Latest `uploaded_at`, exclusive.
    pub uploaded_to: Option<DateTime<Utc>>,
    /// Only these statuses.
    pub statuses: Vec<FileFileStatus>,
    /// Substring of `file_name`. Case-insensitive for ASCII on SQLite, as the backend's
    /// `LIKE` decides.
    pub name_query: Option<String>,
}

/// One page request for [`FileQueryAll::page`] and [`FilePageQuery::counts_by`].
#[derive(Debug, Clone)]
pub struct FilePageQuery {
    /// Whose files to list.
    pub owner: RecordId,
    /// Rows per page, clamped to 1 through [`MAX_PAGE_LIMIT`].
    pub limit: u32,
    /// [`FilePage::next_cursor`] from the previous page, or `None` for the first page.
    pub cursor: Option<String>,
    /// Filters every page and count applies.
    pub filters: FileFilters,
    /// Sort field.
    pub sort: FileSortField,
    /// Sort direction, for the sort field and the table and id tie-breaks alike.
    pub direction: SortDirection,
}

impl FilePageQuery {
    /// First page of `owner`'s files, newest upload first, [`DEFAULT_PAGE_LIMIT`] rows.
    #[must_use]
    pub fn new(owner: RecordId) -> Self {
        Self {
            owner,
            limit: DEFAULT_PAGE_LIMIT,
            cursor: None,
            filters: FileFilters::default(),
            sort: FileSortField::Uploaded,
            direction: SortDirection::Desc,
        }
    }
}

/// One page of files from [`FileQueryAll::page`].
#[derive(Debug, Clone)]
pub struct FilePage {
    /// Rows in sort order.
    pub rows: Vec<FileModel>,
    /// Cursor for the next page, or `None` on the last page. Opaque: pass it back in
    /// [`FilePageQuery::cursor`] with the same sort and direction.
    pub next_cursor: Option<String>,
    /// Rows matching the filters across every page.
    pub total: u64,
}

/// Field [`FilePageQuery::counts_by`] groups on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileCountField {
    /// File table name.
    Table,
    /// MIME type up to the first `/` (`image` for `image/png`).
    MimePrefix,
    /// `file_status`.
    Status,
}

/// One group of a [`FilePageQuery::counts_by`] result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCount {
    /// Table name, MIME prefix or status.
    pub key: String,
    /// Matching rows in the group.
    pub files: u64,
}

/// Sort-key value used to merge per-table results.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
enum SortKey {
    None,
    Int(i64),
    Text(String),
    Time(DateTime<Utc>),
}

impl SortKey {
    /// Predicates for `field` past this value (`>` for `Asc`) and equal to it.
    fn past_and_tie(&self, field: &str, dir: SortDirection) -> Option<(WhereClause, WhereClause)> {
        let f = field.to_string();
        let asc = dir == SortDirection::Asc;
        Some(match self {
            Self::None => return None,
            Self::Int(v) => (
                WhereClause::Int(
                    f.clone(),
                    if asc {
                        IntPredicate::GreaterThan(*v)
                    } else {
                        IntPredicate::LessThan(*v)
                    },
                ),
                WhereClause::Int(f, IntPredicate::Equals(*v)),
            ),
            Self::Text(v) => (
                WhereClause::String(
                    f.clone(),
                    if asc {
                        StringPredicate::GreaterThan(v.clone())
                    } else {
                        StringPredicate::LessThan(v.clone())
                    },
                ),
                WhereClause::String(f, StringPredicate::Equals(v.clone())),
            ),
            Self::Time(v) => (
                WhereClause::DateTime(
                    f.clone(),
                    if asc {
                        DateTimePredicate::After(*v)
                    } else {
                        DateTimePredicate::Before(*v)
                    },
                ),
                WhereClause::DateTime(f, DateTimePredicate::Equals(*v)),
            ),
        })
    }

    fn keyset_value(&self) -> Option<KeysetValue> {
        match self {
            Self::None => None,
            Self::Int(v) => Some(KeysetValue::Int(*v)),
            Self::Text(v) => Some(KeysetValue::String(v.clone())),
            Self::Time(v) => Some(KeysetValue::DateTime(*v)),
        }
    }
}

/// Decoded [`FilePage::next_cursor`]: the last row's sort key, table and bare id.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PageCursor {
    sort: FileSortField,
    desc: bool,
    key: SortKey,
    table: String,
    id: String,
}

impl PageCursor {
    fn decode(raw: &str, query: &FilePageQuery) -> valence::Result<Self> {
        let cursor: Self = serde_json::from_str(raw)
            .map_err(|_| Error::Validation("invalid file page cursor".to_string()))?;
        if cursor.sort != query.sort || cursor.desc != (query.direction == SortDirection::Desc) {
            return Err(Error::Validation(
                "file page cursor was made for a different sort".to_string(),
            ));
        }
        Ok(cursor)
    }

    fn encode(&self) -> valence::Result<String> {
        serde_json::to_string(self).map_err(Error::from)
    }
}

/// File tables a query reads: every File table, or the ones `filters.tables` names, in
/// name order.
fn query_tables(filters: &FileFilters, honor_table_filter: bool) -> Vec<String> {
    let mut tables = file_tables();
    if honor_table_filter && !filters.tables.is_empty() {
        tables.retain(|t| filters.tables.contains(t));
    }
    tables.sort();
    tables.dedup();
    tables
}

/// `owner`'s rows in `table` with every filter applied except the one `skip` names.
fn filtered_core(
    v: &Valence,
    purpose: DataUsePurpose,
    table: &str,
    owner: &RecordId,
    filters: &FileFilters,
    skip: Option<FileCountField>,
) -> QueryCore {
    let base = FileQueryAll::query(v, purpose);
    let (mut core, _) = owned_table_query(&base, table, owner).into_parts();
    if skip != Some(FileCountField::MimePrefix) && !filters.mime_prefixes.is_empty() {
        let groups = filters
            .mime_prefixes
            .iter()
            .flat_map(|p| {
                let mime = |pred| vec![WhereClause::String("mime_type".to_string(), pred)];
                if p.contains('/') {
                    vec![mime(StringPredicate::StartsWith(p.clone()))]
                } else {
                    vec![
                        mime(StringPredicate::Equals(p.clone())),
                        mime(StringPredicate::StartsWith(format!("{p}/"))),
                    ]
                }
            })
            .collect();
        core = core.where_any(groups);
    }
    if skip != Some(FileCountField::Status) && !filters.statuses.is_empty() {
        let groups = filters
            .statuses
            .iter()
            .map(|s| {
                vec![WhereClause::String(
                    "file_status".to_string(),
                    StringPredicate::Equals(s.as_str().to_string()),
                )]
            })
            .collect();
        core = core.where_any(groups);
    }
    if let Some(min) = filters.size_min {
        core = core.where_int(
            "size_bytes".to_string(),
            IntPredicate::GreaterThanOrEqual(min),
        );
    }
    if let Some(max) = filters.size_max {
        core = core.where_int("size_bytes".to_string(), IntPredicate::LessThanOrEqual(max));
    }
    if let Some(from) = filters.uploaded_from {
        core = core.where_any(vec![
            vec![WhereClause::DateTime(
                "uploaded_at".to_string(),
                DateTimePredicate::After(from),
            )],
            vec![WhereClause::DateTime(
                "uploaded_at".to_string(),
                DateTimePredicate::Equals(from),
            )],
        ]);
    }
    if let Some(to) = filters.uploaded_to {
        core = core.where_datetime("uploaded_at".to_string(), DateTimePredicate::Before(to));
    }
    if let Some(q) = filters.name_query.as_deref().filter(|q| !q.is_empty()) {
        core = core.where_string(
            "file_name".to_string(),
            StringPredicate::Contains(q.to_string()),
        );
    }
    core
}

/// Total readable rows of `core`.
async fn count_rows(core: QueryCore, v: &Valence, purpose: DataUsePurpose) -> valence::Result<u64> {
    Ok(core
        .count_values(None, v, purpose)
        .await?
        .iter()
        .map(|g| g.rows)
        .sum())
}

/// Order of two tables in the page's direction.
fn table_order(a: &str, b: &str, dir: SortDirection) -> Ordering {
    match dir {
        SortDirection::Asc => a.cmp(b),
        SortDirection::Desc => b.cmp(a),
    }
}

impl FileQueryAll<'_> {
    /// One page of `query.owner`'s files across every File table.
    ///
    /// Runs one query per File table, each ordered by the sort field and then `id` and
    /// limited to one row more than the page, and merges them by sort key, table and id.
    /// A cursor resumes after its row with a keyset predicate, never OFFSET. `total`
    /// counts every matching row with one count per table. Valence's read privacy applies
    /// to every row and every count.
    ///
    /// Paging with a sort field whose order differs between the database and Rust's byte
    /// order (a Postgres text column under a locale collation) can repeat or skip rows at
    /// table boundaries; SQLite and `C`-collated columns are safe.
    ///
    /// # Errors
    ///
    /// [`Error::Validation`] for a cursor that doesn't decode or was made for another
    /// sort; otherwise Valence query failures.
    pub async fn page(
        v: &Valence,
        purpose: DataUsePurpose,
        query: FilePageQuery,
    ) -> valence::Result<FilePage> {
        let limit = query.limit.clamp(1, MAX_PAGE_LIMIT);
        let dir = query.direction;
        let cursor = query
            .cursor
            .as_deref()
            .map(|raw| PageCursor::decode(raw, &query))
            .transpose()?;
        let column = query.sort.column();

        let mut total = 0;
        let mut rows: Vec<(SortKey, String, String, FileModel)> = Vec::new();
        for table in query_tables(&query.filters, true) {
            let core = filtered_core(v, purpose, &table, &query.owner, &query.filters, None);
            total += count_rows(core.clone(), v, purpose).await?;

            let mut core = core;
            if let Some(c) = &cursor {
                match table_order(&table, &c.table, dir) {
                    Ordering::Equal => {
                        let last = RecordId::new(table.clone(), c.id.clone());
                        core = match (column, c.key.keyset_value()) {
                            (Some(col), Some(value)) => core.after(col, value, last, dir),
                            _ => core.where_record(
                                "id".to_string(),
                                match dir {
                                    SortDirection::Asc => RecordPredicate::GreaterThan(last),
                                    SortDirection::Desc => RecordPredicate::LessThan(last),
                                },
                            ),
                        };
                    }
                    // This table sorts after the cursor's: ties on the sort key come next.
                    Ordering::Greater => {
                        if let Some((past, tie)) =
                            column.and_then(|col| c.key.past_and_tie(col, dir))
                        {
                            core = core.where_any(vec![vec![past], vec![tie]]);
                        }
                    }
                    // This table sorts before the cursor's: its ties were already paged.
                    Ordering::Less => match column.and_then(|col| c.key.past_and_tie(col, dir)) {
                        Some((past, _)) => core = core.where_any(vec![vec![past]]),
                        None => continue,
                    },
                }
            }
            if let Some(col) = column {
                core = core.order_by(col.to_string(), dir);
            }
            core = core.order_by("id".to_string(), dir).limit(limit + 1);
            let table_rows: Vec<FileModel> = core.execute(v, purpose).await?;
            for row in table_rows {
                let id = row
                    .id
                    .as_ref()
                    .map(|r| r.id().to_string())
                    .unwrap_or_default();
                rows.push((query.sort.key_of(&row), table.clone(), id, row));
            }
        }

        rows.sort_by(|a, b| {
            let ord =
                a.0.cmp(&b.0)
                    .then_with(|| a.1.cmp(&b.1))
                    .then_with(|| a.2.cmp(&b.2));
            match dir {
                SortDirection::Asc => ord,
                SortDirection::Desc => ord.reverse(),
            }
        });
        let more = rows.len() > limit as usize;
        rows.truncate(limit as usize);
        let next_cursor = match rows.last() {
            Some((key, table, id, _)) if more => Some(
                PageCursor {
                    sort: query.sort,
                    desc: dir == SortDirection::Desc,
                    key: key.clone(),
                    table: table.clone(),
                    id: id.clone(),
                }
                .encode()?,
            ),
            _ => None,
        };
        Ok(FilePage {
            rows: rows.into_iter().map(|(_, _, _, row)| row).collect(),
            next_cursor,
            total,
        })
    }
}

impl FilePageQuery {
    /// Count the owner's matching files per table, MIME prefix or status, for filter
    /// menus.
    ///
    /// Applies every filter except the one on `field` itself, so each menu lists every
    /// value the other filters leave. With no filter on `field`, the counts add up to
    /// [`FilePage::total`]. Counts run in SQL where the table's read policy allows and
    /// otherwise check each row, so they never include rows the actor can't read. The
    /// cursor, sort and limit are ignored. Groups come back sorted by key.
    ///
    /// # Errors
    ///
    /// Valence query failures.
    pub async fn counts_by(
        &self,
        v: &Valence,
        purpose: DataUsePurpose,
        field: FileCountField,
    ) -> valence::Result<Vec<FileCount>> {
        let mut counts: BTreeMap<String, u64> = BTreeMap::new();
        for table in query_tables(&self.filters, field != FileCountField::Table) {
            let core = filtered_core(v, purpose, &table, &self.owner, &self.filters, Some(field));
            match field {
                FileCountField::Table => {
                    let n = count_rows(core, v, purpose).await?;
                    if n > 0 {
                        *counts.entry(table).or_default() += n;
                    }
                }
                FileCountField::MimePrefix | FileCountField::Status => {
                    let column = if field == FileCountField::Status {
                        "file_status"
                    } else {
                        "mime_type"
                    };
                    for group in core.count_values(Some(column), v, purpose).await? {
                        let Some(key) = group.key else { continue };
                        let key = match field {
                            FileCountField::MimePrefix => {
                                key.split('/').next().unwrap_or_default().to_string()
                            }
                            _ => key,
                        };
                        *counts.entry(key).or_default() += group.rows;
                    }
                }
            }
        }
        Ok(counts
            .into_iter()
            .map(|(key, files)| FileCount { key, files })
            .collect())
    }
}
