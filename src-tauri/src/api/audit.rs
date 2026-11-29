//! round99（外部协同 v2）：`GET /v1/audit` —— 只回**外部写**的摘要（契约 `query.audit`）。
//!
//! 数据源：`events.payload` 里带 `api_source` 的那些行（`record_event` 的唯一入口合并，
//! 见 `db::merge_api_audit`）。这里只读、只做形状转换：
//! - 支持 `batchId` / `from` / `to` 过滤；
//! - 一次最多 **500** 条（与 `query.events` 同一上限）；
//! - **只有 id 与标签**：标题 / 备注从不进 payload，所以这里也不可能漏出去。

use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::api::router::ApiError;

/// 单次上限（契约 `limits.maxEventsPerQuery`）
pub const MAX_ENTRIES: usize = 500;

/// 一条审计摘要。
fn to_entry(event_id: &str, block_id: Option<&str>, event_type: &str, payload: &str, created_at: i64) -> Option<Value> {
    let v: Value = serde_json::from_str(payload).ok()?;
    let source = v.get("api_source")?.as_str()?;
    Some(json!({
        "eventId": event_id,
        "eventType": event_type,
        "blockId": block_id,
        "createdAt": created_at,
        "batchId": v.get("batch_id").and_then(Value::as_str),
        "command": v.get("command").and_then(Value::as_str),
        "apiSource": source,
        "apiToken": v.get("api_token").and_then(Value::as_str),
        "affected": v.get("affected").cloned().unwrap_or_else(|| json!([])),
        "affectedCount": v.get("affectedCount").and_then(Value::as_i64).unwrap_or(0),
        "week": v.get("week").and_then(Value::as_i64),
    }))
}

/// 查外部写摘要（新的在前）。
pub fn entries(
    conn: &Connection,
    batch_id: Option<&str>,
    from: Option<i64>,
    to: Option<i64>,
) -> Result<Vec<Value>, ApiError> {
    let from = from.unwrap_or(0);
    let to = to.unwrap_or(i64::MAX);
    if from > to {
        return Err(ApiError::invalid("from must be <= to"));
    }
    let mut stmt = conn
        .prepare(
            "SELECT id, block_id, event_type, payload, created_at
               FROM events
              WHERE payload LIKE '%\"api_source\"%'
                AND created_at >= ?1 AND created_at <= ?2
              ORDER BY created_at DESC, rowid DESC
              LIMIT ?3",
        )
        .map_err(|e| failed("prepare audit", e))?;
    let rows = stmt
        .query_map(rusqlite::params![from, to, MAX_ENTRIES as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })
        .map_err(|e| failed("query audit", e))?;

    let mut out = Vec::new();
    for row in rows {
        let (id, block_id, event_type, payload, created_at) = row.map_err(|e| failed("read audit", e))?;
        let Some(payload) = payload else { continue };
        let Some(mut entry) = to_entry(&id, block_id.as_deref(), &event_type, &payload, created_at) else {
            continue;
        };
        if let Some(want) = batch_id {
            if entry.get("batchId").and_then(Value::as_str) != Some(want) {
                continue;
            }
        }
        out.push(entry.take());
    }
    Ok(out)
}

fn failed(what: &str, e: impl std::fmt::Display) -> ApiError {
    eprintln!("[api] {what} failed: {e}");
    ApiError::internal("audit failed")
}

/// 便捷：某个 batch 的事件数（测试 / 排障用）。
#[allow(dead_code)]
pub fn count_for_batch(conn: &Connection, batch_id: &str) -> Result<i64, String> {
    conn.query_row(
        "SELECT COUNT(*) FROM events WHERE payload LIKE ?1",
        [format!("%\"batch_id\":\"{batch_id}\"%")],
        |r| r.get(0),
    )
    .optional()
    .map_err(|e| format!("count audit: {e}"))?
    .ok_or_else(|| "count audit: no row".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn ctx(batch: &str, command: &str) -> db::ApiAuditCtx {
        db::ApiAuditCtx {
            source: "学业OS".into(),
            token: "t1".into(),
            batch_id: batch.into(),
            command: command.into(),
            week: None,
        }
    }

    /// 外部写 → 有审计；用户自己的写 → 不在审计里。
    #[test]
    fn test_only_external_writes_are_listed() {
        let conn = db::test_conn();
        let task = db::create_task(&conn, "线代", Some("学业 OS")).unwrap();
        // 用户自己建块（没有审计上下文）
        db::create_block(&conn, &task.id, 1_000, 2_800).unwrap();

        // 外部写（有上下文）
        let block = db::with_api_audit(Some(ctx("ba1", "createBlock")), || {
            db::create_block(&conn, &task.id, 4_000, 5_800)
        })
        .unwrap();

        let all = entries(&conn, None, None, None).unwrap();
        assert_eq!(all.len(), 1, "只有外部写进审计");
        assert_eq!(all[0]["batchId"], "ba1");
        assert_eq!(all[0]["command"], "createBlock");
        assert_eq!(all[0]["apiSource"], "学业OS");
        assert_eq!(all[0]["blockId"], block.id);

        // 按 batchId 过滤
        assert_eq!(entries(&conn, Some("ba1"), None, None).unwrap().len(), 1);
        assert_eq!(entries(&conn, Some("nope"), None, None).unwrap().len(), 0);

        // 时间窗
        assert_eq!(entries(&conn, None, None, Some(0)).unwrap().len(), 0, "未来窗没有");
        assert_eq!(entries(&conn, None, Some(0), None).unwrap().len(), 1);
        assert_eq!(entries(&conn, None, Some(10), Some(1)).unwrap_err().http, 422);
    }

    /// 补 `affected`：只改带审计字段的行；上限 50 + 总数；不带用户文本。
    #[test]
    fn test_attach_affected_caps_and_skips_user_events() {
        let conn = db::test_conn();
        let task = db::create_task(&conn, "这是一个很长的用户标题，绝不该进审计", Some("学业 OS")).unwrap();
        let block = db::with_api_audit(Some(ctx("ba2", "createBlock")), || {
            db::create_block(&conn, &task.id, 1_000, 2_800)
        })
        .unwrap();
        // 一条用户事件（不该被改）
        let user_block = db::create_block(&conn, &task.id, 4_000, 5_800).unwrap();
        conn.execute(
            "UPDATE events SET payload = '{\"kind\":\"user\"}' WHERE block_id = ?1",
            [&user_block.id],
        )
        .unwrap();

        let ids: Vec<String> = (0..60).map(|i| format!("id{i}")).collect();
        let changed = db::attach_api_affected(&conn, "ba2", &ids, Some(1_790_006_400)).unwrap();
        assert_eq!(changed, 1, "只改这一条外部事件");

        let entry = &entries(&conn, Some("ba2"), None, None).unwrap()[0];
        assert_eq!(entry["affectedCount"], 60);
        assert_eq!(entry["affected"].as_array().unwrap().len(), 50, "上限 50");
        assert_eq!(entry["week"], 1_790_006_400);

        let raw: String = conn
            .query_row("SELECT payload FROM events WHERE block_id = ?1", [&block.id], |r| r.get(0))
            .unwrap();
        assert!(!raw.contains("用户标题"), "审计 payload 不许带用户文本：{raw}");
        let user_raw: String = conn
            .query_row("SELECT payload FROM events WHERE block_id = ?1", [&user_block.id], |r| r.get(0))
            .unwrap();
        assert_eq!(user_raw, "{\"kind\":\"user\"}", "用户事件原样不动");
    }
}
