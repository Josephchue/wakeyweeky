//! round99（外部协同 v2）：**写请求的执行层** —— 22 条单写 + `plan/apply` 的调度、撤销、响应形状。
//!
//! 分工：
//! - `ops.rs`：单个操作「怎么落库 / 怎么判权」；
//! - `plan.rs`：一批计划「怎么解析 / 预检 / 顺序执行」；
//! - 本文件：**一次 HTTP 写请求** = 解析好的 `WriteCall` → 撤销层（`record` / `record_batch`）
//!   → 统一响应（契约形状）→ 附带审计 / 推送需要的元数据。
//!
//! 撤销标签：`外部：<token 标签>/<batch 短 id>` —— 用户按 Ctrl+Z 时看得出是谁动的。
//! 单写 = 一步；`plan/apply` 整批 = 一步（`record_batch`，失败整批回滚）。

use rusqlite::Connection;
use serde_json::{json, Value};

use crate::api::dto::{BlockDto, SequenceDto, TaskDto};
use crate::api::ops::{self, WriteCtx};
use crate::api::plan::{self, PlanPreview, Step};
use crate::api::router::ApiError;
use crate::commands::blocks::CopySpec;
use crate::commands::history::{record, record_batch};
use crate::db::{self, ApiToken};
use crate::AppState;

/// 一次写请求（路由层解析好之后交给这里）。
#[derive(Debug, Clone, PartialEq)]
pub enum WriteCall {
    CreateTask { title: String, category: Option<String> },
    UpdateTask {
        id: String,
        title: Option<String>,
        category: Option<Option<String>>,
        estimated_minutes: Option<i64>,
    },
    RenameTask { id: String, title: String },
    ReorderTasks { ids: Vec<String> },
    DeleteTask { id: String },
    ArchiveTask { id: String },
    CreateBlock { task_id: String, start_at: i64, end_at: i64, layer: Option<String> },
    CreateCopyBlocks { specs: Vec<CopySpec> },
    UpdateBlock {
        id: String,
        layer: Option<String>,
        start_at: Option<i64>,
        end_at: Option<i64>,
        label: Option<String>,
    },
    MoveBlocks { moves: Vec<(String, i64)> },
    SetBlocksLayer { ids: Vec<String>, layer: String },
    DeleteBlock { id: String },
    DeleteBlocks { ids: Vec<String> },
    MarkBlockDone { id: String },
    MarkBlockMissed { id: String },
    MarkBlocks { ids: Vec<String>, status: String },
    PostponeBlock { id: String, new_start_at: i64 },
    CreateSequence { name: String, block_ids: Vec<String> },
    LinkAfter { after_block_id: String, block_id: String, name: Option<String> },
    RemoveSequenceMember { sequence_id: String, block_id: String },
    DeleteSequence { id: String },
    ApplyPlan { dry_run: bool, expected_version: Option<i64>, steps: Vec<Step> },
}

impl WriteCall {
    /// 撤销标签里的动词（人类可读；只进撤销提示与日志，不进 i18n 文案）。
    pub fn kind(&self) -> &'static str {
        match self {
            WriteCall::CreateTask { .. } => "createTask",
            WriteCall::UpdateTask { .. } => "updateTask",
            WriteCall::RenameTask { .. } => "renameTask",
            WriteCall::ReorderTasks { .. } => "reorderTasks",
            WriteCall::DeleteTask { .. } => "deleteTask",
            WriteCall::ArchiveTask { .. } => "archiveTask",
            WriteCall::CreateBlock { .. } => "createBlock",
            WriteCall::CreateCopyBlocks { .. } => "createBlocks",
            WriteCall::UpdateBlock { .. } => "updateBlock",
            WriteCall::MoveBlocks { .. } => "moveBlocks",
            WriteCall::SetBlocksLayer { .. } => "setBlocksLayer",
            WriteCall::DeleteBlock { .. } => "deleteBlock",
            WriteCall::DeleteBlocks { .. } => "deleteBlocks",
            WriteCall::MarkBlockDone { .. } => "markBlockDone",
            WriteCall::MarkBlockMissed { .. } => "markBlockMissed",
            WriteCall::MarkBlocks { .. } => "markBlocks",
            WriteCall::PostponeBlock { .. } => "postponeBlock",
            WriteCall::CreateSequence { .. } => "createSequence",
            WriteCall::LinkAfter { .. } => "linkAfter",
            WriteCall::RemoveSequenceMember { .. } => "removeSequenceMember",
            WriteCall::DeleteSequence { .. } => "deleteSequence",
            WriteCall::ApplyPlan { .. } => "plan.apply",
        }
    }

}

/// 一次写请求的结果：响应体 + 审计 / 推送 / 幂等要用的元数据。
#[derive(Debug, Clone)]
pub struct WriteOutcome {
    pub body: Value,
    pub tasks: usize,
    pub blocks: usize,
    pub sequences: usize,
    pub task_ids: Vec<String>,
    pub block_ids: Vec<String>,
    pub weeks: Vec<i64>,
    pub dry_run: bool,
}

impl WriteOutcome {
    fn simple(body: Value) -> Self {
        Self {
            body,
            tasks: 0,
            blocks: 0,
            sequences: 0,
            task_ids: Vec::new(),
            block_ids: Vec::new(),
            weeks: Vec::new(),
            dry_run: false,
        }
    }
}

/// 撤销标签：`外部：<token 标签>/<batch 短 id>`（没有身份时回落 `api`，仅供测试 / 内部调用）。
pub fn undo_label(identity: Option<&ApiToken>, batch_id: &str) -> String {
    let who = identity.map(|t| t.label.as_str()).filter(|l| !l.is_empty()).unwrap_or("api");
    let short: String = batch_id.chars().take(6).collect();
    crate::tf!(crate::i18n::msg::ERR_API_01, who = who, batch = short)
}

/// 写请求的对外结果：真写的结果 / 幂等回放。
#[derive(Debug, Clone)]
pub enum WriteReply {
    Fresh(WriteOutcome),
    Replayed { status: u16, body: String },
}

