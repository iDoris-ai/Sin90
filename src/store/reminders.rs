//! 定时提醒（Reminder）：给一件事设时间，到点提醒，可一次性也可周期性。
//!
//! 与 Routine 走同一条通路，不另造机制：
//!
//! - 写操作在同一事务里写 `sin90_outbox`（`scheduler.upsert` /
//!   `scheduler.delete`），由 `adapter_agent24::reconciler` 落到内核调度器；
//! - 内核到点回调 `POST /_a24/scheduler/fired`，[`Sin90Store::record_reminder_fire`]
//!   按 `fire_id` 去重记一条回执，HTTP 层据此发 `reminder.due`。
//!
//! 内核 schedule key 是 `reminder.<id 小写>`（`sin90_reminders.id` 是大写的
//! Crockford Base32 ulid，内核 key 只接受 `[a-z0-9._-]{1,128}`，做法同
//! [`super::repo::routine_kernel_key`]）；outbox 的 `dedup_key` 是
//! `reminder:<id>`。两者都与 Routine 的 `routine.` / `routine:` 前缀不相交。
//!
//! 一次性提醒（`repeat: none`）用内核的 `at` 规格；周期性提醒用 `cron` + `tz`，
//! cron 由 `at` 在 `tz` 下的本地时间推出（[`derive_cron`]）。星期字段写英文
//! 名（`MON`..`SUN`）而不是数字：内核用的 `cron` crate 是 `1 = 周日`，与
//! POSIX 不同，见 `core::util::validate_cron` 的说明。

use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::Row;

use super::repo::{append_event, from_wire, to_wire, upsert_outbox, Tx};
use super::{Result, Sin90Store, StoreError};
use crate::core::{now_iso8601, ulid, validate_cron, validate_tz, FireTrigger};

/// 提醒在内核调度器里的 key 前缀。`scheduler_fired` 和对账器都按它认出
/// 「这是提醒，不是 Routine」。
pub(crate) const REMINDER_KEY_PREFIX: &str = "reminder.";

const TITLE_MAX_CHARS: usize = 200;
const NOTE_MAX_CHARS: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderRepeat {
    None,
    Daily,
    Weekly,
    Monthly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderStatus {
    Active,
    Done,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reminder {
    pub id: String,
    pub title: String,
    pub note: Option<String>,
    pub task_id: Option<String>,
    pub repeat: ReminderRepeat,
    /// RFC 3339，带时区偏移，原样保存调用方给的写法。
    pub at: String,
    pub tz: Option<String>,
    /// 服务端推导；`repeat: none` 时为 `None`。
    pub cron: Option<String>,
    pub status: ReminderStatus,
    pub last_fired_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// `POST /reminders` 的请求体。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewReminder {
    pub title: String,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub task_id: Option<String>,
    pub repeat: ReminderRepeat,
    pub at: String,
    #[serde(default)]
    pub tz: Option<String>,
}

/// `PATCH /reminders/{id}` 的请求体。缺省的键表示不动；`note` / `tz` 传
/// `null` 表示清空。`status` 只接受 `cancelled` 和 `active`（`done` 只能由
/// 到点产生）。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ReminderPatch {
    pub title: Option<String>,
    #[serde(deserialize_with = "crate::core::types::deserialize_double_option")]
    pub note: Option<Option<String>>,
    pub repeat: Option<ReminderRepeat>,
    pub at: Option<String>,
    #[serde(deserialize_with = "crate::core::types::deserialize_double_option")]
    pub tz: Option<Option<String>>,
    pub status: Option<ReminderStatus>,
}

/// [`Sin90Store::update_reminder`] 的结果；`changed` 为空表示这次 PATCH 什么
/// 都没改（没写事件，也没碰 outbox）。
#[derive(Debug, Clone)]
pub struct ReminderUpdate {
    pub reminder: Reminder,
    pub changed: Vec<&'static str>,
}

/// `GET /reminders` 的过滤条件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReminderFilter {
    All,
    Status(ReminderStatus),
}

