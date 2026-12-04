//! 「耳机里的日报」(issue #102, contract 取稿方式 A): today's briefing,
//! stored in Sin90's own SQLite. One row per local date — `date` is the
//! primary key, so re-generating the same day OVERWRITES the row (and with it
//! resets every item's `heard` flag, since the stored `items` JSON is replaced
//! wholesale by [`Sin90Store::save_briefing`]).
//!
//! `items` is a JSON array of [`BriefingItem`] — `heard` lives INSIDE the JSON
//! (not a separate table) because it is per-item playback state of exactly the
//! row it belongs to; [`Sin90Store::mark_briefing_heard`] rewrites the JSON
//! under a `BEGIN IMMEDIATE` transaction, ignoring unknown ids.

use super::{Result, Sin90Store};
use serde::{Deserialize, Serialize};
use sqlx::Row;

/// One broadcast line plus its source material. `heard` is the playback
/// flag `POST /briefings/heard` sets. `domain` (e.g. `"world"`) is carried
/// through from the generate request; `#[serde(default)]` keeps rows stored
/// before the field existed readable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BriefingItem {
    pub id: String,
    pub sentence: String,
    pub title: String,
    pub url: String,
    pub heard: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
}

/// The whole briefing for one local date. `reason` is `Some("no_new_items" |
/// "nothing_matched")` only when `items` is empty — it records WHY an empty
/// briefing was produced; it is `None` for every non-empty briefing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Briefing {
    pub date: String,
    pub opening: String,
    pub items: Vec<BriefingItem>,
    pub model: String,
    pub generated_at: String,
    pub reason: Option<String>,
}

fn row_to_briefing(row: &sqlx::sqlite::SqliteRow) -> Result<Briefing> {
    let items: Vec<BriefingItem> = serde_json::from_str(&row.get::<String, _>("items"))?;
    Ok(Briefing {
        date: row.get("date"),
        opening: row.get("opening"),
        items,
        model: row.get("model"),
        generated_at: row.get("generated_at"),
        reason: row.get("reason"),
    })
}