/// **带幂等与乐观锁**的一次写请求（路由层解析好之后调这个）。
///
/// 顺序：幂等预检（命中就回放，什么都不写）→ 执行（撤销）→ 版本 +1（仅真写成功）
/// → 记幂等（仅终态）→ 顺手清理过期记录。
///
/// `dryRun` 不 +1、不记幂等（它本来就没写库，回放它没有意义）。
#[allow(clippy::too_many_arguments)] // HTTP 请求字段一一对应；拆 struct 只多一层搬运
pub fn execute_request(
    state: &AppState,
    identity: Option<&ApiToken>,
    method: &str,
    target: &str,
    body: &[u8],
    idem_key: Option<&str>,
    call: &WriteCall,
    batch_id: &str,
    now: i64,
) -> Result<WriteReply, ApiError> {
    let mut fingerprint = String::new();
    if let Some(key) = idem_key {
        if !crate::api::idempotency::valid_key(key) {
            return Err(ApiError::invalid(
                "Idempotency-Key must be 1–128 visible ASCII characters",
            ));
        }
        fingerprint = crate::api::idempotency::fingerprint(method, target, body);
        let conn = state.db.lock().map_err(|e| ops::failed("lock db", e.to_string()))?;
        match crate::api::idempotency::check(&conn, key, &fingerprint)
            .map_err(|e| ops::failed("read idempotency", e))?
        {
            crate::api::idempotency::Idem::Miss => {}
            crate::api::idempotency::Idem::Replay { status, body } => {
                return Ok(WriteReply::Replayed { status, body });
            }
            crate::api::idempotency::Idem::Conflict => {
                return Err(ApiError::invalid(
                    "Idempotency-Key was reused with a different request",
                ));
            }
        }
    }

    let result = execute(state, identity, call, batch_id);

    let (status, body_text) = match &result {
        Ok(out) => {
            if out.dry_run {
                (200, out.body.to_string())
            } else {
                {
                    let conn = state.db.lock().map_err(|e| ops::failed("lock db", e.to_string()))?;
                    crate::api::idempotency::bump_version(&conn)
                        .map_err(|e| ops::failed("bump state version", e))?;
                }
                (200, out.body.to_string())
            }
        }
        Err(e) => (e.http, e.body()),
    };

    if let Some(key) = idem_key {
        let dry_run = matches!(call, WriteCall::ApplyPlan { dry_run: true, .. });
        if !dry_run && crate::api::idempotency::is_terminal(status) {
            if let Ok(conn) = state.db.lock() {
                if let Err(e) = crate::api::idempotency::remember(
                    &conn, key, &fingerprint, status, &body_text, now,
                ) {
                    eprintln!("[api] 记幂等失败（忽略）：{e}");
                }
                if let Err(e) = crate::api::idempotency::prune(&conn, now) {
                    eprintln!("[api] 清理幂等记录失败（忽略）：{e}");
                }
            }
        }
    }

    match result {
        Ok(out) => Ok(WriteReply::Fresh(out)),
        Err(e) => Err(e),
    }
}

/// 执行一次写请求（撤销 + 响应形状；不做幂等 / 排队 / 推送 —— 那些在调用方）。
pub fn execute(
    state: &AppState,
    identity: Option<&ApiToken>,
    call: &WriteCall,
    batch_id: &str,
) -> Result<WriteOutcome, ApiError> {
    let label = undo_label(identity, batch_id);
    // 审计上下文（线程局部）：只在这次执行段里生效，`record_event` 会把它合并进 payload
    let audit = db::ApiAuditCtx {
        source: identity.map(|t| t.label.clone()).filter(|l| !l.is_empty()).unwrap_or_else(|| "api".into()),
        token: identity.map(|t| t.id.chars().take(8).collect()).unwrap_or_default(),
        batch_id: batch_id.to_string(),
        command: call.kind().to_string(),
        week: None,
    };
    // round100：范围取自**这条 token 的行**（没有 identity = 只读，失败方向收紧）。
    let scope = identity.map(crate::api::scope::WriteScope::from_token).unwrap_or_default();
    let result = db::with_api_audit(Some(audit), || match call {
        WriteCall::ApplyPlan { dry_run, expected_version, steps } => {
            execute_plan(state, &label, *dry_run, *expected_version, steps, batch_id, &scope)
        }
        _ => {
            // 单写：`record` 一步撤销；ApiError 通过 side-channel 原样带回（`record` 的通道是 String）
            let mut api_err: Option<ApiError> = None;
            let res = record(state, &label, |conn| match run_single(conn, call, &scope) {
                Ok(v) => Ok(v),
                Err(e) => {
                    api_err = Some(e);
                    Err("api write failed".to_string())
                }
            });
            match res {
                Ok(v) => Ok(v),
                Err(_) => Err(api_err.unwrap_or_else(|| ApiError::internal("write failed"))),
            }
        }
    });

    // 写成功后：① 先把本批成功写到的新分类补进这条 token 的范围（EX-8，读-改-写同一把锁）；
    // ② 再补 `affected`（执行完才知道最终 id 列表；幂等回放 / 失败不补）
    if let Ok(out) = &result {
        if !out.dry_run {
            let mut affected: Vec<String> = Vec::new();
            for id in out.task_ids.iter().chain(out.block_ids.iter()) {
                if !affected.contains(id) {
                    affected.push(id.clone());
                }
            }
            let week = out.weeks.first().copied();
            if let Ok(conn) = state.db.lock() {
                if let Some(token) = identity {
                    if let Err(e) = grant_new_categories(&conn, token, &out.task_ids) {
                        eprintln!("[api] 自动授权新分类失败（忽略）：{e}");
                    }
                }
                if let Err(e) = db::attach_api_affected(&conn, batch_id, &affected, week) {
                    eprintln!("[api] 补审计 affected 失败（忽略）：{e}");
                }
            }
        }
    }
    result
}

/// EX-8（round100.1=P1=A）：本批**成功写到**的新分类自动加入这条 token 的写范围。
///
/// 口径（plan §1.1）：
/// - 只有 `allow_new_category` 为真才补；读-改-写在同一把锁里（先读**当前**行，避开旧快照与并发覆盖）；
/// - 只按 `task_ids` 派生分类：能写成功就说明它已在范围里，或是开关放行的新分类；
///   块级写（move / mark / delete / setLayer）不可能凭空造分类（不在范围的话本批早就 403）；
/// - 幂等：已在列表不重复加（顺序稳定，追加在末尾）；没新增就不写库；
/// - `api_tokens` 不进撤销快照 —— 撤销这批**不回退**授权（与「删 token」同类）。
fn grant_new_categories(
    conn: &Connection,
    token: &ApiToken,
    task_ids: &[String],
) -> Result<(), String> {
    if task_ids.is_empty() {
        return Ok(());
    }
    // token 刚被删掉 → 没什么可授权；范围没开开关 → 本批只有已有分类，不用补
    let Some(row) = db::load_api_token(conn, &token.id)? else { return Ok(()) };
    if !row.scope.allow_new_category {
        return Ok(());
    }
    let mut merged = row.scope.write_categories.clone();
    let mut added = false;
    for id in task_ids {
        let Some(Some(category)) = crate::api::scope::category_of_task(conn, id)? else { continue };
        let name = category.trim();
        if name.is_empty() || merged.iter().any(|c| c == name) {
            continue;
        }
        merged.push(name.to_string());
        added = true;
    }
    if !added {
        return Ok(());
    }
    db::update_api_token_scope(
        conn,
        &row.id,
        &db::ApiTokenScope {
            write_categories: merged,
            allow_new_category: row.scope.allow_new_category,
            allow_uncategorized: row.scope.allow_uncategorized,
        },
    )?;
    Ok(())
}