/// [`Sin90Store::record_reminder_fire`] 的结果。每一种都不是投递失败，HTTP
/// 层一律回 2xx（内核把非 2xx 当失败重试）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReminderFireOutcome {
    /// 第一次见到这个 `fire_id`：已记回执、更新 `last_fired_at`，一次性的
    /// 已置为 `done`。HTTP 层据此发 `reminder.due`。
    Due(ReminderDue),
    /// 同一个 `fire_id` 已经记过，什么都没写。
    Duplicate { reminder_id: String },
    /// key 不是 `reminder.<id>`，或没有这条提醒（已删除）。
    Unknown,
    /// 提醒存在但不是 `active`（已取消，或一次性的已完成），不发事件。
    Inactive {
        reminder_id: String,
        status: ReminderStatus,
    },
}

/// `reminder.due` 事件要用的字段，取自到点那一刻的提醒。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReminderDue {
    pub reminder_id: String,
    pub title: String,
    pub note: Option<String>,
    pub repeat: ReminderRepeat,
}

/// 内核 schedule key：`reminder.<id 小写>`。
pub(crate) fn reminder_kernel_key(id: &str) -> String {
    format!("{REMINDER_KEY_PREFIX}{}", id.to_ascii_lowercase())
}

/// `sin90_outbox.dedup_key`：`reminder:<id>`。
pub(crate) fn reminder_dedup_key(id: &str) -> String {
    format!("reminder:{id}")
}

fn weekday_name(day: jiff::civil::Weekday) -> &'static str {
    use jiff::civil::Weekday;
    match day {
        Weekday::Monday => "MON",
        Weekday::Tuesday => "TUE",
        Weekday::Wednesday => "WED",
        Weekday::Thursday => "THU",
        Weekday::Friday => "FRI",
        Weekday::Saturday => "SAT",
        Weekday::Sunday => "SUN",
    }
}

/// 由首次时刻在 `tz` 下的本地时间推出 5 段 cron：daily `M H * * *`、
/// weekly `M H * * <星期名>`、monthly `M H D * *`；`none` 没有 cron。
pub(crate) fn derive_cron(
    repeat: ReminderRepeat,
    at: jiff::Timestamp,
    tz: &jiff::tz::TimeZone,
) -> Option<String> {
    let local = at.to_zoned(tz.clone());
    let (minute, hour) = (local.minute(), local.hour());
    match repeat {
        ReminderRepeat::None => None,
        ReminderRepeat::Daily => Some(format!("{minute} {hour} * * *")),
        ReminderRepeat::Weekly => Some(format!(
            "{minute} {hour} * * {}",
            weekday_name(local.weekday())
        )),
        ReminderRepeat::Monthly => Some(format!("{minute} {hour} {} * *", local.day())),
    }
}

fn parse_at(at: &str) -> Result<jiff::Timestamp> {
    at.parse::<jiff::Timestamp>().map_err(|e| {
        StoreError::Invalid(format!(
            "at must be an RFC 3339 timestamp with a UTC offset (e.g. 2026-12-15T10:00:00+08:00): {e}"
        ))
    })
}

fn clean_title(raw: &str) -> Result<String> {
    let title = raw.trim();
    let chars = title.chars().count();
    if chars == 0 || chars > TITLE_MAX_CHARS {
        return Err(StoreError::Invalid(format!(
            "title must be 1..={TITLE_MAX_CHARS} characters after trimming"
        )));
    }
    Ok(title.to_string())
}

/// 去掉首尾空白；空串当作没有备注。
fn clean_note(raw: Option<&str>) -> Result<Option<String>> {
    let Some(note) = raw.map(str::trim).filter(|n| !n.is_empty()) else {
        return Ok(None);
    };
    if note.chars().count() > NOTE_MAX_CHARS {
        return Err(StoreError::Invalid(format!(
            "note must be at most {NOTE_MAX_CHARS} characters"
        )));
    }
    Ok(Some(note.to_string()))
}

/// 校验过的时间设定：原样的 `at`、时区、推导出的 cron，以及给内核的
/// `at` 规格用的 UTC 写法。
struct Timing {
    at: String,
    at_utc: String,
    tz: Option<String>,
    cron: Option<String>,
}

