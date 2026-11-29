//! round98（外部协同 v1）：11 条只读端点的**实现** —— 复用现有 db / review / sanity / stats /
//! templates / repeats 的读函数，不新写 SQL（`categories` 与 `events` 是两条新查询，见下文）。
//!
//! 约定：
//! - 全部**只读**：不加锁外的副作用、不调 `record`、不广播；
//! - JSON 一律 camelCase（DTO 在 `dto.rs`）；
//! - DB 错误对外只说 `query failed`（细节进 `eprintln` + 500 的 `X-Correlation-Id`，由 server 补）。

use std::collections::HashSet;

use rusqlite::Connection;
use serde_json::{json, Value};

use crate::api::dto::*;
use crate::api::read_settings;
use crate::api::router::{ApiError, MAX_EVENTS};
use crate::{db, repeats, review, sanity, stats, templates};

const WEEK_SECONDS: i64 = 7 * 86_400;

fn failed(what: &str, e: String) -> ApiError {
    eprintln!("[api] {what} 失败：{e}");
    ApiError::internal("query failed")
}

/// rusqlite 的 `Error` → 同上（只出现在 `categories` 的准备 / 读取三处）。
fn failed_db(what: &str, e: rusqlite::Error) -> ApiError {
    failed(what, e.to_string())
}

/// 连通性检查：**只读设置**，不碰业务表。`scopes` = **这条 token 自己的**（round100）。
pub fn ping(conn: &Connection, port: u16, identity: &db::ApiToken) -> Result<Value, ApiError> {
    let s = read_settings(conn).map_err(|e| failed("read settings", e))?;
    Ok(json!({
        "app": "WakeyWeeky",
        "version": env!("CARGO_PKG_VERSION"),
        "port": port,
        "stateVersion": s.state_version,
        "scopes": crate::api::scopes_of(identity),
    }))
}

/// 当前 token 的裁剪视图（**不回 token 明文**；`token` 只给 id 与标签）。
/// 写字段 = **这条 token 自己的范围**（round100：每条 token 各带各的）。
pub fn whoami(conn: &Connection, identity: &db::ApiToken) -> Result<Value, ApiError> {
    let s = read_settings(conn).map_err(|e| failed("read settings", e))?;
    Ok(json!({
        "app": "WakeyWeeky",
        "version": env!("CARGO_PKG_VERSION"),
        "stateVersion": s.state_version,
        "scopes": crate::api::scopes_of(identity),
        "writeCategories": identity.scope.write_categories,
        "allowNewCategory": identity.scope.allow_new_category,
        "allowUncategorized": identity.scope.allow_uncategorized,
        "token": { "id": identity.id, "label": identity.label },
    }))
}

/// `/query/tasks`：默认不含已归档（`includeArchived=1` 才给全）。
pub fn tasks(conn: &Connection, include_archived: bool) -> Result<Vec<TaskDto>, ApiError> {
    let all = db::list_tasks(conn).map_err(|e| failed("read tasks", e))?;
    Ok(all
        .iter()
        // `ww-temp-hidden-task` 是临时块的宿主（归档态），不是用户任务：任何 `includeArchived` 下都不露
        .filter(|t| t.id != db::TEMP_TASK_ID && (include_archived || t.archived_at.is_none()))
        .map(TaskDto::from)
        .collect())
}

pub fn blocks(conn: &Connection, from: i64, to: i64) -> Result<Vec<BlockDto>, ApiError> {
    let rows = db::list_blocks(conn, from, to).map_err(|e| failed("read blocks", e))?;
    Ok(rows.iter().map(BlockDto::from).collect())
}

pub fn sequences(conn: &Connection, from: i64, to: i64) -> Result<Vec<SequenceDto>, ApiError> {
    let rows = db::list_sequences(conn, from, to).map_err(|e| failed("read sequences", e))?;
    Ok(rows.iter().map(SequenceDto::from).collect())
}

/// `/query/week`：这一周的块 + **这些块引用到的任务** + 序列（与原型同口径）。
/// 全量任务走 `/query/tasks`（避免一周边界上把 Backlog 全部塞进响应）。
pub fn week(conn: &Connection, week_start: i64) -> Result<WeekDto, ApiError> {
    let end = week_start
        .checked_add(WEEK_SECONDS)
        .ok_or_else(|| ApiError::invalid("weekStart is out of range"))?;
    let block_rows = db::list_blocks(conn, week_start, end).map_err(|e| failed("read blocks", e))?;
    let wanted: HashSet<String> = block_rows.iter().map(|b| b.task_id.clone()).collect();
    let task_rows = db::list_tasks(conn).map_err(|e| failed("read tasks", e))?;
    let tasks = task_rows
        .iter()
        .filter(|t| wanted.contains(&t.id))
        .map(TaskDto::from)
        .collect();
    let seq_rows = db::list_sequences(conn, week_start, end).map_err(|e| failed("read sequences", e))?;

    Ok(WeekDto {
        week_start,
        tasks,
        blocks: block_rows.iter().map(BlockDto::from).collect(),
        sequences: seq_rows.iter().map(SequenceDto::from).collect(),
    })
}