/// 单写的落库 + 响应（在 `record` 闭包里跑；**不要再调 `record`**）。
fn run_single(
    conn: &Connection,
    call: &WriteCall,
    scope: &crate::api::scope::WriteScope,
) -> Result<WriteOutcome, ApiError> {
    let ctx = WriteCtx::load(conn, scope.clone())?;
    match call {
        WriteCall::CreateTask { title, category } => {
            let t = ops::create_task(&ctx, title, category.as_deref())?;
            let mut out = WriteOutcome::simple(json!({ "task": TaskDto::from(&t) }));
            out.tasks = 1;
            out.task_ids.push(t.id);
            Ok(out)
        }
        WriteCall::UpdateTask { id, title, category, estimated_minutes } => {
            let t = ops::update_task(
                &ctx,
                id,
                title.as_deref(),
                category.as_ref().map(|c| c.as_deref()),
                *estimated_minutes,
            )?;
            let mut out = WriteOutcome::simple(json!({ "task": TaskDto::from(&t) }));
            out.tasks = 1;
            out.task_ids.push(t.id);
            Ok(out)
        }
        WriteCall::RenameTask { id, title } => {
            let t = ops::rename_task(&ctx, id, title)?;
            let mut out = WriteOutcome::simple(json!({ "task": TaskDto::from(&t) }));
            out.tasks = 1;
            out.task_ids.push(t.id);
            Ok(out)
        }
        WriteCall::ReorderTasks { ids } => {
            let reordered = ops::reorder_tasks(&ctx, ids)?;
            let mut out = WriteOutcome::simple(json!({ "reordered": reordered }));
            out.tasks = reordered;
            out.task_ids = ids.clone();
            Ok(out)
        }
        WriteCall::DeleteTask { id } => {
            let deleted = ops::delete_task(&ctx, id)?;
            let mut out = WriteOutcome::simple(json!({ "deletedBlocks": deleted }));
            out.tasks = 1;
            out.task_ids.push(id.clone());
            Ok(out)
        }
        WriteCall::ArchiveTask { id } => {
            ops::archive_task(&ctx, id)?;
            let mut out = WriteOutcome::simple(json!({}));
            out.tasks = 1;
            out.task_ids.push(id.clone());
            Ok(out)
        }
        WriteCall::CreateBlock { task_id, start_at, end_at, layer } => {
            let res = ops::create_block(&ctx, task_id, *start_at, *end_at, layer.as_deref())?;
            let mut out = WriteOutcome::simple(json!({
                "block": BlockDto::from(&res.block),
                "merged": res.merged,
            }));
            out.blocks = 1;
            out.task_ids.push(task_id.clone());
            out.block_ids.push(res.block.id.clone());
            out.push_week(res.block.start_at);
            Ok(out)
        }
        WriteCall::CreateCopyBlocks { specs } => {
            let results = ops::create_copy_blocks(&ctx, specs)?;
            let blocks: Vec<BlockDto> = results.iter().map(|r| BlockDto::from(&r.block)).collect();
            let merged = results.iter().filter(|r| r.merged).count();
            let created = results.len() - merged;
            let mut out = WriteOutcome::simple(json!({
                "blocks": blocks,
                "created": created,
                "merged": merged,
            }));
            out.blocks = results.len();
            for r in &results {
                if !out.task_ids.iter().any(|t| t == &r.block.task_id) {
                    out.task_ids.push(r.block.task_id.clone());
                }
                out.block_ids.push(r.block.id.clone());
                out.push_week(r.block.start_at);
            }
            Ok(out)
        }
        WriteCall::UpdateBlock { id, layer, start_at, end_at, label } => {
            let res = ops::update_block(
                &ctx,
                id,
                layer.as_deref(),
                *start_at,
                *end_at,
                label.as_deref(),
            )?;
            let mut out = WriteOutcome::simple(move_json(&res));
            out.blocks = 1;
            out.task_ids.push(res.block.task_id.clone());
            out.block_ids.push(res.block.id.clone());
            out.push_week(res.block.start_at);
            Ok(out)
        }
        WriteCall::MoveBlocks { moves } => {
            let res = ops::move_blocks(&ctx, moves)?;
            let mut out = WriteOutcome::simple(json!({
                "moved": res.changed,
                "merged": res.merged,
                "skipped": res.failed,
                "cascaded": res.cascaded,
                "historyMoved": res.history_moved,
            }));
            out.blocks = res.changed;
            for (id, start) in moves {
                out.block_ids.push(id.clone());
                out.push_week(*start);
            }
            Ok(out)
        }
        WriteCall::SetBlocksLayer { ids, layer } => {
            let res = ops::set_layer(&ctx, ids, layer)?;
            let mut out = WriteOutcome::simple(json!({
                "changed": res.changed,
                "merged": res.merged,
                "failed": res.failed,
            }));
            out.blocks = res.changed;
            out.block_ids = ids.clone();
            Ok(out)
        }
        WriteCall::DeleteBlock { id } => {
            let deleted = ops::delete_block(&ctx, id)?;
            let mut out = WriteOutcome::simple(json!({ "deletedBlocks": deleted }));
            out.blocks = deleted;
            out.block_ids.push(id.clone());
            Ok(out)
        }
        WriteCall::DeleteBlocks { ids } => {
            let deleted = ops::delete_blocks(&ctx, ids)?;
            let mut out = WriteOutcome::simple(json!({ "deletedBlocks": deleted }));
            out.blocks = deleted;
            out.block_ids = ids.clone();
            Ok(out)
        }
        WriteCall::MarkBlockDone { id } => {
            let block = ops::mark_one(&ctx, id, "done")?;
            let mut out = WriteOutcome::simple(json!({ "block": BlockDto::from(&block) }));
            out.blocks = 1;
            out.task_ids.push(block.task_id.clone());
            out.block_ids.push(block.id.clone());
            out.push_week(block.start_at);
            Ok(out)
        }
        WriteCall::MarkBlockMissed { id } => {
            let block = ops::mark_one(&ctx, id, "missed")?;
            let mut out = WriteOutcome::simple(json!({ "block": BlockDto::from(&block) }));
            out.blocks = 1;
            out.task_ids.push(block.task_id.clone());
            out.block_ids.push(block.id.clone());
            out.push_week(block.start_at);
            Ok(out)
        }
        WriteCall::MarkBlocks { ids, status } => {
            let marked = ops::mark_blocks(&ctx, ids, status)?;
            let mut out = WriteOutcome::simple(json!({ "marked": marked }));
            out.blocks = marked;
            out.block_ids = ids.clone();
            Ok(out)
        }
        WriteCall::PostponeBlock { id, new_start_at } => {
            let res = ops::postpone(&ctx, id, *new_start_at)?;
            let mut out = WriteOutcome::simple(move_json(&res));
            out.blocks = 1;
            out.task_ids.push(res.block.task_id.clone());
            out.block_ids.push(res.block.id.clone());
            out.push_week(res.block.start_at);
            Ok(out)
        }
        WriteCall::CreateSequence { name, block_ids } => {
            let seq = ops::create_sequence(&ctx, name, block_ids)?;
            let mut out = WriteOutcome::simple(json!({ "sequence": SequenceDto::from(&seq) }));
            out.sequences = 1;
            out.block_ids = seq.members.iter().map(|m| m.block_id.clone()).collect();
            Ok(out)
        }
        WriteCall::LinkAfter { after_block_id, block_id, name } => {
            let res = ops::link_after(&ctx, after_block_id, block_id, name.as_deref())?;
            let mut out = WriteOutcome::simple(move_json(&res));
            out.blocks = 1;
            out.task_ids.push(res.block.task_id.clone());
            out.block_ids.push(after_block_id.clone());
            out.block_ids.push(block_id.clone());
            out.push_week(res.block.start_at);
            Ok(out)
        }
        WriteCall::RemoveSequenceMember { sequence_id, block_id } => {
            let removed = ops::remove_sequence_member(&ctx, sequence_id, block_id)?;
            let mut out = WriteOutcome::simple(json!({ "removed": removed }));
            out.blocks = 1;
            out.block_ids.push(block_id.clone());
            Ok(out)
        }
        WriteCall::DeleteSequence { id } => {
            let removed = ops::delete_sequence(&ctx, id)?;
            let mut out = WriteOutcome::simple(json!({ "removedMembers": removed }));
            out.sequences = 1;
            Ok(out)
        }
        WriteCall::ApplyPlan { .. } => Err(ApiError::internal("plan must not reach run_single")),
    }
}

