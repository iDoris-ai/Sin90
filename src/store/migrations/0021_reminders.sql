-- 定时提醒（Reminder）：给一件事设时间，到点提醒，可一次性也可周期性。
-- 与 Routine 同构：时间落到内核调度器（经 sin90_outbox 幂等对账），到点由
-- 内核回调 `POST /_a24/scheduler/fired`，Sin90 记一条回执并发 `reminder.due`。
-- 只加表，不改任何已有列。
--
--   at    RFC 3339（带时区偏移）。repeat='none' 时是唯一的触发时刻；
--         周期性时是首次时刻，cron 由它在 tz 下的本地时间推出。
--   tz    IANA 时区；周期性必填，一次性可空。
--   cron  服务端推导（daily `M H * * *`、weekly `M H * * MON`、
--         monthly `M H D * *`）；repeat='none' 时为 NULL。
--   task_id 可空，普通外键，不做级联。

CREATE TABLE sin90_reminders (
    id            TEXT PRIMARY KEY,
    title         TEXT NOT NULL,
    note          TEXT,
    task_id       TEXT REFERENCES sin90_tasks(id),
    repeat        TEXT NOT NULL CHECK (repeat IN ('none','daily','weekly','monthly')),
    at            TEXT NOT NULL,
    tz            TEXT,
    cron          TEXT,
    status        TEXT NOT NULL CHECK (status IN ('active','done','cancelled')),
    last_fired_at TEXT,
    created_at    TEXT NOT NULL,
    updated_at    TEXT NOT NULL
);
CREATE INDEX idx_sin90_reminder_status ON sin90_reminders(status);

-- 到点回执，按 fire_id 去重（照 sin90_routine_fires）：内核是「至少一次」
-- 投递，同一次到点的重试共用 fire_id，第二次 INSERT 被主键挡住。
-- 删除提醒时同一事务里先删它的回执。
CREATE TABLE sin90_reminder_fires (
    fire_id       TEXT PRIMARY KEY,
    reminder_id   TEXT NOT NULL REFERENCES sin90_reminders(id),
    scheduled_for TEXT NOT NULL,
    trigger       TEXT NOT NULL CHECK (trigger IN ('tick', 'run_now')),
    received_at   TEXT NOT NULL
);
CREATE INDEX idx_sin90_reminder_fires_reminder
    ON sin90_reminder_fires(reminder_id, received_at);
