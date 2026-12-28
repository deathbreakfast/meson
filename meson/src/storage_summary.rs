//! Storage totals over every File table, as aggregate reads.
//!
//! Each total runs one `sum_values("size_bytes")` per File table, which Valence pushes
//! down to SQL when the table's read policy allows and otherwise checks row by row. Rows
//! the actor can't read never count.
//!
//! [`storage_summary`] with an owner is for the owner's own Storage view. Totals across
//! every owner ([`storage_summary`] with `None`, and [`storage_by_owner`]) are for jobs
//! that started as System, so both refuse any other actor instead of returning whatever
//! the table's read policy happens to allow.

use crate::generated::FileQueryAll;
use crate::query_page::{file_tables, owned_table_query};
use std::collections::BTreeMap;
use valence::{DataUsePurpose, Error, RecordId, SumGroup, Valence};

/// Files and bytes from [`storage_summary`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StorageSummary {
    /// Files counted.
    pub files: u64,
    /// Sum of their `size_bytes`.
    pub bytes: i64,
}

/// One owner's row of [`storage_by_owner`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerStorage {
    /// The `uploaded_by` user.
    pub owner: RecordId,
    /// Files and bytes for that owner.
    pub storage: StorageSummary,
}

fn add(total: &mut StorageSummary, group: &SumGroup) -> valence::Result<()> {
    total.files += group.rows;
    total.bytes = total
        .bytes
        .checked_add(group.sum)
        .ok_or_else(|| Error::Validation("storage total overflowed i64".to_string()))?;
    Ok(())
}

fn require_system(v: &Valence, what: &str) -> valence::Result<()> {
    if v.is_system() {
        Ok(())
    } else {
        Err(Error::Privacy(format!(
            "{what} across every owner is for jobs that started as System"
        )))
    }
}

/// Files and bytes for `owner`, or for every owner when `owner` is `None`.
///
/// # Errors
///
/// [`Error::Privacy`] when `owner` is `None` and the actor isn't System;
/// [`Error::Validation`] when the total overflows `i64`; otherwise Valence query failures.
pub async fn storage_summary(
    v: &Valence,
    purpose: DataUsePurpose,
    owner: Option<RecordId>,
) -> valence::Result<StorageSummary> {
    if owner.is_none() {
        require_system(v, "storage_summary")?;
    }
    let base = FileQueryAll::query(v, purpose);
    let mut total = StorageSummary::default();
    for table in file_tables() {
        let core = match &owner {
            Some(owner) => owned_table_query(&base, &table, owner).into_parts().0,
            None => {
                let (mut core, _) = base.clone().into_parts();
                core.table = table;
                core
            }
        };
        for group in core.sum_values("size_bytes", None, v, purpose).await? {
            add(&mut total, &group)?;
        }
    }
    Ok(total)
}

/// Files and bytes per `uploaded_by` owner, sorted by owner. Owners with no files are
/// left out.
///
/// # Errors
///
/// [`Error::Privacy`] when the actor isn't System; [`Error::Validation`] when a total
/// overflows `i64`; otherwise Valence query failures.
pub async fn storage_by_owner(
    v: &Valence,
    purpose: DataUsePurpose,
) -> valence::Result<Vec<OwnerStorage>> {
    require_system(v, "storage_by_owner")?;
    let base = FileQueryAll::query(v, purpose);
    let mut by_owner: BTreeMap<String, StorageSummary> = BTreeMap::new();
    for table in file_tables() {
        let (mut core, _) = base.clone().into_parts();
        core.table = table;
        for group in core
            .sum_values("size_bytes", Some("uploaded_by"), v, purpose)
            .await?
        {
            let Some(key) = group.key.clone() else {
                continue;
            };
            add(by_owner.entry(key).or_default(), &group)?;
        }
    }
    Ok(by_owner
        .into_iter()
        .map(|(key, storage)| OwnerStorage {
            owner: RecordId::parse(&key).unwrap_or_else(|| RecordId::new("user", key)),
            storage,
        })
        .collect())
}
