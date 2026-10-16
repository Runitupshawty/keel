//! Collections: named, hand-ordered lists of files and folders from any source (an album of
//! photos from three drives, the documents for a trip). Kept in `library.db`; an item is a
//! record like a recent, so a move or rename the index records keeps it, and an item whose
//! record is gone is dropped when the collection is read. Collections and their items sync
//! to paired devices (`crate::sync`); their order does not.

use crate::library::RecordRef;
use crate::{Library, LibraryHit, SourceId};
use anyhow::{Context, Result};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

pub type CollectionId = i64;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Collection {
    pub id: CollectionId,
    pub name: String,
    /// Items, gone records included until the collection is next read.
    pub items: usize,
}

/// The rule received names follow too, so every collection can sync.
fn check_name(name: &str) -> Result<()> {
    anyhow::ensure!(crate::valid_tag_name(name), "invalid name {name:?}");
    Ok(())
}

impl Library {
    /// Every collection, by name.
    pub fn collections(&self) -> Result<Vec<Collection>> {
        let c = self.shared.db.get()?;
        let mut stmt = c.prepare(
            "SELECT id, name, (SELECT count(*) FROM collection_item WHERE collection = id)
             FROM collection ORDER BY name COLLATE NOCASE, id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Collection {
                id: r.get(0)?,
                name: r.get(1)?,
                items: r.get::<_, i64>(2)? as usize,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn collection_exists(&self, id: CollectionId) -> Result<()> {
        let found: Option<i64> = self
            .shared
            .db
            .get()?
            .query_row("SELECT id FROM collection WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .optional()?;
        found
            .map(|_| ())
            .with_context(|| format!("no collection {id}"))
    }

    /// Names are unique (case-insensitively).
    pub fn create_collection(&self, name: &str) -> Result<CollectionId> {
        check_name(name)?;
        let c = self.shared.db.get()?;
        c.execute("INSERT INTO collection(name) VALUES (?1)", [name])
            .with_context(|| format!("collection {name:?} already exists"))?;
        let id = c.last_insert_rowid();
        self.log_sync(vec![self.collection_change(id)?])?;
        Ok(id)
    }

    /// The collection's stable id (the same on every device it syncs to).
    pub(crate) fn collection_uid(&self, id: CollectionId) -> Result<String> {
        self.shared
            .db
            .get()?
            .query_row("SELECT uid FROM collection WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .with_context(|| format!("no collection {id}"))
    }

    pub fn rename_collection(&self, id: CollectionId, name: &str) -> Result<()> {
        check_name(name)?;
        self.collection_exists(id)?;
        self.shared
            .db
            .get()?
            .execute(
                "UPDATE collection SET name = ?2 WHERE id = ?1",
                params![id, name],
            )
            .with_context(|| format!("collection {name:?} already exists"))?;
        self.log_sync(vec![self.collection_change(id)?])
    }

    /// Deletes a collection (never its files).
    pub fn delete_collection(&self, id: CollectionId) -> Result<()> {
        let uid = self.collection_uid(id)?;
        self.delete_collection_rows(id)?;
        self.log_collection_deleted(&uid)
    }

    /// `delete_collection` without the sync log.
    pub(crate) fn delete_collection_rows(&self, id: CollectionId) -> Result<()> {
        let mut c = self.shared.db.get()?;
        let tx = c.transaction()?;
        tx.execute("DELETE FROM collection_item WHERE collection = ?1", [id])?;
        let n = tx.execute("DELETE FROM collection WHERE id = ?1", [id])?;
        anyhow::ensure!(n == 1, "no collection {id}");
        tx.commit()?;
        Ok(())
    }

    /// The items in order, as records (gone ones included).
    pub(crate) fn item_refs(&self, id: CollectionId) -> Result<Vec<RecordRef>> {
        item_refs_in(&*self.shared.db.get()?, id)
    }

    /// Reads the collection's items, lets `edit` change them, and writes them back, all in
    /// one immediate transaction: a sync apply (on another thread) adding or taking items
    /// at the same time cannot lose this change or have its own lost.
    fn edit_items<T>(
        &self,
        id: CollectionId,
        edit: impl FnOnce(Vec<RecordRef>) -> (Vec<RecordRef>, T),
    ) -> Result<T> {
        let mut c = self.shared.db.get()?;
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (items, out) = edit(item_refs_in(&tx, id)?);
        write_items_in(&tx, id, &items)?;
        tx.commit()?;
        Ok(out)
    }

    /// Appends records at the end; ones already in the collection stay where they are.
    /// Returns how many were added.
    pub fn add_to_collection(&self, id: CollectionId, records: &[RecordRef]) -> Result<usize> {
        let added = self.add_items(id, records)?;
        let uid = self.collection_uid(id)?;
        self.log_sync(self.member_changes(&uid, &added, true)?)?;
        Ok(added.len())
    }

    /// `add_to_collection` without the sync log: the records added.
    pub(crate) fn add_items(
        &self,
        id: CollectionId,
        records: &[RecordRef],
    ) -> Result<Vec<RecordRef>> {
        self.collection_exists(id)?;
        self.edit_items(id, |mut items| {
            let before = items.len();
            for r in records {
                if !items.contains(r) {
                    items.push(r.clone());
                }
            }
            let added = items[before..].to_vec();
            (items, added)
        })
    }

    /// Takes records out of the collection (never touching the files); returns how many.
    pub fn remove_from_collection(&self, id: CollectionId, records: &[RecordRef]) -> Result<usize> {
        let removed = self.remove_items(id, records)?;
        let uid = self.collection_uid(id)?;
        self.log_sync(self.member_changes(&uid, &removed, false)?)?;
        Ok(removed.len())
    }

    /// `remove_from_collection` without the sync log: the records taken out.
    pub(crate) fn remove_items(
        &self,
        id: CollectionId,
        records: &[RecordRef],
    ) -> Result<Vec<RecordRef>> {
        self.collection_exists(id)?;
        self.edit_items(id, |items| {
            let (removed, kept): (Vec<RecordRef>, Vec<RecordRef>) =
                items.into_iter().partition(|r| records.contains(r));
            (kept, removed)
        })
    }

    /// Moves `records` (in their collection order) to just before `before`, or to the end
    /// when it is None (or one of the moved records, or not in the collection). Records not
    /// in the collection are ignored.
    pub fn move_in_collection(
        &self,
        id: CollectionId,
        records: &[RecordRef],
        before: Option<&RecordRef>,
    ) -> Result<()> {
        self.collection_exists(id)?;
        self.edit_items(id, |items| {
            let (moved, mut rest): (Vec<RecordRef>, Vec<RecordRef>) =
                items.into_iter().partition(|r| records.contains(r));
            let at = before
                .and_then(|b| rest.iter().position(|r| r == b))
                .unwrap_or(rest.len());
            rest.splice(at..at, moved);
            (rest, ())
        })
    }

    /// The collection's files and folders in its order. Items whose record is gone (its
    /// source removed, or the file left the index) are forgotten.
    pub fn collection_items(&self, id: CollectionId) -> Result<Vec<LibraryHit>> {
        self.collection_exists(id)?;
        let mut hits = Vec::new();
        let mut gone = Vec::new();
        for r in self.item_refs(id)? {
            match self.record(&r)? {
                Some(hit) => hits.push(hit),
                None => gone.push(r),
            }
        }
        if !gone.is_empty() {
            let c = self.shared.db.get()?;
            for r in gone {
                c.execute(
                    "DELETE FROM collection_item
                     WHERE collection = ?1 AND source = ?2 AND record = ?3",
                    params![id, r.source.0, r.id],
                )?;
            }
        }
        Ok(hits)
    }
}

/// The collection's items in order, as records (gone ones included).
fn item_refs_in(c: &rusqlite::Connection, id: CollectionId) -> Result<Vec<RecordRef>> {
    let mut stmt =
        c.prepare("SELECT source, record FROM collection_item WHERE collection = ?1 ORDER BY pos")?;
    let rows = stmt.query_map([id], |r| {
        Ok(RecordRef {
            source: SourceId(r.get(0)?),
            id: r.get(1)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Writes the collection's items as exactly `items`, in that order.
fn write_items_in(tx: &rusqlite::Transaction, id: CollectionId, items: &[RecordRef]) -> Result<()> {
    tx.execute("DELETE FROM collection_item WHERE collection = ?1", [id])?;
    let mut ins = tx.prepare(
        "INSERT OR IGNORE INTO collection_item(collection, source, record, pos)
         VALUES (?1, ?2, ?3, ?4)",
    )?;
    for (pos, r) in items.iter().enumerate() {
        ins.execute(params![id, r.source.0, r.id, pos as i64])?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "collections_tests.rs"]
mod tests;