/// `/query/week-summary`：马赛克 + 理智曲线 + 统计（三份都复用现有实现）。
pub fn week_summary(conn: &Connection, week_start: i64) -> Result<WeekSummaryDto, ApiError> {
    let now = db::now();
    let mosaic = review::week_mosaic(conn, week_start, now).map_err(|e| failed("read mosaic", e))?;
    let curve = sanity::week_curve(conn, week_start, now).map_err(|e| failed("read sanity curve", e))?;
    let summary = stats::summary(conn, now, stats::RECENT_WEEKS, stats::reset_at(conn))
        .map_err(|e| failed("read stats", e))?;

    Ok(WeekSummaryDto {
        mosaic: mosaic.iter().map(MosaicBlockDto::from).collect(),
        sanity_curve: SanityWeekDto::from(&curve),
        stats: StatsDto::from(&summary),
    })
}

/// `/query/categories`：去重后的分类名（**用量降序**，并列按名字）。
///
/// 与前端 `utils/category.ts` 的口径对齐：排除临时安排块的隐藏任务、含已归档任务、`TRIM` 空白。
/// 已知差异（诚实口径）：并列时前端用 `localeCompare`、这里用 SQLite 的二进制排序，非 ASCII 可能不同。
pub fn categories(conn: &Connection) -> Result<Vec<String>, ApiError> {
    let mut stmt = conn
        .prepare(
            "SELECT TRIM(category) AS name, COUNT(*) AS n FROM tasks \
             WHERE category IS NOT NULL AND TRIM(category) <> '' AND id <> ?1 \
             GROUP BY TRIM(category) ORDER BY n DESC, name ASC",
        )
        .map_err(|e| failed_db("prepare categories query", e))?;
    let rows = stmt
        .query_map([db::TEMP_TASK_ID], |r| r.get::<_, String>(0))
        .map_err(|e| failed_db("read categories", e))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| failed_db("read category row", e))?);
    }
    Ok(out)
}

/// `/query/events`：左闭右开时间窗 + 可选块过滤；**最多 500 条**（契约 limits）。
pub fn events(
    conn: &Connection,
    from: i64,
    to: i64,
    block_id: Option<&str>,
) -> Result<Vec<EventDto>, ApiError> {
    let rows = db::list_events(conn, from, to, block_id, MAX_EVENTS)
        .map_err(|e| failed("read events", e))?;
    Ok(rows
        .iter()
        .map(|e| EventDto {
            id: e.id.clone(),
            block_id: e.block_id.clone(),
            event_type: e.event_type.clone(),
            payload: e.payload.clone(),
            created_at: e.created_at,
        })
        .collect())
}

pub fn templates(conn: &Connection) -> Result<Vec<TemplateDto>, ApiError> {
    let rows = templates::list_templates(conn).map_err(|e| failed("read templates", e))?;
    Ok(rows.iter().map(TemplateDto::from).collect())
}