/// 计划：dryRun 只校验；真写包 `record_batch`（整批一步撤销 / 失败整批回滚）。
fn execute_plan(
    state: &AppState,
    label: &str,
    dry_run: bool,
    expected_version: Option<i64>,
    steps: &[Step],
    batch_id: &str,
    scope: &crate::api::scope::WriteScope,
) -> Result<WriteOutcome, ApiError> {
    if dry_run {
        let conn = state.db.lock().map_err(|e| ops::failed("lock db", e.to_string()))?;
        let ctx = WriteCtx::load(&conn, scope.clone())?;
        check_version(&ctx, expected_version)?;
        let preview: PlanPreview = plan::validate(&ctx, steps)?;
        return Ok(WriteOutcome {
            body: json!({
                "dryRun": true,
                "willChange": {
                    "tasks": preview.tasks,
                    "blocks": preview.blocks,
                    "sequences": preview.sequences,
                },
                "conflicts": preview.conflicts,
            }),
            tasks: preview.tasks,
            blocks: preview.blocks,
            sequences: preview.sequences,
            task_ids: Vec::new(),
            block_ids: Vec::new(),
            weeks: Vec::new(),
            dry_run: true,
        });
    }

    let mut api_err: Option<ApiError> = None;
    let res = record_batch(state, label, |conn| {
        match run_plan(conn, steps, expected_version, scope) {
            Ok(out) => Ok(out),
            Err(e) => {
                api_err = Some(e);
                Err("api plan failed".to_string())
            }
        }
    });
    match res {
        Ok(applied) => Ok(WriteOutcome {
            body: json!({
                "batchId": batch_id,
                "changed": {
                    "tasks": applied.tasks,
                    "blocks": applied.blocks,
                    "sequences": applied.sequences,
                },
                // round100.1（EX-9）：本批建的 id 直接回 —— 客户端不用再读一整周才拿得到
                "taskIds": &applied.task_ids,
                "blockIds": &applied.block_ids,
                "undo": { "steps": 1 },
            }),
            tasks: applied.tasks,
            blocks: applied.blocks,
            sequences: applied.sequences,
            task_ids: applied.task_ids,
            block_ids: applied.block_ids,
            weeks: applied.weeks,
            dry_run: false,
        }),
        Err(_) => Err(api_err.unwrap_or_else(|| ApiError::internal("write failed"))),
    }
}

fn run_plan(
    conn: &Connection,
    steps: &[Step],
    expected_version: Option<i64>,
    scope: &crate::api::scope::WriteScope,
) -> Result<plan::PlanApplied, ApiError> {
    let ctx = WriteCtx::load(conn, scope.clone())?;
    check_version(&ctx, expected_version)?;
    // 先整批预检（scope / 存在性 / 区间）—— `dryRun` 与真写走同一条校验，
    // 免得「干跑说能写、真写 403」；预检本身不写库。
    plan::validate(&ctx, steps)?;
    plan::apply(&ctx, steps)
}

/// 乐观锁：`expectedVersion` 与 `api_state_version` 不符 → 409（附当前版本）。
fn check_version(ctx: &WriteCtx, expected: Option<i64>) -> Result<(), ApiError> {
    let Some(expected) = expected else { return Ok(()) };
    let current = db::get_setting(ctx.conn, crate::commands::settings::KEY_API_STATE_VERSION)
        .map_err(|e| ops::failed("read state version", e))?
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(0);
    if current != expected {
        // 契约 `errors.VERSION_CONFLICT`：body 带 `currentVersion` 与 `changed`（本批 `changed` 留空数组 ——
        // 要算「哪些 id 变了」得全库 diff，收益不值；客户端重读那一周即可）
        return Err(ApiError {
            code: "VERSION_CONFLICT",
            http: 409,
            message: format!("expectedVersion {expected} != current {current}"),
            extra: Some(serde_json::json!({ "currentVersion": current, "changed": [] })),
        });
    }
    Ok(())
}

fn move_json(res: &db::MoveOutcome) -> Value {
    json!({
        "block": BlockDto::from(&res.block),
        "merged": res.merged,
        "mergeHint": res.merge_hint,
        "cascaded": res.cascaded,
        "historyMoved": res.history_moved,
    })
}

impl WriteOutcome {
    fn push_week(&mut self, at: i64) {
        let week = crate::sanity::week_start_of(crate::sanity::local_day_start(at));
        if !self.weeks.contains(&week) {
            self.weeks.push(week);
        }
    }
}

/// 写后副作用：主窗整周重拉 + 浮窗刷新 + 叫醒提醒线程（失败只记日志）。
pub fn after_write(app: &tauri::AppHandle, outcome: &WriteOutcome, batch_id: &str) {
    let payload = crate::api::push::DataChanged::api(
        Some(batch_id.to_string()),
        outcome.weeks.clone(),
        outcome.task_ids.clone(),
    );
    if let Err(e) = crate::api::push::emit_data_changed(app, &payload) {
        eprintln!("[api] 推送 data-changed 失败（忽略）：{e}");
    }
    crate::broadcast_block_updated(app);
    crate::notify::wake_notifier();
}