fn resolve_timing(repeat: ReminderRepeat, at: &str, tz: Option<&str>) -> Result<Timing> {
    let at = at.trim();
    let instant = parse_at(at)?;
    let tz = tz.map(str::trim).filter(|t| !t.is_empty());
    if let Some(name) = tz {
        validate_tz(name).map_err(StoreError::Invalid)?;
    }
    let cron = match (repeat, tz) {
        (ReminderRepeat::None, _) => None,
        (_, None) => {
            return Err(StoreError::Invalid(
                "tz (an IANA timezone) is required for a repeating reminder".into(),
            ))
        }
        (_, Some(name)) => {
            let zone = jiff::tz::TimeZone::get(name)
                .map_err(|e| StoreError::Invalid(format!("unknown IANA timezone {name:?}: {e}")))?;
            let cron = derive_cron(repeat, instant, &zone);
            if let Some(expr) = &cron {
                validate_cron(expr).map_err(StoreError::Internal)?;
            }
            cron
        }
    };
    Ok(Timing {
        at: at.to_string(),
        at_utc: instant.to_string(),
        tz: tz.map(str::to_string),
        cron,
    })
}

/// `scheduler.upsert` 的 `desired`：一次性 `{key, spec: {at}, enabled}`，
/// 周期性 `{key, spec: {cron, tz}, enabled}`（后者与 Routine 同形）。
fn upsert_desired(id: &str, timing: &Timing) -> serde_json::Value {
    let spec = match (&timing.cron, &timing.tz) {
        (Some(cron), Some(tz)) => json!({"cron": cron, "tz": tz}),
        _ => json!({"at": timing.at_utc}),
    };
    json!({"key": reminder_kernel_key(id), "spec": spec, "enabled": true})
}

fn delete_desired(id: &str) -> serde_json::Value {
    json!({"key": reminder_kernel_key(id)})
}

const REMINDER_COLUMNS: &str = "id, title, note, task_id, repeat, at, tz, cron, status, \
                                last_fired_at, created_at, updated_at";