pub fn repeats(conn: &Connection, task_id: Option<&str>) -> Result<Vec<RepeatDto>, ApiError> {
    let rows = repeats::list_repeats(conn, task_id).map_err(|e| failed("read repeats", e))?;
    Ok(rows.iter().map(RepeatDto::from).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::SkeletonRow;
    use rusqlite::params;
    use serde_json::to_value;

    /// 固定的一周：2026-09-21（周一）00:00 本地 —— 与原型/文档里的样本同一周。
    const WEEK: i64 = 1_790_006_400;

    fn seed_task(conn: &Connection, title: &str, category: Option<&str>) -> String {
        db::create_task(conn, title, category).expect("建任务失败").id
    }

    fn insert_event(conn: &Connection, block_id: &str, at: i64, ty: &str) {
        conn.execute(
            "INSERT INTO events (id, block_id, event_type, payload, created_at) VALUES (?1,?2,?3,NULL,?4)",
            params![uuid::Uuid::new_v4().to_string(), block_id, ty, at],
        )
        .expect("插事件失败");
    }

    /// ping / whoami：形状与契约一致；写字段 = **这条 token 自己的**（两条互不影响）。
    #[test]
    fn test_ping_and_whoami_shape() {
        let conn = db::test_conn();
        let me = db::ApiToken {
            id: "t1".into(),
            label: "学业OS".into(),
            token: "0123456789abcdef0123456789abcdef".into(), // privacy-scan:allow —— 测试用假 token
            created_at: 1_000,
            last_used_at: None,
            revoked_at: None,
            scope: db::ApiTokenScope {
                write_categories: vec!["学业 OS".into()],
                allow_new_category: true,
                allow_uncategorized: false,
            },
        };
        let p = ping(&conn, 39123, &me).unwrap();
        assert_eq!(p["app"], "WakeyWeeky");
        assert_eq!(p["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(p["port"], 39123);
        assert_eq!(p["stateVersion"], 0);
        assert_eq!(
            p["scopes"],
            json!(["read", "write:category:学业 OS", "write:new-category"])
        );

        let w = whoami(&conn, &me).unwrap();
        assert_eq!(
            w["scopes"],
            json!(["read", "write:category:学业 OS", "write:new-category"])
        );
        assert_eq!(w["writeCategories"], json!(["学业 OS"]));
        assert_eq!(w["allowNewCategory"], true);
        assert_eq!(w["allowUncategorized"], false);
        assert_eq!(w["token"]["id"], "t1");
        assert_eq!(w["token"]["label"], "学业OS");
        assert!(w.get("token_value").is_none(), "绝不能回 token 明文");

        // 另一条只勾「未分类」→ whoami 只看到它自己的范围
        let other = db::ApiToken {
            scope: db::ApiTokenScope {
                write_categories: vec![],
                allow_new_category: false,
                allow_uncategorized: true,
            },
            id: "t2".into(),
            label: "茶话会".into(),
            ..me.clone()
        };
        let o = whoami(&conn, &other).unwrap();
        assert_eq!(o["scopes"], json!(["read", "write:uncategorized"]));
        assert_eq!(o["writeCategories"], json!([]));
        assert_eq!(o["allowUncategorized"], true);
    }

    /// week：只带「这一周块引用到的任务」；块 / 序列形状 camelCase。
    #[test]
    fn test_week_shape_and_task_filter() {
        let conn = db::test_conn();
        let used = seed_task(&conn, "线代 3.2", Some("学业 OS"));
        let unused = seed_task(&conn, "跑步", Some("健康"));
        db::create_block(&conn, &used, WEEK + 9 * 3600, WEEK + 10 * 3600).unwrap();

        let w = week(&conn, WEEK).unwrap();
        assert_eq!(w.week_start, WEEK);
        assert_eq!(w.blocks.len(), 1);
        assert_eq!(w.tasks.len(), 1, "没块的 {} 不该出现", unused);
        assert_eq!(w.tasks[0].id, used);
        assert_eq!(w.sequences.len(), 0);

        let v = to_value(&w).unwrap();
        assert!(v.get("weekStart").is_some(), "顶层必须 camelCase：{v}");
        assert!(v.get("tasks").is_some() && v.get("blocks").is_some());
        let b = &v["blocks"][0];
        assert!(b.get("taskId").is_some() && b.get("startAt").is_some(), "块必须 camelCase：{b}");
        assert!(b.get("isTemp").is_some() && b.get("repeatNote").is_some());
        assert!(v["blocks"][0].get("task_id").is_none(), "不能漏 snake_case");
    }

    /// tasks：默认不含已归档；`includeArchived` 才给全。
    #[test]
    fn test_tasks_include_archived() {
        let conn = db::test_conn();
        let a = seed_task(&conn, "归档我", Some("杂"));
        db::archive_task(&conn, &a).unwrap();
        let b = seed_task(&conn, "留着我", None);

        let visible = tasks(&conn, false).unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].id, b);
        let all = tasks(&conn, true).unwrap();
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|t| t.id == a && t.archived_at.is_some()));
    }

    /// tasks：`ww-temp-hidden-task` 永不出现（even includeArchived）；临时块仍能通过块读到。
    #[test]
    fn test_tasks_hide_the_temp_host_task() {
        let conn = db::test_conn();
        let real = seed_task(&conn, "真任务", None);
        db::create_temp_block(&conn, WEEK + 3600, WEEK + 7200).unwrap();
        let visible = tasks(&conn, false).unwrap();
        assert!(visible.iter().all(|t| t.id != db::TEMP_TASK_ID));
        assert!(visible.iter().any(|t| t.id == real));
        let all = tasks(&conn, true).unwrap();
        assert!(all.iter().all(|t| t.id != db::TEMP_TASK_ID), "归档开关也不该放出宿主任务");

        // 临时块本身仍在 week 里，taskId 指向宿主（契约里写明）
        let w = week(&conn, WEEK).unwrap();
        assert!(w.blocks.iter().any(|b| b.is_temp && b.task_id == db::TEMP_TASK_ID));
    }

    /// categories：排除临时隐藏任务、TRIM 空白、含已归档、用量降序。
    #[test]
    fn test_categories_order_and_exclusions() {
        let conn = db::test_conn();
        seed_task(&conn, "甲", Some("学业 OS"));
        seed_task(&conn, "乙", Some("学业 OS"));
        seed_task(&conn, "丙", Some("健康"));
        seed_task(&conn, "丁", None);
        // 已归档也挂分类（前端 usedCategories 也数它们）
        let arc = seed_task(&conn, "戊", Some("学业 OS"));
        db::archive_task(&conn, &arc).unwrap();
        // 空白分类：TRIM 后归到「学业 OS」
        conn.execute(
            "INSERT INTO tasks (id, title, category, created_at, archived_at) VALUES ('ws-1','空白','  学业 OS  ',?1,NULL)",
            params![db::now()],
        )
        .unwrap();
        // 临时隐藏任务带分类：必须排掉
        conn.execute(
            "INSERT INTO tasks (id, title, category, created_at, archived_at) VALUES (?1,'临时','临时分类',?2,NULL)",
            params![db::TEMP_TASK_ID, db::now()],
        )
        .unwrap();

        let out = categories(&conn).unwrap();
        assert_eq!(out, vec!["学业 OS".to_string(), "健康".to_string()]);
    }

    /// events：时间窗左闭右开、可按块过滤、上限 500 条。
    #[test]
    fn test_events_window_filter_and_cap() {
        let conn = db::test_conn();
        let t = seed_task(&conn, "线代", Some("学业 OS"));
        let blk = db::create_block(&conn, &t, WEEK + 3600, WEEK + 7200).unwrap();
        insert_event(&conn, &blk.id, 100, "create");
        insert_event(&conn, &blk.id, 200, "complete");
        insert_event(&conn, &blk.id, 300, "skip");
        insert_event(&conn, "other", 200, "create");

        let window = events(&conn, 100, 300, None).unwrap();
        assert_eq!(window.len(), 3, "左闭右开：100 进、300 不进（200 有两条）");
        assert_eq!(window[0].event_type, "create");
        assert!(window[0].created_at >= 100);

        let by_block = events(&conn, 0, 1000, Some(&blk.id)).unwrap();
        assert_eq!(by_block.len(), 3, "只取这个块");

        // 上限：600 条里只回 500（契约 limits.maxEventsPerQuery）
        let tx = conn.unchecked_transaction().unwrap();
        for i in 0..600 {
            tx.execute(
                "INSERT INTO events (id, block_id, event_type, payload, created_at) VALUES (?1,?2,'create',NULL,?3)",
                params![format!("bulk-{i}"), blk.id, 1_000 + i],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        let capped = events(&conn, 999, 2_000, None).unwrap();
        assert_eq!(capped.len(), MAX_EVENTS);
    }

    /// 模板 / 重复规则：空库返回空数组；建一条后字段是 camelCase。
    #[test]
    fn test_templates_and_repeats() {
        let conn = db::test_conn();
        assert!(templates(&conn).unwrap().is_empty());
        assert!(repeats(&conn, None).unwrap().is_empty());

        let t = seed_task(&conn, "线代", Some("学业 OS"));
        crate::templates::create_template(
            &conn,
            "工作日",
            &[SkeletonRow {
                start_min: 540,
                duration_min: 120,
                layer: "required".into(),
                title: Some("线代".into()),
                category: Some("学业 OS".into()),
                label: None,
            }],
        )
        .unwrap();
        crate::repeats::create_repeat(&conn, &t, 2, 600, "elastic").unwrap();

        let tpl = templates(&conn).unwrap();
        assert_eq!(tpl.len(), 1);
        assert_eq!(tpl[0].block_count, 1);
        let rep = repeats(&conn, Some(&t)).unwrap();
        assert_eq!(rep.len(), 1);
        assert_eq!(rep[0].weekday, 2);
        let v = to_value(&rep[0]).unwrap();
        assert!(v.get("taskId").is_some() && v.get("startMin").is_some(), "{v}");
    }

    /// week-summary：三份都在，且嵌套 JSON 也是 camelCase。
    #[test]
    fn test_week_summary_shape() {
        let conn = db::test_conn();
        let t = seed_task(&conn, "线代", Some("学业 OS"));
        db::create_block(&conn, &t, WEEK + 3600, WEEK + 7200).unwrap();
        let s = week_summary(&conn, WEEK).unwrap();
        assert_eq!(s.mosaic.len(), 1);
        assert_eq!(s.sanity_curve.days.len(), 7);

        let v = to_value(&s).unwrap();
        assert!(v.get("sanityCurve").is_some(), "{v}");
        assert!(v["sanityCurve"].get("weekStart").is_some());
        assert!(v["sanityCurve"]["days"][0].get("energyPct").is_some());
        assert!(v["stats"].get("totalEvents").is_some());
        assert!(v["stats"].get("onTimePct").is_some());
        assert!(v["mosaic"][0].get("mosaicState").is_some());
        assert!(v["mosaic"][0].get("isTemp").is_some());
    }
}