impl Sin90Store {
    /// Insert or OVERWRITE the briefing for `b.date` (same-day regenerate:
    /// the whole row, including every item's `heard` flag, is replaced).
    pub async fn save_briefing(&self, b: &Briefing) -> Result<()> {
        let items = serde_json::to_string(&b.items)?;
        sqlx::query(
            "INSERT INTO sin90_briefings (date, opening, items, model, generated_at, reason)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT(date) DO UPDATE SET
                 opening = excluded.opening,
                 items = excluded.items,
                 model = excluded.model,
                 generated_at = excluded.generated_at,
                 reason = excluded.reason",
        )
        .bind(&b.date)
        .bind(&b.opening)
        .bind(&items)
        .bind(&b.model)
        .bind(&b.generated_at)
        .bind(&b.reason)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// The briefing for `date`, or `None` when none was ever generated.
    pub async fn get_briefing(&self, date: &str) -> Result<Option<Briefing>> {
        let row = sqlx::query(
            "SELECT date, opening, items, model, generated_at, reason
             FROM sin90_briefings WHERE date = ?",
        )
        .bind(date)
        .fetch_optional(self.pool())
        .await?;
        row.as_ref().map(row_to_briefing).transpose()
    }

    /// Mark `ids` as heard in `date`'s briefing; unknown ids are ignored.
    /// Returns the updated briefing, or `None` when `date` has no briefing.
    /// The read-modify-write of the `items` JSON runs inside ONE
    /// `BEGIN IMMEDIATE` transaction so two concurrent `heard` calls cannot
    /// lose each other's flags.
    pub async fn mark_briefing_heard(
        &self,
        date: &str,
        ids: &[String],
    ) -> Result<Option<Briefing>> {
        let mut tx = self.pool().begin_with("BEGIN IMMEDIATE").await?;
        let row = sqlx::query(
            "SELECT date, opening, items, model, generated_at, reason
             FROM sin90_briefings WHERE date = ?",
        )
        .bind(date)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.commit().await?;
            return Ok(None);
        };
        let mut b = row_to_briefing(&row)?;
        for item in &mut b.items {
            if ids.iter().any(|id| id == &item.id) {
                item.heard = true;
            }
        }
        let items = serde_json::to_string(&b.items)?;
        sqlx::query("UPDATE sin90_briefings SET items = ? WHERE date = ?")
            .bind(&items)
            .bind(date)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(b))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, heard: bool) -> BriefingItem {
        BriefingItem {
            id: id.to_string(),
            sentence: format!("{id} 的一句话。"),
            title: format!("{id} 标题"),
            url: format!("https://blog.mushroom.cv/blog/{id}/"),
            heard,
            domain: None,
        }
    }

    fn briefing(date: &str, ids: &[&str]) -> Briefing {
        Briefing {
            date: date.to_string(),
            opening: format!("12 月 4 日，今天 {} 条。", ids.len()),
            items: ids.iter().map(|id| item(id, false)).collect(),
            model: "test-model".to_string(),
            generated_at: "2026-12-04T08:31:02+07:00".to_string(),
            reason: None,
        }
    }

    #[tokio::test]
    async fn briefing_save_then_get_round_trips() {
        let store = Sin90Store::open_memory().await.unwrap();
        assert!(store.get_briefing("2026-12-04").await.unwrap().is_none());
        let b = briefing("2026-12-04", &["a", "b"]);
        store.save_briefing(&b).await.unwrap();
        assert_eq!(store.get_briefing("2026-12-04").await.unwrap(), Some(b));
    }

    /// Same-day regenerate: the row is OVERWRITTEN, and any `heard` flags the
    /// old row carried are reset (the new `items` JSON replaces the old one).
    #[tokio::test]
    async fn briefing_same_day_regenerate_overwrites_and_resets_heard() {
        let store = Sin90Store::open_memory().await.unwrap();
        store
            .save_briefing(&briefing("2026-12-04", &["a", "b"]))
            .await
            .unwrap();
        let heard = store
            .mark_briefing_heard("2026-12-04", &["a".to_string()])
            .await
            .unwrap()
            .unwrap();
        assert!(heard.items.iter().find(|i| i.id == "a").unwrap().heard);

        let mut regen = briefing("2026-12-04", &["c"]);
        regen.model = "other-model".to_string();
        store.save_briefing(&regen).await.unwrap();
        let got = store.get_briefing("2026-12-04").await.unwrap().unwrap();
        assert_eq!(got.items.len(), 1);
        assert_eq!(got.items[0].id, "c");
        assert!(!got.items[0].heard, "regenerate must reset heard");
        assert_eq!(got.model, "other-model");
    }

    /// `heard` marks only known ids; unknown ids are ignored, and a date with
    /// no briefing returns `None` (the HTTP layer maps that to 404).
    #[tokio::test]
    async fn briefing_mark_heard_ignores_unknown_ids_and_missing_date() {
        let store = Sin90Store::open_memory().await.unwrap();
        assert!(store
            .mark_briefing_heard("2026-12-04", &["a".to_string()])
            .await
            .unwrap()
            .is_none());

        store
            .save_briefing(&briefing("2026-12-04", &["a", "b"]))
            .await
            .unwrap();
        let got = store
            .mark_briefing_heard(
                "2026-12-04",
                &["b".to_string(), "no-such-id".to_string()],
            )
            .await
            .unwrap()
            .unwrap();
        assert!(!got.items.iter().find(|i| i.id == "a").unwrap().heard);
        assert!(got.items.iter().find(|i| i.id == "b").unwrap().heard);
        // And the flag is durable, not just in the returned copy.
        let reread = store.get_briefing("2026-12-04").await.unwrap().unwrap();
        assert!(reread.items.iter().find(|i| i.id == "b").unwrap().heard);
    }

    /// An empty-items briefing (reason `no_new_items`/`nothing_matched`) is a
    /// real row too — `today` must return it, not 404.
    #[tokio::test]
    async fn briefing_empty_items_with_reason_is_stored() {
        let store = Sin90Store::open_memory().await.unwrap();
        let mut b = briefing("2026-12-04", &[]);
        b.reason = Some("no_new_items".to_string());
        store.save_briefing(&b).await.unwrap();
        let got = store.get_briefing("2026-12-04").await.unwrap().unwrap();
        assert!(got.items.is_empty());
        assert_eq!(got.reason.as_deref(), Some("no_new_items"));
    }

    /// `domain` round-trips through the items JSON, and a row stored WITHOUT
    /// the field (pre-domain rows) still deserializes with `domain: None`.
    #[tokio::test]
    async fn briefing_item_domain_round_trips_and_old_rows_default_to_none() {
        let store = Sin90Store::open_memory().await.unwrap();
        let mut b = briefing("2026-12-04", &["a"]);
        b.items[0].domain = Some("world".to_string());
        store.save_briefing(&b).await.unwrap();
        let got = store.get_briefing("2026-12-04").await.unwrap().unwrap();
        assert_eq!(got.items[0].domain.as_deref(), Some("world"));

        // Simulate a pre-domain row: items JSON without the `domain` key.
        sqlx::query("UPDATE sin90_briefings SET items = ? WHERE date = ?")
            .bind(r#"[{"id":"a","sentence":"甲。","title":"a 标题","url":"https://x/","heard":false}]"#)
            .bind("2026-12-04")
            .execute(store.pool())
            .await
            .unwrap();
        let old = store.get_briefing("2026-12-04").await.unwrap().unwrap();
        assert_eq!(old.items[0].domain, None);
    }

    /// Guard against a `row_to_briefing` regression that would silently drop
    /// the `reason` column (the empty-briefing wire contract carries it).
    #[tokio::test]
    async fn briefing_reason_column_round_trips_both_ways() {
        let store = Sin90Store::open_memory().await.unwrap();
        let mut b = briefing("2026-12-04", &["a"]);
        assert_eq!(b.reason, None);
        store.save_briefing(&b).await.unwrap();
        assert_eq!(
            store
                .get_briefing("2026-12-04")
                .await
                .unwrap()
                .unwrap()
                .reason,
            None
        );
        b.reason = Some("nothing_matched".to_string());
        b.items.clear();
        store.save_briefing(&b).await.unwrap();
        assert_eq!(
            store
                .get_briefing("2026-12-04")
                .await
                .unwrap()
                .unwrap()
                .reason,
            Some("nothing_matched".to_string())
        );
    }
}