fn row_to_reminder(r: &sqlx::sqlite::SqliteRow) -> Result<Reminder> {
    Ok(Reminder {
        id: r.get("id"),
        title: r.get("title"),
        note: r.get("note"),
        task_id: r.get("task_id"),
        repeat: from_wire(&r.get::<String, _>("repeat"))?,
        at: r.get("at"),
        tz: r.get("tz"),
        cron: r.get("cron"),
        status: from_wire(&r.get::<String, _>("status"))?,
        last_fired_at: r.get("last_fired_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

async fn fetch_reminder(tx: &mut Tx<'_>, id: &str) -> Result<Reminder> {
    let row = sqlx::query(&format!(
        "SELECT {REMINDER_COLUMNS} FROM sin90_reminders WHERE id = ?"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| StoreError::NotFound(format!("reminder {id}")))?;
    row_to_reminder(&row)
}

impl Sin90Store {
    /// 新建一条 `active` 提醒，并在同一事务里写 `scheduler.upsert`。
    pub async fn create_reminder(&self, new: &NewReminder) -> Result<Reminder> {
        let title = clean_title(&new.title)?;
        let note = clean_note(new.note.as_deref())?;
        let timing = resolve_timing(new.repeat, &new.at, new.tz.as_deref())?;

        let mut tx = self.pool().begin_with("BEGIN IMMEDIATE").await?;
        if let Some(task_id) = &new.task_id {
            let found = sqlx::query("SELECT 1 FROM sin90_tasks WHERE id = ?")
                .bind(task_id)
                .fetch_optional(&mut *tx)
                .await?;
            if found.is_none() {
                return Err(StoreError::NotFound(format!("task {task_id}")));
            }
        }

        let id = ulid();
        let now = now_iso8601();
        let reminder = Reminder {
            id: id.clone(),
            title,
            note,
            task_id: new.task_id.clone(),
            repeat: new.repeat,
            at: timing.at.clone(),
            tz: timing.tz.clone(),
            cron: timing.cron.clone(),
            status: ReminderStatus::Active,
            last_fired_at: None,
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        sqlx::query(
            "INSERT INTO sin90_reminders
                 (id, title, note, task_id, repeat, at, tz, cron, status, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'active', ?, ?)",
        )
        .bind(&reminder.id)
        .bind(&reminder.title)
        .bind(&reminder.note)
        .bind(&reminder.task_id)
        .bind(to_wire(&reminder.repeat)?)
        .bind(&reminder.at)
        .bind(&reminder.tz)
        .bind(&reminder.cron)
        .bind(&now)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
        append_event(
            &mut tx,
            "reminder",
            &id,
            "created",
            None,
            Some("active"),
            &serde_json::to_value(&reminder)?,
            &now,
        )
        .await?;
        upsert_outbox(
            &mut tx,
            "scheduler.upsert",
            &reminder_dedup_key(&id),
            &upsert_desired(&id, &timing),
        )
        .await?;
        tx.commit().await?;
        self.notify.notify_one();
        Ok(reminder)
    }

    /// 按 `at` 的时刻升序（同刻按创建先后）。
    pub async fn list_reminders(&self, filter: ReminderFilter) -> Result<Vec<Reminder>> {
        let rows = match filter {
            ReminderFilter::All => {
                sqlx::query(&format!(
                    "SELECT {REMINDER_COLUMNS} FROM sin90_reminders ORDER BY created_at, rowid"
                ))
                .fetch_all(self.pool())
                .await?
            }
            ReminderFilter::Status(status) => {
                sqlx::query(&format!(
                    "SELECT {REMINDER_COLUMNS} FROM sin90_reminders WHERE status = ?
                     ORDER BY created_at, rowid"
                ))
                .bind(to_wire(&status)?)
                .fetch_all(self.pool())
                .await?
            }
        };
        let mut keyed = Vec::with_capacity(rows.len());
        for row in &rows {
            let reminder = row_to_reminder(row)?;
            // `at` 写入前都校验过；万一解析不了就排到最后，不让整个列表失败。
            let instant = reminder
                .at
                .parse::<jiff::Timestamp>()
                .unwrap_or(jiff::Timestamp::MAX);
            keyed.push((instant, reminder));
        }
        // 稳定排序：同一时刻保持上面 SQL 的创建顺序。
        keyed.sort_by_key(|(instant, _)| *instant);
        Ok(keyed.into_iter().map(|(_, reminder)| reminder).collect())
    }

    /// 改 title / note / repeat / at / tz，或把 status 改为 `cancelled` /
    /// `active`。只要时间设定或 status 变了，就在同一事务里重写 outbox：
    /// 改完是 `active` 写 `scheduler.upsert`，否则写 `scheduler.delete`。
    pub async fn update_reminder(&self, id: &str, patch: &ReminderPatch) -> Result<ReminderUpdate> {
        if patch.status == Some(ReminderStatus::Done) {
            return Err(StoreError::Invalid(
                "status can only be set to cancelled or active".into(),
            ));
        }
        let mut tx = self.pool().begin_with("BEGIN IMMEDIATE").await?;
        let current = fetch_reminder(&mut tx, id).await?;

        let title = match &patch.title {
            Some(t) => clean_title(t)?,
            None => current.title.clone(),
        };
        let note = match &patch.note {
            Some(n) => clean_note(n.as_deref())?,
            None => current.note.clone(),
        };
        let repeat = patch.repeat.unwrap_or(current.repeat);
        let at = patch.at.as_deref().unwrap_or(&current.at);
        let tz = match &patch.tz {
            Some(t) => t.as_deref(),
            None => current.tz.as_deref(),
        };
        let timing = resolve_timing(repeat, at, tz)?;
        let status = patch.status.unwrap_or(current.status);

        let mut changed: Vec<&'static str> = Vec::new();
        if title != current.title {
            changed.push("title");
        }
        if note != current.note {
            changed.push("note");
        }
        if repeat != current.repeat {
            changed.push("repeat");
        }
        if timing.at != current.at {
            changed.push("at");
        }
        if timing.tz != current.tz {
            changed.push("tz");
        }
        if timing.cron != current.cron {
            changed.push("cron");
        }
        if status != current.status {
            changed.push("status");
        }
        if changed.is_empty() {
            return Ok(ReminderUpdate {
                reminder: current,
                changed,
            });
        }

        let now = now_iso8601();
        let from_status = to_wire(&current.status)?;
        let to_status = to_wire(&status)?;
        sqlx::query(
            "UPDATE sin90_reminders
             SET title = ?, note = ?, repeat = ?, at = ?, tz = ?, cron = ?, status = ?,
                 updated_at = ?
             WHERE id = ?",
        )
        .bind(&title)
        .bind(&note)
        .bind(to_wire(&repeat)?)
        .bind(&timing.at)
        .bind(&timing.tz)
        .bind(&timing.cron)
        .bind(&to_status)
        .bind(&now)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        let updated = Reminder {
            title,
            note,
            repeat,
            at: timing.at.clone(),
            tz: timing.tz.clone(),
            cron: timing.cron.clone(),
            status,
            updated_at: now.clone(),
            ..current
        };
        let mut payload = serde_json::to_value(&updated)?;
        if let serde_json::Value::Object(map) = &mut payload {
            map.insert("changed".to_string(), json!(changed));
        }
        append_event(
            &mut tx,
            "reminder",
            id,
            "updated",
            Some(&from_status),
            Some(&to_status),
            &payload,
            &now,
        )
        .await?;

        let schedule_changed = changed
            .iter()
            .any(|f| matches!(*f, "repeat" | "at" | "tz" | "cron" | "status"));
        if schedule_changed {
            if status == ReminderStatus::Active {
                upsert_outbox(
                    &mut tx,
                    "scheduler.upsert",
                    &reminder_dedup_key(id),
                    &upsert_desired(id, &timing),
                )
                .await?;
            } else {
                upsert_outbox(
                    &mut tx,
                    "scheduler.delete",
                    &reminder_dedup_key(id),
                    &delete_desired(id),
                )
                .await?;
            }
        }
        tx.commit().await?;
        if schedule_changed {
            self.notify.notify_one();
        }
        Ok(ReminderUpdate {
            reminder: updated,
            changed,
        })
    }

    /// 删除提醒和它的回执，并在同一事务里写 `scheduler.delete`。
    pub async fn delete_reminder(&self, id: &str) -> Result<()> {
        let mut tx = self.pool().begin_with("BEGIN IMMEDIATE").await?;
        let current = fetch_reminder(&mut tx, id).await?;
        sqlx::query("DELETE FROM sin90_reminder_fires WHERE reminder_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM sin90_reminders WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let now = now_iso8601();
        append_event(
            &mut tx,
            "reminder",
            id,
            "deleted",
            Some(&to_wire(&current.status)?),
            None,
            &json!({"reminder_id": id, "title": current.title}),
            &now,
        )
        .await?;
        upsert_outbox(
            &mut tx,
            "scheduler.delete",
            &reminder_dedup_key(id),
            &delete_desired(id),
        )
        .await?;
        tx.commit().await?;
        self.notify.notify_one();
        Ok(())
    }

    /// 内核到点回调落地：按 `fire_id` 去重记回执，更新 `last_fired_at`，
    /// 一次性的置为 `done`，并在同一事务里追加内部 `reminder.due` 事件。
    pub async fn record_reminder_fire(
        &self,
        fire_id: &str,
        key: &str,
        scheduled_for: &str,
        fired_at: &str,
        trigger: FireTrigger,
    ) -> Result<ReminderFireOutcome> {
        // `.to_ascii_uppercase()` 是 `reminder_kernel_key` 小写化的无损逆变换
        // （ulid 的字母表是纯 ASCII），同 `record_routine_fire`。
        let Some(reminder_id) = key
            .strip_prefix(REMINDER_KEY_PREFIX)
            .filter(|rest| !rest.is_empty())
            .map(str::to_ascii_uppercase)
        else {
            return Ok(ReminderFireOutcome::Unknown);
        };

        let mut tx = self.pool().begin_with("BEGIN IMMEDIATE").await?;
        let row =
            sqlx::query("SELECT title, note, repeat, status FROM sin90_reminders WHERE id = ?")
                .bind(&reminder_id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(row) = row else {
            return Ok(ReminderFireOutcome::Unknown);
        };

        // 先查重再看 status：一次性提醒第一次到点后就是 `done`，内核对同一
        // fire_id 的重试应当报 duplicate，而不是 inactive。
        let seen = sqlx::query("SELECT 1 FROM sin90_reminder_fires WHERE fire_id = ?")
            .bind(fire_id)
            .fetch_optional(&mut *tx)
            .await?;
        if seen.is_some() {
            return Ok(ReminderFireOutcome::Duplicate { reminder_id });
        }

        let status: ReminderStatus = from_wire(&row.get::<String, _>("status"))?;
        if status != ReminderStatus::Active {
            return Ok(ReminderFireOutcome::Inactive {
                reminder_id,
                status,
            });
        }
        let repeat: ReminderRepeat = from_wire(&row.get::<String, _>("repeat"))?;
        let due = ReminderDue {
            reminder_id: reminder_id.clone(),
            title: row.get("title"),
            note: row.get("note"),
            repeat,
        };

        let now = now_iso8601();
        sqlx::query(
            "INSERT INTO sin90_reminder_fires
                 (fire_id, reminder_id, scheduled_for, trigger, received_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(fire_id)
        .bind(&reminder_id)
        .bind(scheduled_for)
        .bind(to_wire(&trigger)?)
        .bind(&now)
        .execute(&mut *tx)
        .await?;

        let new_status = if repeat == ReminderRepeat::None {
            ReminderStatus::Done
        } else {
            ReminderStatus::Active
        };
        let new_status_str = to_wire(&new_status)?;
        sqlx::query(
            "UPDATE sin90_reminders SET last_fired_at = ?, status = ?, updated_at = ? WHERE id = ?",
        )
        .bind(fired_at)
        .bind(&new_status_str)
        .bind(&now)
        .bind(&reminder_id)
        .execute(&mut *tx)
        .await?;

        append_event(
            &mut tx,
            "reminder",
            &reminder_id,
            "due",
            Some("active"),
            Some(&new_status_str),
            &due_payload(&due, scheduled_for, fired_at, fire_id),
            &now,
        )
        .await?;
        tx.commit().await?;
        Ok(ReminderFireOutcome::Due(due))
    }
}

/// `reminder.due` 的 payload —— 与 Agent24 daemon 约定的契约，字段名不能改：
/// `{reminder_id, title, note, repeat, scheduled_for, fired_at, fire_id}`。
/// 内部 `sin90_events` 行和发给内核的事件用同一份。
pub fn due_payload(
    due: &ReminderDue,
    scheduled_for: &str,
    fired_at: &str,
    fire_id: &str,
) -> serde_json::Value {
    json!({
        "reminder_id": due.reminder_id,
        "title": due.title,
        "note": due.note,
        "repeat": due.repeat,
        "scheduled_for": scheduled_for,
        "fired_at": fired_at,
        "fire_id": fire_id,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::store::test_hooks;

    fn cron_for(repeat: ReminderRepeat, at: &str, tz: &str) -> Option<String> {
        derive_cron(
            repeat,
            at.parse().unwrap(),
            &jiff::tz::TimeZone::get(tz).unwrap(),
        )
    }

    fn new(repeat: ReminderRepeat, at: &str, tz: Option<&str>) -> NewReminder {
        NewReminder {
            title: "  交房租  ".into(),
            note: None,
            task_id: None,
            repeat,
            at: at.into(),
            tz: tz.map(str::to_string),
        }
    }

    #[test]
    fn cron_monthly_15th_at_10() {
        assert_eq!(
            cron_for(
                ReminderRepeat::Monthly,
                "2026-12-15T10:00:00+08:00",
                "Asia/Shanghai"
            )
            .as_deref(),
            Some("0 10 15 * *")
        );
    }

    #[test]
    fn cron_weekly_uses_weekday_name() {
        // 2026-12-14 是周一。
        assert_eq!(
            cron_for(
                ReminderRepeat::Weekly,
                "2026-12-14T08:30:00+08:00",
                "Asia/Shanghai"
            )
            .as_deref(),
            Some("30 8 * * MON")
        );
    }

    #[test]
    fn cron_daily_and_none() {
        assert_eq!(
            cron_for(
                ReminderRepeat::Daily,
                "2026-12-14T07:05:00+08:00",
                "Asia/Shanghai"
            )
            .as_deref(),
            Some("5 7 * * *")
        );
        assert_eq!(
            cron_for(
                ReminderRepeat::None,
                "2026-12-14T07:05:00+08:00",
                "Asia/Shanghai"
            ),
            None
        );
    }

    #[test]
    fn cron_uses_local_time_in_tz_not_the_offset_written_in_at() {
        // UTC 周日 23:30 == 上海周一 07:30。
        assert_eq!(
            cron_for(
                ReminderRepeat::Weekly,
                "2026-12-13T23:30:00Z",
                "Asia/Shanghai"
            )
            .as_deref(),
            Some("30 7 * * MON")
        );
        // UTC 14 日 20:00 == 曼谷 15 日 03:00。
        assert_eq!(
            cron_for(
                ReminderRepeat::Monthly,
                "2026-12-14T20:00:00Z",
                "Asia/Bangkok"
            )
            .as_deref(),
            Some("0 3 15 * *")
        );
    }

    #[test]
    fn every_derived_cron_passes_the_kernel_side_validator() {
        for repeat in [
            ReminderRepeat::Daily,
            ReminderRepeat::Weekly,
            ReminderRepeat::Monthly,
        ] {
            for day in 14..=20 {
                let at = format!("2026-12-{day}T23:59:00+08:00");
                let cron = cron_for(repeat, &at, "Asia/Shanghai").unwrap();
                validate_cron(&cron).unwrap();
            }
        }
    }

    #[test]
    fn kernel_key_is_lowercase_and_within_the_kernel_charset() {
        let key = reminder_kernel_key(&ulid());
        assert!(key.starts_with("reminder."));
        assert!(key.len() <= 128);
        assert!(key.bytes().all(|b| b.is_ascii_lowercase()
            || b.is_ascii_digit()
            || matches!(b, b'.' | b'_' | b'-')));
    }

    #[tokio::test]
    async fn create_validates_input() {
        let store = Sin90Store::open_memory().await.unwrap();
        let at = "2026-12-15T10:00:00+08:00";
        let mut blank = new(ReminderRepeat::None, at, None);
        blank.title = "   ".into();
        let mut long_title = new(ReminderRepeat::None, at, None);
        long_title.title = "字".repeat(201);
        let mut long_note = new(ReminderRepeat::None, at, None);
        long_note.note = Some("字".repeat(2001));
        let mut ghost_task = new(ReminderRepeat::None, at, None);
        ghost_task.task_id = Some("NOPE".into());
        for (case, bad) in [
            ("blank title", blank),
            ("title too long", long_title),
            ("note too long", long_note),
            (
                "no offset",
                new(ReminderRepeat::None, "2026-12-15T10:00:00", None),
            ),
            ("not a time", new(ReminderRepeat::None, "tomorrow", None)),
            ("repeat without tz", new(ReminderRepeat::Daily, at, None)),
            (
                "unknown tz",
                new(ReminderRepeat::Daily, at, Some("Mars/Base")),
            ),
        ] {
            let err = store.create_reminder(&bad).await.unwrap_err();
            assert!(matches!(err, StoreError::Invalid(_)), "{case}: {err:?}");
        }
        let err = store.create_reminder(&ghost_task).await.unwrap_err();
        assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");

        let mut ok = new(ReminderRepeat::None, at, None);
        ok.title = "字".repeat(200);
        ok.note = Some("字".repeat(2000));
        let created = store.create_reminder(&ok).await.unwrap();
        assert_eq!(created.title.chars().count(), 200);
    }

    #[tokio::test]
    async fn create_trims_and_writes_one_pending_upsert() {
        let store = Sin90Store::open_memory().await.unwrap();
        let r = store
            .create_reminder(&new(
                ReminderRepeat::None,
                "2026-12-15T10:00:00+08:00",
                None,
            ))
            .await
            .unwrap();
        assert_eq!(r.title, "交房租");
        assert_eq!(r.status, ReminderStatus::Active);
        assert_eq!(r.cron, None);
        let rows = test_hooks::outbox_rows_for(&store, &reminder_dedup_key(&r.id))
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, "scheduler.upsert");
        assert_eq!(rows[0].status, "pending");
        assert_eq!(
            rows[0].desired,
            json!({
                "key": format!("reminder.{}", r.id.to_ascii_lowercase()),
                "spec": {"at": "2026-12-15T02:00:00Z"},
                "enabled": true,
            })
        );
    }

    #[tokio::test]
    async fn list_orders_by_instant_across_offsets() {
        let store = Sin90Store::open_memory().await.unwrap();
        // 字符串序和时刻序相反的一对。
        let later = store
            .create_reminder(&new(ReminderRepeat::None, "2026-12-15T01:00:00Z", None))
            .await
            .unwrap();
        let earlier = store
            .create_reminder(&new(
                ReminderRepeat::None,
                "2026-12-15T08:00:00+08:00",
                None,
            ))
            .await
            .unwrap();
        let ids: Vec<String> = store
            .list_reminders(ReminderFilter::Status(ReminderStatus::Active))
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(ids, vec![earlier.id, later.id]);
    }
}
