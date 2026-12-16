//! 日历与日程的 SQLite 持久化层（扩展 [`crate::store::Store`]）。

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use rusqlite::{OptionalExtension, params};

use crate::model::{AccountId, MessageId};
use crate::store::Store;

use super::ics::parse_invite;
use super::model::{
    Attendee, Calendar, CalendarEvent, CalendarEventId, CalendarId, CalendarInvite, CalendarKind,
    CalendarPendingOp, CalendarPendingOpKind, DueReminder, EventOccurrence, EventStatus,
    ParticipationStatus,
};
use super::rrule::expand_event_occurrences;

impl Store {
    // -----------------------------------------------------------------------
    // 日历本管理
    // -----------------------------------------------------------------------

    /// 列出全部日历本，按 `sort_order ASC, id ASC` 排序。
    pub fn list_calendars(&self) -> Result<Vec<Calendar>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, account_id, kind, name, color, visible, read_only,
                    remote_url, remote_id, sync_token, ctag, username,
                    sort_order, last_synced_at, last_error
               FROM calendars
              ORDER BY sort_order ASC, id ASC",
        )?;
        let rows = stmt.query_map([], map_calendar)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("读取日历列表失败")
    }

    /// 读取单本日历。
    pub fn calendar(&self, id: CalendarId) -> Result<Option<Calendar>> {
        self.conn()
            .query_row(
                "SELECT id, account_id, kind, name, color, visible, read_only,
                        remote_url, remote_id, sync_token, ctag, username,
                        sort_order, last_synced_at, last_error
                   FROM calendars
                  WHERE id = ?1",
                [id],
                map_calendar,
            )
            .optional()
            .context("读取日历失败")
    }

    /// 确保至少存在一本可写的本地默认日历并返回其 ID。
    pub fn ensure_default_calendar(&mut self) -> Result<CalendarId> {
        if let Some(id) = self
            .conn()
            .query_row(
                "SELECT id FROM calendars WHERE read_only = 0 ORDER BY CASE WHEN kind = 'local' THEN 0 ELSE 1 END, sort_order ASC, id ASC LIMIT 1",
                [],
                |r| r.get::<_, CalendarId>(0),
            )
            .optional()?
        {
            return Ok(id);
        }
        let cal = self.create_calendar(&Calendar::default())?;
        Ok(cal.id)
    }

    /// 新建一本日历（本地 / CalDAV / Google / Microsoft / ICS 订阅）。
    pub fn create_calendar(&mut self, cal: &Calendar) -> Result<Calendar> {
        let name = cal.name.trim();
        let name = if name.is_empty() {
            "未命名日历"
        } else {
            name
        };
        let tx = self.write_tx()?;
        let next_order: i64 = tx.query_row(
            "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM calendars",
            [],
            |r| r.get(0),
        )?;
        let now = Utc::now().timestamp();
        tx.execute(
            "INSERT INTO calendars (
                account_id, kind, name, color, visible, read_only,
                remote_url, remote_id, sync_token, ctag, username,
                sort_order, last_synced_at, last_error, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                cal.account_id,
                cal.kind.as_db_str(),
                name,
                i64::from(cal.color),
                i64::from(cal.visible),
                i64::from(cal.read_only),
                cal.remote_url.as_deref(),
                cal.remote_id.as_deref(),
                cal.sync_token.as_deref(),
                cal.ctag.as_deref(),
                cal.username.as_deref(),
                next_order,
                cal.last_synced_at,
                cal.last_error.as_deref(),
                now,
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        let mut created = cal.clone();
        created.id = id;
        created.name = name.to_owned();
        created.sort_order = next_order;
        Ok(created)
    }

    /// 更新日历的名称、配色、显隐与远程配置。
    pub fn update_calendar(&mut self, cal: &Calendar) -> Result<()> {
        let name = cal.name.trim();
        if name.is_empty() {
            return Err(anyhow!("日历名称不能为空"));
        }
        let tx = self.write_tx()?;
        tx.execute(
            "UPDATE calendars
                SET account_id = ?1,
                    name = ?2,
                    color = ?3,
                    visible = ?4,
                    read_only = ?5,
                    remote_url = ?6,
                    remote_id = ?7,
                    username = ?8
              WHERE id = ?9",
            params![
                cal.account_id,
                name,
                i64::from(cal.color),
                i64::from(cal.visible),
                i64::from(cal.read_only),
                cal.remote_url.as_deref(),
                cal.remote_id.as_deref(),
                cal.username.as_deref(),
                cal.id,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 切换日历本在视图中的可见性。
    pub fn set_calendar_visible(&mut self, id: CalendarId, visible: bool) -> Result<()> {
        let tx = self.write_tx()?;
        tx.execute(
            "UPDATE calendars SET visible = ?1 WHERE id = ?2",
            params![i64::from(visible), id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 更新日历同步元数据（sync_token / ctag / 最近同步时间与错误）。
    pub fn update_calendar_sync_meta(
        &mut self,
        id: CalendarId,
        sync_token: Option<&str>,
        ctag: Option<&str>,
        last_synced_at: Option<i64>,
        last_error: Option<&str>,
    ) -> Result<()> {
        let tx = self.write_tx()?;
        tx.execute(
            "UPDATE calendars
                SET sync_token = ?1,
                    ctag = ?2,
                    last_synced_at = COALESCE(?3, last_synced_at),
                    last_error = ?4
              WHERE id = ?5",
            params![sync_token, ctag, last_synced_at, last_error, id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 删除一本日历及其下全部日程。
    pub fn delete_calendar(&mut self, id: CalendarId) -> Result<()> {
        let tx = self.write_tx()?;
        tx.execute("DELETE FROM calendars WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 日程 CRUD 与远端回写队列
    // -----------------------------------------------------------------------

    /// 读取单条日程详情。
    pub fn calendar_event(&self, id: CalendarEventId) -> Result<Option<CalendarEvent>> {
        self.conn()
            .query_row(
                "SELECT id, calendar_id, uid, remote_href, remote_etag,
                        title, description, location, meeting_url,
                        start_ts, end_ts, all_day, tzid, rrule, exdates_json,
                        status, organizer_json, attendees_json, my_status,
                        reminder_mins, source_message_id, sequence, raw_ics, updated_at
                   FROM calendar_events
                  WHERE id = ?1",
                [id],
                map_event,
            )
            .optional()
            .context("读取日程详情失败")
    }

    /// 按 iCalendar `UID` 查找日程（优先可写日历，用于邮件邀请更新/去重）。
    pub fn find_calendar_event_by_uid(&self, uid: &str) -> Result<Option<CalendarEvent>> {
        self.conn()
            .query_row(
                "SELECT e.id, e.calendar_id, e.uid, e.remote_href, e.remote_etag,
                        e.title, e.description, e.location, e.meeting_url,
                        e.start_ts, e.end_ts, e.all_day, e.tzid, e.rrule, e.exdates_json,
                        e.status, e.organizer_json, e.attendees_json, e.my_status,
                        e.reminder_mins, e.source_message_id, e.sequence, e.raw_ics, e.updated_at
                   FROM calendar_events e
                   JOIN calendars c ON c.id = e.calendar_id
                  WHERE e.uid = ?1
                  ORDER BY c.read_only ASC, e.updated_at DESC
                  LIMIT 1",
                [uid],
                map_event,
            )
            .optional()
            .context("按 UID 查询日程失败")
    }

    /// 列出某本日历内的全部原始日程（用于 `.ics` 整本导出）。
    pub fn list_calendar_events_in(&self, calendar_id: CalendarId) -> Result<Vec<CalendarEvent>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, calendar_id, uid, remote_href, remote_etag,
                    title, description, location, meeting_url,
                    start_ts, end_ts, all_day, tzid, rrule, exdates_json,
                    status, organizer_json, attendees_json, my_status,
                    reminder_mins, source_message_id, sequence, raw_ics, updated_at
               FROM calendar_events
              WHERE calendar_id = ?1
              ORDER BY start_ts ASC, id ASC",
        )?;
        let rows = stmt.query_map([calendar_id], map_event)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("读取日历内日程失败")
    }

    /// 新建或更新一条日程；`queue_remote == true` 且目标日历支持远端写回时自动入队 `calendar_pending_ops`。
    pub fn upsert_calendar_event(
        &mut self,
        event: &CalendarEvent,
        queue_remote: bool,
    ) -> Result<CalendarEvent> {
        let uid = if event.uid.trim().is_empty() {
            CalendarEvent::generate_uid()
        } else {
            event.uid.trim().to_owned()
        };
        let title = if event.title.trim().is_empty() {
            "（无标题日程）".to_owned()
        } else {
            event.title.trim().to_owned()
        };
        let now = Utc::now().timestamp();
        let exdates_json = serde_json::to_string(&event.exdates)?;
        let organizer_json = event
            .organizer
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let attendees_json = serde_json::to_string(&event.attendees)?;
        let end_ts = event.end_ts.max(event.start_ts);

        let tx = self.write_tx()?;
        let cal_kind_row: Option<(String, i64)> = tx
            .query_row(
                "SELECT kind, read_only FROM calendars WHERE id = ?1",
                [event.calendar_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((cal_kind_str, read_only)) = cal_kind_row else {
            return Err(anyhow!("目标日历不存在（id={}）", event.calendar_id));
        };
        let cal_kind = CalendarKind::from_db_str(&cal_kind_str);
        if queue_remote && read_only != 0 {
            return Err(anyhow!("该日历为只读日历，不能修改其中的日程"));
        }

        let existing_id: Option<CalendarEventId> = if event.id > 0 {
            tx.query_row(
                "SELECT id FROM calendar_events WHERE id = ?1",
                [event.id],
                |r| r.get(0),
            )
            .optional()?
        } else {
            tx.query_row(
                "SELECT id FROM calendar_events WHERE calendar_id = ?1 AND uid = ?2",
                params![event.calendar_id, &uid],
                |r| r.get(0),
            )
            .optional()?
        };

        let saved_id = if let Some(eid) = existing_id {
            tx.execute(
                "UPDATE calendar_events
                    SET calendar_id = ?1,
                        uid = ?2,
                        remote_href = COALESCE(?3, remote_href),
                        remote_etag = COALESCE(?4, remote_etag),
                        title = ?5,
                        description = ?6,
                        location = ?7,
                        meeting_url = ?8,
                        start_ts = ?9,
                        end_ts = ?10,
                        all_day = ?11,
                        tzid = ?12,
                        rrule = ?13,
                        exdates_json = ?14,
                        status = ?15,
                        organizer_json = ?16,
                        attendees_json = ?17,
                        my_status = ?18,
                        reminder_mins = ?19,
                        source_message_id = COALESCE(?20, source_message_id),
                        sequence = ?21,
                        raw_ics = COALESCE(?22, raw_ics),
                        updated_at = ?23
                  WHERE id = ?24",
                params![
                    event.calendar_id,
                    &uid,
                    event.remote_href.as_deref(),
                    event.remote_etag.as_deref(),
                    &title,
                    &event.description,
                    &event.location,
                    event.meeting_url.as_deref(),
                    event.start_ts,
                    end_ts,
                    i64::from(event.all_day),
                    event.tzid.as_deref(),
                    event.rrule.as_deref(),
                    &exdates_json,
                    event.status.as_str(),
                    organizer_json.as_deref(),
                    &attendees_json,
                    event.my_status.as_ical(),
                    event.reminder_mins.map(i64::from),
                    event.source_message_id,
                    i64::from(event.sequence),
                    event.raw_ics.as_deref(),
                    now,
                    eid,
                ],
            )?;
            eid
        } else {
            tx.execute(
                "INSERT INTO calendar_events (
                    calendar_id, uid, remote_href, remote_etag,
                    title, description, location, meeting_url,
                    start_ts, end_ts, all_day, tzid, rrule, exdates_json,
                    status, organizer_json, attendees_json, my_status,
                    reminder_mins, source_message_id, sequence, raw_ics, updated_at
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                    ?9, ?10, ?11, ?12, ?13, ?14,
                    ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23
                 )",
                params![
                    event.calendar_id,
                    &uid,
                    event.remote_href.as_deref(),
                    event.remote_etag.as_deref(),
                    &title,
                    &event.description,
                    &event.location,
                    event.meeting_url.as_deref(),
                    event.start_ts,
                    end_ts,
                    i64::from(event.all_day),
                    event.tzid.as_deref(),
                    event.rrule.as_deref(),
                    &exdates_json,
                    event.status.as_str(),
                    organizer_json.as_deref(),
                    &attendees_json,
                    event.my_status.as_ical(),
                    event.reminder_mins.map(i64::from),
                    event.source_message_id,
                    i64::from(event.sequence),
                    event.raw_ics.as_deref(),
                    now,
                ],
            )?;
            tx.last_insert_rowid()
        };

        // 同步更新 FTS5 索引
        let att_text: String = event
            .attendees
            .iter()
            .map(Attendee::display_label)
            .collect::<Vec<_>>()
            .join(" ");
        tx.execute(
            "DELETE FROM calendar_events_fts WHERE rowid = ?1",
            [saved_id],
        )?;
        tx.execute(
            "INSERT INTO calendar_events_fts (rowid, title, location, description, attendees)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                saved_id,
                &title,
                &event.location,
                &event.description,
                &att_text
            ],
        )?;

        if queue_remote && cal_kind.supports_remote_write() {
            let kind_json =
                serde_json::to_string(&CalendarPendingOpKind::UpsertEvent { event_id: saved_id })?;
            tx.execute(
                "INSERT INTO calendar_pending_ops (calendar_id, kind_json, created_at)
                 VALUES (?1, ?2, ?3)",
                params![event.calendar_id, &kind_json, now],
            )?;
        }

        tx.commit()?;
        let mut out = event.clone();
        out.id = saved_id;
        out.uid = uid;
        out.title = title;
        out.end_ts = end_ts;
        out.updated_at = now;
        Ok(out)
    }

    /// 远端写回成功后刷新该日程的 `remote_href` 与 `remote_etag`。
    pub fn update_event_remote_meta(
        &mut self,
        event_id: CalendarEventId,
        remote_href: &str,
        remote_etag: Option<&str>,
    ) -> Result<()> {
        let tx = self.write_tx()?;
        tx.execute(
            "UPDATE calendar_events
                SET remote_href = ?1,
                    remote_etag = COALESCE(?2, remote_etag)
              WHERE id = ?3",
            params![remote_href, remote_etag, event_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 删除单条日程；`queue_remote == true` 且所在日历支持远端写回时自动排队远端删除。
    pub fn delete_calendar_event(
        &mut self,
        event_id: CalendarEventId,
        queue_remote: bool,
    ) -> Result<()> {
        struct DeleteTarget {
            cal_id: CalendarId,
            uid: String,
            remote_href: Option<String>,
            remote_etag: Option<String>,
            kind_str: String,
        }
        let tx = self.write_tx()?;
        let row = tx
            .query_row(
                "SELECT e.calendar_id, e.uid, e.remote_href, e.remote_etag, c.kind
                   FROM calendar_events e
                   JOIN calendars c ON c.id = e.calendar_id
                  WHERE e.id = ?1",
                [event_id],
                |r| {
                    Ok(DeleteTarget {
                        cal_id: r.get(0)?,
                        uid: r.get(1)?,
                        remote_href: r.get(2)?,
                        remote_etag: r.get(3)?,
                        kind_str: r.get(4)?,
                    })
                },
            )
            .optional()?;
        let Some(DeleteTarget {
            cal_id,
            uid,
            remote_href,
            remote_etag,
            kind_str,
        }) = row
        else {
            return Ok(());
        };
        let cal_kind = CalendarKind::from_db_str(&kind_str);
        tx.execute("DELETE FROM calendar_events WHERE id = ?1", [event_id])?;
        if queue_remote && cal_kind.supports_remote_write() && remote_href.is_some() {
            let kind_json = serde_json::to_string(&CalendarPendingOpKind::DeleteEvent {
                uid,
                remote_href,
                remote_etag,
            })?;
            tx.execute(
                "INSERT INTO calendar_pending_ops (calendar_id, kind_json, created_at)
                 VALUES (?1, ?2, ?3)",
                params![cal_id, &kind_json, Utc::now().timestamp()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// 同步引擎应用远端拉取的日程批次：合并 `upserted`、删除 `deleted_hrefs`，
    /// 当 `full_snapshot == true` 时清理远端已不存在的旧事件。
    pub fn apply_remote_calendar_batch(
        &mut self,
        calendar_id: CalendarId,
        upserted: &[CalendarEvent],
        deleted_hrefs: &[String],
        present_hrefs: Option<&[String]>,
    ) -> Result<usize> {
        let mut changed = 0usize;
        for ev in upserted {
            let mut copy = ev.clone();
            copy.id = 0;
            copy.calendar_id = calendar_id;
            self.upsert_calendar_event(&copy, false)?;
            changed += 1;
        }
        if !deleted_hrefs.is_empty() || present_hrefs.is_some() {
            let tx = self.write_tx()?;
            for href in deleted_hrefs {
                changed += tx.execute(
                    "DELETE FROM calendar_events WHERE calendar_id = ?1 AND (remote_href = ?2 OR uid = ?2)",
                    params![calendar_id, href],
                )?;
            }
            if let Some(present) = present_hrefs {
                let keep: HashSet<&str> = present.iter().map(String::as_str).collect();
                let mut stmt = tx.prepare(
                    "SELECT id, remote_href, uid FROM calendar_events WHERE calendar_id = ?1",
                )?;
                let existing: Vec<(CalendarEventId, Option<String>, String)> = stmt
                    .query_map([calendar_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                drop(stmt);
                for (eid, href, uid) in existing {
                    let key = href.as_deref().unwrap_or(uid.as_str());
                    if !keep.contains(key) {
                        changed +=
                            tx.execute("DELETE FROM calendar_events WHERE id = ?1", [eid])?;
                    }
                }
            }
            tx.commit()?;
        }
        Ok(changed)
    }

    /// 列出待回写到远端日历的操作。
    pub fn list_calendar_pending_ops(
        &self,
        calendar_id: CalendarId,
    ) -> Result<Vec<CalendarPendingOp>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, calendar_id, kind_json
               FROM calendar_pending_ops
              WHERE calendar_id = ?1
              ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([calendar_id], |r| {
            let id: i64 = r.get(0)?;
            let cal_id: CalendarId = r.get(1)?;
            let raw: String = r.get(2)?;
            Ok((id, cal_id, raw))
        })?;
        let mut out = Vec::new();
        for item in rows {
            let (id, cal_id, raw) = item?;
            if let Ok(kind) = serde_json::from_str::<CalendarPendingOpKind>(&raw) {
                out.push(CalendarPendingOp {
                    id,
                    calendar_id: cal_id,
                    kind,
                });
            }
        }
        Ok(out)
    }

    /// 移除已完成的远端回写任务。
    pub fn complete_calendar_pending_op(&mut self, op_id: i64) -> Result<()> {
        let tx = self.write_tx()?;
        tx.execute("DELETE FROM calendar_pending_ops WHERE id = ?1", [op_id])?;
        tx.commit()?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 区间展开查询、冲突检测、FTS5 搜索与提醒状态
    // -----------------------------------------------------------------------

    /// 查询 `[range_start, range_end)` 区间内所有展开后的日程实例（支持重复日程）。
    ///
    /// `visible_only == true` 时仅返回已勾选显示的日历；`filter_calendar_ids` 非空时只查指定日历。
    pub fn query_calendar_occurrences(
        &self,
        range_start: i64,
        range_end: i64,
        visible_only: bool,
        filter_calendar_ids: Option<&[CalendarId]>,
    ) -> Result<Vec<EventOccurrence>> {
        let calendars = self.list_calendars()?;
        let allowed_set: Option<HashSet<CalendarId>> =
            filter_calendar_ids.map(|ids| ids.iter().copied().collect());
        let cal_map: HashMap<CalendarId, &Calendar> = calendars
            .iter()
            .filter(|c| !visible_only || c.visible)
            .filter(|c| allowed_set.as_ref().is_none_or(|s| s.contains(&c.id)))
            .map(|c| (c.id, c))
            .collect();
        if cal_map.is_empty() {
            return Ok(Vec::new());
        }

        // 一次拉取所有可能与区间相交的单次日程 + 所有在 range_end 前开始的重复日程主记录。
        let mut stmt = self.conn().prepare(
            "SELECT id, calendar_id, uid, remote_href, remote_etag,
                    title, description, location, meeting_url,
                    start_ts, end_ts, all_day, tzid, rrule, exdates_json,
                    status, organizer_json, attendees_json, my_status,
                    reminder_mins, source_message_id, sequence, raw_ics, updated_at
               FROM calendar_events
              WHERE (rrule IS NOT NULL AND rrule != '' AND start_ts < ?2)
                 OR (start_ts < ?2 AND MAX(end_ts, start_ts + 1) > ?1)
              ORDER BY start_ts ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![range_start, range_end], map_event)?;
        let mut out = Vec::new();
        for row in rows {
            let ev = row?;
            let Some(cal) = cal_map.get(&ev.calendar_id) else {
                continue;
            };
            if ev.status == EventStatus::Cancelled {
                continue;
            }
            let is_recurring = ev.rrule.as_deref().is_some_and(|r| !r.trim().is_empty());
            let spans = expand_event_occurrences(
                ev.start_ts,
                ev.end_ts,
                ev.all_day,
                ev.rrule.as_deref(),
                &ev.exdates,
                range_start,
                range_end,
            );
            for (s, e) in spans {
                out.push(EventOccurrence {
                    event_id: ev.id,
                    calendar_id: ev.calendar_id,
                    uid: ev.uid.clone(),
                    title: ev.title.clone(),
                    location: ev.location.clone(),
                    meeting_url: ev.meeting_url.clone(),
                    start_ts: s,
                    end_ts: e,
                    all_day: ev.all_day,
                    is_recurring,
                    color: cal.color,
                    calendar_name: cal.name.clone(),
                    status: ev.status,
                    my_status: ev.my_status,
                    reminder_mins: ev.reminder_mins,
                    source_message_id: ev.source_message_id,
                });
            }
        }
        out.sort_by(|a, b| {
            a.start_ts
                .cmp(&b.start_ts)
                .then_with(|| b.all_day.cmp(&a.all_day))
                .then_with(|| a.event_id.cmp(&b.event_id))
        });
        Ok(out)
    }

    /// 检测给定时间段与本地可见非全天日程是否存在时间冲突（排除指定 UID，避免和自身冲突）。
    pub fn find_conflicting_occurrences(
        &self,
        start_ts: i64,
        end_ts: i64,
        exclude_uid: Option<&str>,
    ) -> Result<Vec<EventOccurrence>> {
        if end_ts <= start_ts {
            return Ok(Vec::new());
        }
        let occs = self.query_calendar_occurrences(start_ts, end_ts, true, None)?;
        Ok(occs
            .into_iter()
            .filter(|o| !o.all_day)
            .filter(|o| o.my_status != ParticipationStatus::Declined)
            .filter(|o| exclude_uid.is_none_or(|u| o.uid != u))
            .filter(|o| o.start_ts < end_ts && o.end_ts > start_ts)
            .collect())
    }

    /// 使用 FTS5 检索日程（标题、地点、备注、参会人）。
    pub fn search_calendar_events(
        &self,
        query: &str,
        limit: usize,
        filter_calendar_ids: Option<&[CalendarId]>,
    ) -> Result<Vec<CalendarEvent>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let allowed_set: Option<HashSet<CalendarId>> =
            filter_calendar_ids.map(|ids| ids.iter().copied().collect());
        let like_pat = format!("%{}%", q.replace('%', "\\%").replace('_', "\\_"));
        let mut stmt = self.conn().prepare(
            "SELECT id, calendar_id, uid, remote_href, remote_etag,
                    title, description, location, meeting_url,
                    start_ts, end_ts, all_day, tzid, rrule, exdates_json,
                    status, organizer_json, attendees_json, my_status,
                    reminder_mins, source_message_id, sequence, raw_ics, updated_at
               FROM calendar_events
              WHERE title LIKE ?1 ESCAPE '\\'
                 OR location LIKE ?1 ESCAPE '\\'
                 OR description LIKE ?1 ESCAPE '\\'
                 OR attendees_json LIKE ?1 ESCAPE '\\'
              ORDER BY start_ts DESC
              LIMIT ?2",
        )?;
        let cap = (limit.max(1) * 4) as i64;
        let rows = stmt.query_map(params![like_pat, cap], map_event)?;
        let mut out = Vec::new();
        for row in rows {
            let ev = row?;
            if allowed_set
                .as_ref()
                .is_none_or(|s| s.contains(&ev.calendar_id))
            {
                out.push(ev);
                if out.len() >= limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// 查询截止 `now_ts` 已经到达提醒时刻且尚未被触发/忽略的日程提醒（涵盖过去 12 小时内防休眠错过）。
    pub fn list_due_reminders(&self, now_ts: i64) -> Result<Vec<DueReminder>> {
        // 检查窗口：过去 2 小时到未来 15 天（最大常见提前提醒 1 周 + 余量）。
        let win_start = now_ts - 2 * 3600;
        let win_end = now_ts + 15 * 86_400;
        let occs = self.query_calendar_occurrences(win_start, win_end, false, None)?;
        let mut due = Vec::new();
        for occ in occs {
            if occ.status == EventStatus::Cancelled
                || occ.my_status == ParticipationStatus::Declined
            {
                continue;
            }
            let Some(mins) = occ.reminder_mins else {
                continue;
            };
            let base_fire = occ.start_ts.saturating_sub(i64::from(mins) * 60);
            // 已经结束超过 5 分钟的旧日程不再补弹。
            if occ.end_ts + 300 < now_ts {
                continue;
            }
            let state: Option<(Option<i64>, Option<i64>, i64)> = self
                .conn()
                .query_row(
                    "SELECT fired_at, snooze_until, dismissed
                       FROM calendar_reminders_state
                      WHERE event_id = ?1 AND occurrence_start = ?2",
                    params![occ.event_id, occ.start_ts],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;

            let should_fire_at = match state {
                Some((_, _, dismissed)) if dismissed != 0 => None,
                Some((_, Some(snooze_until), _)) => {
                    (snooze_until <= now_ts).then_some(snooze_until)
                }
                Some((Some(_), None, _)) => None,
                _ => (base_fire <= now_ts).then_some(base_fire),
            };
            if let Some(fire_at) = should_fire_at {
                due.push(DueReminder {
                    event_id: occ.event_id,
                    calendar_id: occ.calendar_id,
                    occurrence_start: occ.start_ts,
                    occurrence_end: occ.end_ts,
                    fire_at,
                    title: occ.title,
                    location: occ.location,
                    meeting_url: occ.meeting_url,
                    calendar_name: occ.calendar_name,
                    color: occ.color,
                    all_day: occ.all_day,
                    reminder_mins: mins,
                });
            }
        }
        Ok(due)
    }

    /// 标记某次日程实例的提醒已弹出（避免重复通知）。
    pub fn mark_reminder_fired(
        &mut self,
        event_id: CalendarEventId,
        occurrence_start: i64,
        fired_at: i64,
    ) -> Result<()> {
        let tx = self.write_tx()?;
        tx.execute(
            "INSERT INTO calendar_reminders_state (event_id, occurrence_start, fired_at, snooze_until, dismissed)
             VALUES (?1, ?2, ?3, NULL, 0)
             ON CONFLICT(event_id, occurrence_start) DO UPDATE
               SET fired_at = excluded.fired_at,
                   snooze_until = NULL",
            params![event_id, occurrence_start, fired_at],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 稍后提醒（Snooze 指定分钟数后再次弹出）。
    pub fn snooze_reminder(
        &mut self,
        event_id: CalendarEventId,
        occurrence_start: i64,
        snooze_until: i64,
    ) -> Result<()> {
        let tx = self.write_tx()?;
        tx.execute(
            "INSERT INTO calendar_reminders_state (event_id, occurrence_start, fired_at, snooze_until, dismissed)
             VALUES (?1, ?2, NULL, ?3, 0)
             ON CONFLICT(event_id, occurrence_start) DO UPDATE
               SET snooze_until = excluded.snooze_until,
                   dismissed = 0",
            params![event_id, occurrence_start, snooze_until],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 永久关闭某次日程实例的提醒。
    pub fn dismiss_reminder(
        &mut self,
        event_id: CalendarEventId,
        occurrence_start: i64,
    ) -> Result<()> {
        let tx = self.write_tx()?;
        tx.execute(
            "INSERT INTO calendar_reminders_state (event_id, occurrence_start, fired_at, snooze_until, dismissed)
             VALUES (?1, ?2, ?3, NULL, 1)
             ON CONFLICT(event_id, occurrence_start) DO UPDATE
               SET dismissed = 1,
                   snooze_until = NULL",
            params![event_id, occurrence_start, Utc::now().timestamp()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 从已缓存的邮件附件中提取首个有效的 `.ics` / `text/calendar` 会议邀请。
    pub fn extract_message_invite(&self, message_id: MessageId) -> Result<Option<CalendarInvite>> {
        let Some(body) = self.body(message_id)? else {
            return Ok(None);
        };
        for att in &body.attachments {
            let lower_mime = att.mime_type.to_ascii_lowercase();
            let lower_name = att.filename.to_ascii_lowercase();
            if !lower_mime.starts_with("text/calendar")
                && lower_mime != "application/ics"
                && !lower_name.ends_with(".ics")
            {
                continue;
            }
            let Some(data) = self.attachment_data(message_id, att.index)? else {
                continue;
            };
            let raw_ics = String::from_utf8_lossy(&data.data);
            let header_method = lower_mime.split(';').skip(1).find_map(|p| {
                let (k, v) = p.split_once('=')?;
                k.trim().eq_ignore_ascii_case("method").then(|| v.trim())
            });
            if let Some(mut invite) = parse_invite(&raw_ics, header_method, Some(att.index)) {
                invite.event.source_message_id = Some(message_id);
                return Ok(Some(invite));
            }
        }
        Ok(None)
    }

    /// 返回属于指定邮箱账户（或全部本地日历）的日历本，供 MCP 权限过滤使用。
    pub fn list_calendars_for_accounts(
        &self,
        allowed_accounts: &HashSet<AccountId>,
    ) -> Result<Vec<Calendar>> {
        Ok(self
            .list_calendars()?
            .into_iter()
            .filter(|c| match c.account_id {
                None => true,
                Some(aid) => allowed_accounts.contains(&aid),
            })
            .collect())
    }
}

fn map_calendar(row: &rusqlite::Row<'_>) -> rusqlite::Result<Calendar> {
    let kind_str: String = row.get(2)?;
    Ok(Calendar {
        id: row.get(0)?,
        account_id: row.get(1)?,
        kind: CalendarKind::from_db_str(&kind_str),
        name: row.get(3)?,
        color: row.get::<_, i64>(4)? as u32,
        visible: row.get::<_, i64>(5)? != 0,
        read_only: row.get::<_, i64>(6)? != 0,
        remote_url: row.get(7)?,
        remote_id: row.get(8)?,
        sync_token: row.get(9)?,
        ctag: row.get(10)?,
        username: row.get(11)?,
        sort_order: row.get(12)?,
        last_synced_at: row.get(13)?,
        last_error: row.get(14)?,
    })
}

fn map_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<CalendarEvent> {
    let exdates_json: String = row.get(14)?;
    let status_str: String = row.get(15)?;
    let organizer_json: Option<String> = row.get(16)?;
    let attendees_json: String = row.get(17)?;
    let my_status_str: String = row.get(18)?;
    let reminder_i64: Option<i64> = row.get(19)?;
    Ok(CalendarEvent {
        id: row.get(0)?,
        calendar_id: row.get(1)?,
        uid: row.get(2)?,
        remote_href: row.get(3)?,
        remote_etag: row.get(4)?,
        title: row.get(5)?,
        description: row.get(6)?,
        location: row.get(7)?,
        meeting_url: row.get(8)?,
        start_ts: row.get(9)?,
        end_ts: row.get(10)?,
        all_day: row.get::<_, i64>(11)? != 0,
        tzid: row.get(12)?,
        rrule: row.get(13)?,
        exdates: serde_json::from_str(&exdates_json).unwrap_or_default(),
        status: EventStatus::from_str_lossy(&status_str),
        organizer: organizer_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok()),
        attendees: serde_json::from_str(&attendees_json).unwrap_or_default(),
        my_status: ParticipationStatus::from_ical(&my_status_str),
        reminder_mins: reminder_i64.and_then(|v| u32::try_from(v).ok()),
        source_message_id: row.get(20)?,
        sequence: row.get::<_, i64>(21)?.max(0) as u32,
        raw_ics: row.get(22)?,
        updated_at: row.get(23)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_store_crud_expansion_conflict_and_reminders() {
        let mut store = Store::open_in_memory().unwrap();
        let cals = store.list_calendars().unwrap();
        assert_eq!(cals.len(), 1);
        assert_eq!(cals[0].name, "我的日程");
        let cal_id = cals[0].id;

        let now = Utc::now().timestamp();
        let ev = store
            .upsert_calendar_event(
                &CalendarEvent {
                    id: 0,
                    calendar_id: cal_id,
                    uid: "ev-1@test".into(),
                    remote_href: None,
                    remote_etag: None,
                    title: "产品周会".into(),
                    description: "对齐 Q4 目标".into(),
                    location: "A栋 301".into(),
                    meeting_url: Some("https://meeting.tencent.com/dm/12345".into()),
                    start_ts: now + 600,
                    end_ts: now + 4200,
                    all_day: false,
                    tzid: None,
                    rrule: Some("FREQ=DAILY;COUNT=3".into()),
                    exdates: vec![],
                    status: EventStatus::Confirmed,
                    organizer: None,
                    attendees: vec![],
                    my_status: ParticipationStatus::Accepted,
                    reminder_mins: Some(15),
                    source_message_id: None,
                    sequence: 0,
                    raw_ics: None,
                    updated_at: now,
                },
                false,
            )
            .unwrap();

        let occs = store
            .query_calendar_occurrences(now - 3600, now + 5 * 86_400, true, None)
            .unwrap();
        assert_eq!(occs.len(), 3);

        // 冲突检测应能命中第一场
        let conflicts = store
            .find_conflicting_occurrences(now + 1200, now + 2400, Some("other-uid"))
            .unwrap();
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].title, "产品周会");

        // 搜索应能命中
        let hits = store.search_calendar_events("周会", 10, None).unwrap();
        assert_eq!(hits.len(), 1);

        // 10 分钟后开始的会议设了提前 15 分钟提醒，此刻应该已到期
        let due = store.list_due_reminders(now).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].event_id, ev.id);

        // 标记已触发后不再重复到期
        store
            .mark_reminder_fired(ev.id, due[0].occurrence_start, now)
            .unwrap();
        assert!(store.list_due_reminders(now).unwrap().is_empty());

        // 稍后提醒到 now + 300，到 now + 305 再次触发
        store
            .snooze_reminder(ev.id, due[0].occurrence_start, now + 300)
            .unwrap();
        assert!(store.list_due_reminders(now + 100).unwrap().is_empty());
        assert_eq!(store.list_due_reminders(now + 305).unwrap().len(), 1);
    }
}