/// 解析 `/blocks/copy` 的请求体（camelCase；`CopySpec` 本身是前端 IPC 的 snake_case 形状）。
pub fn parse_copy_specs(body: &Value) -> Result<Vec<CopySpec>, ApiError> {
    let items = body
        .as_array()
        .ok_or_else(|| ApiError::invalid("body must be an array of block specs"))?;
    if items.is_empty() {
        return Err(ApiError::invalid("body must not be empty"));
    }
    if items.len() > 200 {
        return Err(ApiError::invalid("too many blocks (max 200)"));
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let obj = item
            .as_object()
            .ok_or_else(|| ApiError::invalid("each block spec must be an object"))?;
        let get_str = |key: &str| -> Result<String, ApiError> {
            obj.get(key)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| ApiError::invalid(format!("missing {key}")))
        };
        let get_i64 = |key: &str| -> Result<i64, ApiError> {
            obj.get(key)
                .and_then(Value::as_i64)
                .ok_or_else(|| ApiError::invalid(format!("missing {key}")))
        };
        for k in obj.keys() {
            if !matches!(k.as_str(), "taskId" | "startAt" | "endAt" | "layer" | "label" | "sanityExempt") {
                return Err(ApiError::invalid(format!("unknown field: {k}")));
            }
        }
        out.push(CopySpec {
            task_id: get_str("taskId")?,
            start_at: get_i64("startAt")?,
            end_at: get_i64("endAt")?,
            layer: obj
                .get("layer")
                .and_then(Value::as_str)
                .unwrap_or("suggested")
                .to_string(),
            label: obj.get("label").and_then(Value::as_str).map(str::to_string),
            sanity_exempt: obj.get("sanityExempt").and_then(Value::as_bool).unwrap_or(false),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::history::{undo_impl, History};
    use crate::db::ApiTokenScope;
    use serde_json::json;
    use std::sync::Mutex;

    fn state() -> AppState {
        AppState { db: Mutex::new(db::test_conn()), history: Mutex::new(History::default()) }
    }

    fn identity() -> ApiToken {
        ApiToken {
            id: "t1".into(),
            label: "学业OS".into(),
            token: "0123456789abcdef0123456789abcdef".into(), // privacy-scan:allow —— 测试用假 token
            created_at: 1_000,
            last_used_at: None,
            revoked_at: None,
            scope: ApiTokenScope {
                write_categories: vec!["学业 OS".into()],
                allow_new_category: false,
                allow_uncategorized: true,
            },
        }
    }

    fn run(state: &AppState, call: WriteCall) -> Result<WriteOutcome, ApiError> {
        execute(state, Some(&identity()), &call, "ba7e12")
    }

    fn seed_task(state: &AppState) -> String {
        let out = run(state, WriteCall::CreateTask { title: "线代".into(), category: Some("学业 OS".into()) })
            .expect("建任务");
        out.body["task"]["id"].as_str().unwrap().to_string()
    }

    fn seed_block(state: &AppState, task_id: &str, start: i64, end: i64) -> String {
        let out = run(
            state,
            WriteCall::CreateBlock { task_id: task_id.into(), start_at: start, end_at: end, layer: None },
        )
        .expect("建块");
        out.body["block"]["id"].as_str().unwrap().to_string()
    }

    /// round100：写范围按 token —— A 能写学业、B 不能；B 能写工作、A 不能；
    /// 新建 token 的默认范围（只勾未分类）能写未分类、不能写命名分类。
    #[test]
    fn test_write_scope_is_per_token() {
        let st = state();
        let a = ApiToken {
            scope: ApiTokenScope {
                write_categories: vec!["学业 OS".into()],
                allow_new_category: false,
                allow_uncategorized: false,
            },
            ..identity()
        };
        let b = ApiToken {
            scope: ApiTokenScope {
                write_categories: vec!["工作".into()],
                allow_new_category: false,
                allow_uncategorized: false,
            },
            id: "t2".into(),
            label: "茶话会".into(),
            ..identity()
        };
        let study = WriteCall::CreateTask { title: "线代".into(), category: Some("学业 OS".into()) };
        let work = WriteCall::CreateTask { title: "开会".into(), category: Some("工作".into()) };

        execute(&st, Some(&a), &study, "b1").expect("A 能写学业");
        let denied = execute(&st, Some(&b), &study, "b2").unwrap_err();
        assert_eq!(denied.http, 403, "B 不能写学业：{}", denied.message);
        assert!(denied.message.contains("学业 OS"), "403 要带分类名");

        execute(&st, Some(&b), &work, "b3").expect("B 能写工作");
        let denied = execute(&st, Some(&a), &work, "b4").unwrap_err();
        assert_eq!(denied.http, 403, "A 不能写工作");

        // 默认范围的新 token：未分类可写、命名分类不可写
        let fresh = {
            let conn = st.db.lock().unwrap();
            crate::api::tokens::create_default_in(&conn, 5_000).unwrap()
        };
        execute(
            &st,
            Some(&fresh),
            &WriteCall::CreateTask { title: "随手记".into(), category: None },
            "b5",
        )
        .expect("默认范围能写未分类");
        let denied = execute(&st, Some(&fresh), &study, "b6").unwrap_err();
        assert_eq!(denied.http, 403, "默认范围不能写命名分类");
    }

    // ---------------------------------------------------------------- EX-9（round100.1）

    /// `plan/apply` 回本批新建的 `taskIds` / `blockIds`，且与库里一致；`dryRun` 不谎报。
    #[test]
    fn test_plan_apply_returns_created_ids() {
        let st = state();
        let steps = plan::parse_steps(&json!([
            { "op": "createTask", "title": "线代", "category": "学业 OS" },
            { "op": "createBlock", "taskRef": "$0", "startAt": 1_000, "endAt": 2_800 },
        ]))
        .unwrap();
        let out = run(
            &st,
            WriteCall::ApplyPlan { dry_run: false, expected_version: None, steps: steps.clone() },
        )
        .unwrap();
        let task_id = out.body["taskIds"][0].as_str().expect("taskIds 要在响应里");
        let block_id = out.body["blockIds"][0].as_str().expect("blockIds 要在响应里");

        {
            let conn = st.db.lock().unwrap();
            let tasks = db::list_tasks(&conn).unwrap();
            assert_eq!(tasks.len(), 1);
            assert_eq!(tasks[0].id, task_id, "taskIds 与库一致");
            let blocks = db::list_blocks(&conn, 0, i64::MAX).unwrap();
            assert_eq!(blocks.len(), 1);
            assert_eq!(blocks[0].id, block_id, "blockIds 与库一致");
            assert_eq!(blocks[0].task_id, task_id);
        }

        // dryRun 什么都没建 → 不该带 id
        let dry = run(&st, WriteCall::ApplyPlan { dry_run: true, expected_version: None, steps }).unwrap();
        assert!(dry.body.get("taskIds").is_none(), "dryRun 不带 taskIds");
        assert!(dry.body.get("blockIds").is_none(), "dryRun 不带 blockIds");
    }

    /// 22 条单写：每条至少一次成功调用，响应形状按契约（键名 camelCase）。
    #[test]
    fn test_all_single_calls_return_contract_shapes() {
        let st = state();
        let task = seed_task(&st);
        assert_eq!(run(&st, WriteCall::RenameTask { id: task.clone(), title: "线代 3.2".into() })
            .unwrap()
            .body["task"]["title"], "线代 3.2");
        assert_eq!(
            run(&st, WriteCall::UpdateTask { id: task.clone(), title: None, category: None, estimated_minutes: Some(45) })
                .unwrap()
                .body["task"]["estimatedMinutes"],
            45
        );

        let b1 = seed_block(&st, &task, 1_000, 2_800);
        let b2 = seed_block(&st, &task, 4_000, 5_800);

        // createBlock 的 merged 字段
        let out = run(&st, WriteCall::CreateBlock {
            task_id: task.clone(),
            start_at: 7_000,
            end_at: 8_800,
            layer: Some("required".into()),
        })
        .unwrap();
        assert!(out.body.get("merged").is_some());
        assert_eq!(out.body["block"]["layer"], "required");
        let b3 = out.body["block"]["id"].as_str().unwrap().to_string();

        // copy
        let out = run(&st, WriteCall::CreateCopyBlocks {
            specs: vec![CopySpec {
                task_id: task.clone(),
                start_at: 10_000,
                end_at: 11_800,
                layer: "elastic".into(),
                label: None,
                sanity_exempt: false,
            }],
        })
        .unwrap();
        assert_eq!(out.body["created"], 1);
        assert_eq!(out.body["blocks"].as_array().unwrap().len(), 1);

        // updateBlock / moveBlocks / setLayer
        assert!(run(&st, WriteCall::UpdateBlock {
            id: b1.clone(),
            layer: None,
            start_at: Some(1_100),
            end_at: Some(2_900),
            label: None,
        })
        .unwrap()
        .body["block"]["startAt"]
            .is_number());
        assert_eq!(
            run(&st, WriteCall::MoveBlocks { moves: vec![(b2.clone(), 9_000)] }).unwrap().body["moved"],
            1
        );
        assert_eq!(
            run(&st, WriteCall::SetBlocksLayer { ids: vec![b1.clone(), b2.clone()], layer: "required".into() })
                .unwrap()
                .body["changed"],
            2
        );

        // mark
        assert_eq!(run(&st, WriteCall::MarkBlockDone { id: b1.clone() }).unwrap().body["block"]["status"], "done");
        assert_eq!(run(&st, WriteCall::MarkBlockMissed { id: b2.clone() }).unwrap().body["block"]["status"], "missed");
        assert_eq!(
            run(&st, WriteCall::MarkBlocks { ids: vec![b3.clone()], status: "done".into() }).unwrap().body["marked"],
            1
        );

        // postpone
        assert!(run(&st, WriteCall::PostponeBlock { id: b3.clone(), new_start_at: 20_000 }).unwrap().body["block"]["startAt"].is_number());

        // 序列
        let b4 = seed_block(&st, &task, 30_000, 31_800);
        let b5 = seed_block(&st, &task, 33_000, 34_800);
        let seq = run(&st, WriteCall::CreateSequence { name: "一环".into(), block_ids: vec![b4.clone(), b5.clone()] }).unwrap();
        let seq_id = seq.body["sequence"]["id"].as_str().unwrap().to_string();
        assert_eq!(seq.body["sequence"]["members"].as_array().unwrap().len(), 2);
        assert_eq!(
            run(&st, WriteCall::RemoveSequenceMember { sequence_id: seq_id.clone(), block_id: b4.clone() })
                .unwrap()
                .body["removed"],
            true
        );
        // 两块都不在任何序列里 → 新建序列必须带名字（db 层规则，422 见下一条断言）
        let err = run(&st, WriteCall::LinkAfter { after_block_id: b5.clone(), block_id: b4.clone(), name: None })
            .expect_err("缺名字");
        assert_eq!(err.http, 422);
        let out = run(&st, WriteCall::LinkAfter {
            after_block_id: b5.clone(),
            block_id: b4.clone(),
            name: Some("一环".into()),
        });
        assert!(out.is_ok(), "{out:?}");

        // 删
        assert_eq!(run(&st, WriteCall::DeleteBlocks { ids: vec![b4, b5] }).unwrap().body["deletedBlocks"], 2);
        assert_eq!(run(&st, WriteCall::DeleteBlock { id: b1 }).unwrap().body["deletedBlocks"], 1);
        assert!(run(&st, WriteCall::ArchiveTask { id: task.clone() }).unwrap().body.as_object().unwrap().is_empty());
        assert!(run(&st, WriteCall::ReorderTasks { ids: vec![task.clone()] }).unwrap().body["reordered"].is_number());
        assert!(run(&st, WriteCall::DeleteTask { id: task }).unwrap().body["deletedBlocks"].as_i64().unwrap() >= 1);

        // deleteSequence（前面的序列已只剩一块 → 仍可删）
        let st2 = state();
        let t2 = seed_task(&st2);
        let c1 = seed_block(&st2, &t2, 1_000, 2_800);
        let c2 = seed_block(&st2, &t2, 4_000, 5_800);
        let seq2 = run(&st2, WriteCall::CreateSequence { name: "二环".into(), block_ids: vec![c1, c2] }).unwrap();
        let seq2_id = seq2.body["sequence"]["id"].as_str().unwrap().to_string();
        assert_eq!(
            run(&st2, WriteCall::DeleteSequence { id: seq2_id }).unwrap().body["removedMembers"],
            2
        );
    }

    /// 单写 = 一步撤销（标签带 token 标签）。
    #[test]
    fn test_single_call_is_one_undo_step() {
        let st = state();
        let task = seed_task(&st);
        seed_block(&st, &task, 1_000, 2_800);
        let blocks = { db::count_blocks(&st.db.lock().unwrap()).unwrap() };
        assert_eq!(blocks, 1);

        let out = undo_impl(&st).expect("撤销");
        assert!(out.label.starts_with("外部：学业OS/"), "{}", out.label);
        assert_eq!(db::count_blocks(&st.db.lock().unwrap()).unwrap(), 0, "撤销回到建块前");
        undo_impl(&st).expect("再撤销");
        assert!(db::list_tasks(&st.db.lock().unwrap()).unwrap().is_empty());
    }

    /// 计划：dryRun 不写；真写返回 batchId + undo.steps=1；撤销整批回滚。
    #[test]
    fn test_plan_dry_run_apply_and_undo() {
        let st = state();
        let steps = plan::parse_steps(&json!([
            { "op": "createTask", "title": "线代", "category": "学业 OS" },
            { "op": "createBlock", "taskRef": "$0", "startAt": 1_000, "endAt": 2_800 },
        ]))
        .unwrap();

        let dry = run(&st, WriteCall::ApplyPlan { dry_run: true, expected_version: None, steps: steps.clone() }).unwrap();
        assert_eq!(dry.body["dryRun"], true);
        assert_eq!(dry.body["willChange"]["tasks"], 1);
        assert_eq!(dry.body["willChange"]["blocks"], 1);
        assert!(db::list_tasks(&st.db.lock().unwrap()).unwrap().is_empty(), "dryRun 不写");

        let applied = run(&st, WriteCall::ApplyPlan { dry_run: false, expected_version: None, steps }).unwrap();
        assert_eq!(applied.body["batchId"], "ba7e12");
        assert_eq!(applied.body["undo"]["steps"], 1);
        assert_eq!(db::count_blocks(&st.db.lock().unwrap()).unwrap(), 1);

        let out = undo_impl(&st).expect("撤销整批");
        assert_eq!(out.label, "外部：学业OS/ba7e12", "短 id = batch 前 6 位");
        assert!(db::list_tasks(&st.db.lock().unwrap()).unwrap().is_empty(), "整批回滚");
    }

    /// 坏的 expectedVersion → 409（dryRun 也判）。
    #[test]
    fn test_expected_version_conflict() {
        let st = state();
        let steps = plan::parse_steps(&json!([{ "op": "createTask", "title": "线代", "category": "学业 OS" }])).unwrap();
        let e = run(&st, WriteCall::ApplyPlan { dry_run: true, expected_version: Some(3), steps: steps.clone() }).unwrap_err();
        assert_eq!((e.code, e.http), ("VERSION_CONFLICT", 409));
        assert!(e.message.contains("current 0"), "{}", e.message);
        // 契约：409 的 body 带 `currentVersion` 与 `changed`（6b 复核 P1）
        let body: serde_json::Value = serde_json::from_str(&e.body()).unwrap();
        assert_eq!(body["error"]["currentVersion"], 0);
        assert_eq!(body["error"]["changed"], serde_json::json!([]));
    }

    /// 幂等：同 key 同体 → 回放首次响应，**不重复写**；版本只 +1 一次。
    #[test]
    fn test_idempotent_replay_does_not_write_twice() {
        let st = state();
        let call = WriteCall::CreateTask { title: "线代".into(), category: Some("学业 OS".into()) };
        let body = r#"{"title":"线代","category":"学业 OS"}"#.as_bytes();
        let first = execute_request(&st, Some(&identity()), "POST", "/v1/tasks", body, Some("w47-a"), &call, "b1", 1_000)
            .expect("第一次");
        let first_body = match &first {
            WriteReply::Fresh(o) => o.body.to_string(),
            WriteReply::Replayed { .. } => panic!("第一次不该是回放"),
        };
        assert_eq!(db::list_tasks(&st.db.lock().unwrap()).unwrap().len(), 1);
        assert_eq!(crate::api::idempotency::current_version(&st.db.lock().unwrap()).unwrap(), 1);

        let second = execute_request(&st, Some(&identity()), "POST", "/v1/tasks", body, Some("w47-a"), &call, "b1", 2_000)
            .expect("第二次");
        match second {
            WriteReply::Replayed { status, body } => {
                assert_eq!(status, 200);
                assert_eq!(body, first_body, "回放的是首次响应体");
            }
            WriteReply::Fresh(_) => panic!("同 key 重试必须回放"),
        }
        assert_eq!(db::list_tasks(&st.db.lock().unwrap()).unwrap().len(), 1, "没有重复建");
        assert_eq!(
            crate::api::idempotency::current_version(&st.db.lock().unwrap()).unwrap(),
            1,
            "回放不推进版本"
        );
    }

    /// 幂等：同 key 不同体 → 422；坏 key → 422。
    #[test]
    fn test_idempotent_key_conflict_and_bad_key() {
        let st = state();
        let a = WriteCall::CreateTask { title: "A".into(), category: Some("学业 OS".into()) };
        let b = WriteCall::CreateTask { title: "B".into(), category: Some("学业 OS".into()) };
        execute_request(&st, Some(&identity()), "POST", "/v1/tasks", br#"{"title":"A"}"#, Some("k1"), &a, "b1", 1_000)
            .expect("第一次");
        let e = execute_request(&st, Some(&identity()), "POST", "/v1/tasks", br#"{"title":"B"}"#, Some("k1"), &b, "b2", 1_100)
            .expect_err("不同体必须拒");
        assert_eq!(e.http, 422);
        assert!(e.message.contains("different request"), "{}", e.message);

        for bad in ["", "has space", "键"] {
            let e = execute_request(&st, Some(&identity()), "POST", "/v1/tasks", br#"{"title":"C"}"#, Some(bad), &b, "b3", 1_200)
                .expect_err("坏 key 必须拒");
            assert_eq!(e.http, 422, "{bad:?}");
        }
    }

    /// 幂等：409 是终态 → 同 key 重试回放 409（不重新执行、不动库 / 版本）。
    #[test]
    fn test_conflict_response_is_cached() {
        let st = state();
        let steps = plan::parse_steps(&json!([{ "op": "createTask", "title": "线代", "category": "学业 OS" }])).unwrap();
        let call = WriteCall::ApplyPlan { dry_run: false, expected_version: Some(7), steps };
        let body = br#"{"dryRun":false,"expectedVersion":7}"#;
        let e = execute_request(&st, Some(&identity()), "POST", "/v1/plan/apply", body, Some("k409"), &call, "b1", 1_000)
            .expect_err("版本不符");
        assert_eq!(e.http, 409);

        let replay = execute_request(&st, Some(&identity()), "POST", "/v1/plan/apply", body, Some("k409"), &call, "b1", 1_100)
            .expect("回放");
        match replay {
            WriteReply::Replayed { status, body } => {
                assert_eq!(status, 409);
                assert!(body.contains("VERSION_CONFLICT"));
            }
            WriteReply::Fresh(_) => panic!("409 也是终态，必须回放"),
        }
        assert!(db::list_tasks(&st.db.lock().unwrap()).unwrap().is_empty());
        assert_eq!(crate::api::idempotency::current_version(&st.db.lock().unwrap()).unwrap(), 0);
    }

    /// 乐观锁：真写成功 +1；dryRun 不 +1。
    #[test]
    fn test_state_version_advances_on_real_writes_only() {
        let st = state();
        let call = WriteCall::CreateTask { title: "线代".into(), category: Some("学业 OS".into()) };
        execute_request(&st, Some(&identity()), "POST", "/v1/tasks", r#"{"title":"线代"}"#.as_bytes(), None, &call, "b1", 1_000)
            .expect("写");
        assert_eq!(crate::api::idempotency::current_version(&st.db.lock().unwrap()).unwrap(), 1);

        let steps = plan::parse_steps(&json!([{ "op": "createTask", "title": "线代", "category": "学业 OS" }])).unwrap();
        let dry = WriteCall::ApplyPlan { dry_run: true, expected_version: None, steps };
        execute_request(&st, Some(&identity()), "POST", "/v1/plan/apply", br#"{"dryRun":true}"#, None, &dry, "b2", 1_100)
            .expect("dryRun");
        assert_eq!(
            crate::api::idempotency::current_version(&st.db.lock().unwrap()).unwrap(),
            1,
            "dryRun 不推进版本"
        );
    }

    /// 审计：一次真写会在 `events.payload` 留下 `api_source/api_token/batch_id/command/affected`，
    /// 且**用户文本（标题）绝不进 payload**。
    #[test]
    fn test_write_emits_audit_without_user_text() {
        let st = state();
        let task = seed_task(&st);
        let block = seed_block(&st, &task, 1_000, 2_800);

        let conn = st.db.lock().unwrap();
        let all = crate::api::audit::entries(&conn, Some("ba7e12"), None, None).unwrap();
        assert!(!all.is_empty(), "创建块必须留一条审计");
        let entry = &all[0];
        assert_eq!(entry["apiSource"], "学业OS");
        assert_eq!(entry["apiToken"], "t1");
        assert_eq!(entry["command"], "createBlock");
        assert!(entry["affected"].as_array().unwrap().iter().any(|v| v == &json!(block)));

        let raw: String = conn
            .query_row("SELECT payload FROM events WHERE block_id = ?1", [&block], |r| r.get(0))
            .unwrap_or_default();
        assert!(!raw.contains("线代"), "审计 payload 带上标题了：{raw}");
        assert!(raw.contains("api_source"));
    }

    /// 22 条单写里**有目标的那些**：目标不存在 → 404（不是静默成功、也不是 500）。
    ///
    /// 6b 复核 P1 的缺口：之前只有 6 条测了 404。这里逐条钉住（对照：合法目标会 200，见上一条大盘点）。
    #[test]
    fn test_all_single_calls_404_on_missing_targets() {
        let st = state();
        let calls = vec![
            WriteCall::UpdateTask { id: "nope".into(), title: Some("x".into()), category: None, estimated_minutes: None },
            WriteCall::RenameTask { id: "nope".into(), title: "x".into() },
            WriteCall::DeleteTask { id: "nope".into() },
            WriteCall::ArchiveTask { id: "nope".into() },
            WriteCall::ReorderTasks { ids: vec!["nope".into()] },
            WriteCall::CreateBlock { task_id: "nope".into(), start_at: 1_000, end_at: 2_800, layer: None },
            WriteCall::CreateCopyBlocks {
                specs: vec![CopySpec {
                    task_id: "nope".into(),
                    start_at: 1_000,
                    end_at: 2_800,
                    layer: "elastic".into(),
                    label: None,
                    sanity_exempt: false,
                }],
            },
            WriteCall::UpdateBlock { id: "nope".into(), layer: None, start_at: None, end_at: None, label: None },
            WriteCall::MoveBlocks { moves: vec![("nope".into(), 1_000)] },
            WriteCall::SetBlocksLayer { ids: vec!["nope".into()], layer: "required".into() },
            WriteCall::DeleteBlock { id: "nope".into() },
            WriteCall::DeleteBlocks { ids: vec!["nope".into()] },
            WriteCall::MarkBlockDone { id: "nope".into() },
            WriteCall::MarkBlockMissed { id: "nope".into() },
            WriteCall::MarkBlocks { ids: vec!["nope".into()], status: "done".into() },
            WriteCall::PostponeBlock { id: "nope".into(), new_start_at: 9_000 },
            WriteCall::CreateSequence { name: "一环".into(), block_ids: vec!["nope".into(), "nope2".into()] },
            WriteCall::LinkAfter { after_block_id: "nope".into(), block_id: "nope2".into(), name: None },
            WriteCall::RemoveSequenceMember { sequence_id: "nope".into(), block_id: "nope".into() },
            WriteCall::DeleteSequence { id: "nope".into() },
        ];
        for call in calls {
            let e = execute(&st, None, &call, "b404").expect_err(&format!("{call:?} 该 404"));
            assert_eq!(e.http, 404, "{call:?} 期望 404，实际 {} {}", e.http, e.message);
        }
        // 对照：什么都不该落库
        assert!(db::list_tasks(&st.db.lock().unwrap()).unwrap().is_empty());
        assert_eq!(db::count_blocks(&st.db.lock().unwrap()).unwrap(), 0);
    }

    // ---------------------------------------------------------------- EX-8（round100.1）

    /// 往库里插一条真 token 行（EX-8 授权要改的是**行**，不是请求里的快照）。
    fn seed_token(st: &AppState, id: &str, token: &str, cats: &[&str], allow_new: bool) -> ApiToken {
        let conn = st.db.lock().unwrap();
        db::insert_api_token(
            &conn,
            id,
            "学业OS",
            token,
            &ApiTokenScope {
                write_categories: cats.iter().map(|c| c.to_string()).collect(),
                allow_new_category: allow_new,
                allow_uncategorized: false,
            },
            1_000,
        )
        .unwrap()
    }

    fn token_categories(st: &AppState, id: &str) -> Vec<String> {
        let conn = st.db.lock().unwrap();
        db::load_api_token(&conn, id).unwrap().expect("token 行还在").scope.write_categories
    }

    /// EX-8=A：开了「允许新建分类」→ 建成功的新分类**自动加入这条 token**。
    /// 下一次请求（每请求现查表）就能写它；别的 token 不受影响。
    #[test]
    fn test_new_category_granted_to_same_token() {
        let st = state();
        let tok = seed_token(&st, "t9", &"9".repeat(32), &["学业 OS"], true);

        let out = execute(
            &st,
            Some(&tok),
            &WriteCall::CreateTask { title: "重构".into(), category: Some("项目".into()) },
            "b1",
        )
        .expect("allow_new_category 应放行新分类");
        let task_id = out.body["task"]["id"].as_str().unwrap().to_string();

        assert_eq!(
            token_categories(&st, "t9"),
            vec!["学业 OS".to_string(), "项目".to_string()],
            "建成功的新分类要落到 token 行"
        );

        // 范围是按 token 的：另一条同样开开关的 token 不该被顺手放宽
        seed_token(&st, "t10", &"a".repeat(32), &["学业 OS"], true);
        assert_eq!(token_categories(&st, "t10"), vec!["学业 OS".to_string()], "别动别的 token");

        // 下一次请求：把这批后的 token 行当身份（网关每请求现查表）→ 建块 / 改块都 200
        let row = {
            let conn = st.db.lock().unwrap();
            db::load_api_token(&conn, "t9").unwrap().expect("token 还在")
        };
        let block = execute(
            &st,
            Some(&row),
            &WriteCall::CreateBlock { task_id, start_at: 1_000, end_at: 2_800, layer: None },
            "b2",
        )
        .expect("新分类已授权，建块不再 403");
        let block_id = block.body["block"]["id"].as_str().unwrap().to_string();
        execute(
            &st,
            Some(&row),
            &WriteCall::UpdateBlock { id: block_id, layer: None, start_at: Some(4_000), end_at: None, label: None },
            "b3",
        )
        .expect("updateBlock 200");
    }

    /// EX-8 反向：没开开关 → 新分类仍 403，且**不**改 token 行（不能先斩后奏）。
    #[test]
    fn test_new_category_denied_without_switch() {
        let st = state();
        let tok = seed_token(&st, "t11", &"b".repeat(32), &["学业 OS"], false);
        let e = execute(
            &st,
            Some(&tok),
            &WriteCall::CreateTask { title: "重构".into(), category: Some("项目".into()) },
            "b1",
        )
        .unwrap_err();
        assert_eq!(e.http, 403);
        assert_eq!(token_categories(&st, "t11"), vec!["学业 OS".to_string()], "越权失败不加范围");
    }

    /// EX-8 边界：dryRun / 失败 / 幂等回放都不授权（只有真写成功才补）。
    #[test]
    fn test_grant_is_skipped_on_dry_run_and_replay() {
        let st = state();
        let tok = seed_token(&st, "t12", &"c".repeat(32), &["学业 OS"], true);
        let steps = plan::parse_steps(&json!([
            { "op": "createTask", "title": "重构", "category": "项目" },
        ]))
        .unwrap();

        let dry = execute(
            &st,
            Some(&tok),
            &WriteCall::ApplyPlan { dry_run: true, expected_version: None, steps: steps.clone() },
            "b1",
        )
        .expect("干跑通过");
        assert_eq!(dry.body["dryRun"], true);
        assert_eq!(token_categories(&st, "t12"), vec!["学业 OS".to_string()], "dryRun 不授权");

        let body = r#"{"dryRun":false,"steps":[{"op":"createTask","title":"重构","category":"项目"}]}"#;
        let call = WriteCall::ApplyPlan { dry_run: false, expected_version: None, steps };
        execute_request(&st, Some(&tok), "POST", "/v1/plan/apply", body.as_bytes(), Some("k-grant"), &call, "b2", 1_000)
            .expect("真写");
        assert_eq!(
            token_categories(&st, "t12"),
            vec!["学业 OS".to_string(), "项目".to_string()],
            "真写成功 → 授权"
        );

        // 用户手回勾取消「项目」，再用**同一个**幂等键重试 → 回放不改范围
        {
            let conn = st.db.lock().unwrap();
            db::update_api_token_scope(
                &conn,
                "t12",
                &ApiTokenScope {
                    write_categories: vec!["学业 OS".into()],
                    allow_new_category: true,
                    allow_uncategorized: false,
                },
            )
            .unwrap();
        }
        let replay = execute_request(
            &st,
            Some(&tok),
            "POST",
            "/v1/plan/apply",
            body.as_bytes(),
            Some("k-grant"),
            &call,
            "b2",
            2_000,
        )
        .expect("回放");
        assert!(matches!(replay, WriteReply::Replayed { .. }), "同 key 同体应回放");
        assert_eq!(token_categories(&st, "t12"), vec!["学业 OS".to_string()], "回放不授权");
    }
}
