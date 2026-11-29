//! round99（外部协同 v2）：**写操作的原语层** —— 22 条单写端点与 12 个 plan op 共用这一份。
//!
//! 为什么单独一层：网关写必须落在 `db::*` 上（不能在 `record` 闭包里再调 `record` —— 会死锁），
//! 但也不该让「单写端点」和「plan 步骤」各写一遍校验 / scope / 错误映射。这个文件就是那份唯一实现：
//! - 每个函数 = 一次 `db::*` 调用 + scope 判定 + 404 判定 + 错误映射；
//! - **不调 `record` / 不推送**：撤销与副作用由调用方（`write.rs` / `plan.rs` 外层）负责；
//! - `dryRun` 用 `plan.rs` 的校验路径，不经过这里的写函数。

use std::collections::HashSet;

use rusqlite::Connection;

use crate::api::router::ApiError;
use crate::api::scope::{self, WriteScope};
use crate::commands::blocks::CopySpec;
use crate::db;

/// 一次请求的写上下文：连接 + 当前写范围 + 库里现有分类（三者都只读）。
pub struct WriteCtx<'a> {
    pub conn: &'a Connection,
    pub scope: WriteScope,
    pub known: HashSet<String>,
}

impl<'a> WriteCtx<'a> {
    /// 现查现有分类 + 用调用方给的范围（每个请求一次；批量里复用同一个 ctx）。
    ///
    /// round100：范围来自**这条 token 的行**（`WriteScope::from_token`），不再读全局设置。
    pub fn load(conn: &'a Connection, scope: WriteScope) -> Result<Self, ApiError> {
        let known = scope::existing_categories(conn).map_err(|e| failed("read categories", e))?;
        Ok(Self { conn, scope, known })
    }

    /// 逐个分类判权；任何一个越权 → 403（message 写明是哪个分类）。
    pub fn require_all<'b>(&self, cats: impl IntoIterator<Item = Option<&'b str>>) -> Result<(), ApiError> {
        for c in cats {
            if let Err(name) = self.scope.check(c, &self.known) {
                return Err(if name == "uncategorized" {
                    ApiError::forbidden("uncategorized tasks are not in the write scope")
                } else {
                    ApiError::forbidden(format!("category is not in the write scope: {name}"))
                });
            }
        }
        Ok(())
    }

    /// 任务存在性（404）+ 分类（给判权用）。
    pub fn task(&self, id: &str) -> Result<db::Task, ApiError> {
        db::load_task(self.conn, id)
            .map_err(|e| failed("load task", e))?
            .ok_or_else(|| ApiError::not_found(format!("task not found: {id}")))
    }

    /// 块存在性（404）+ 它所属任务的分类。
    pub fn block(&self, id: &str) -> Result<(db::Block, Option<String>), ApiError> {
        let block = db::load_block(self.conn, id)
            .map_err(|e| failed("load block", e))?
            .ok_or_else(|| ApiError::not_found(format!("block not found: {id}")))?;
        let cat = scope::category_of_task(self.conn, &block.task_id)
            .map_err(|e| failed("read block category", e))?
            .ok_or_else(|| ApiError::not_found(format!("task not found: {}", block.task_id)))?;
        Ok((block, cat))
    }

    /// 序列里全部块的分类（删除序列 / 改序列时用）。
    pub fn sequence_categories(&self, sequence_id: &str) -> Result<Vec<Option<String>>, ApiError> {
        scope::categories_of_sequence(self.conn, sequence_id)
            .map_err(|e| failed("read sequence categories", e))
    }
}

/// 内部错误 → 500（细节进日志 + correlation id）。
pub fn failed(what: &str, e: String) -> ApiError {
    eprintln!("[api] {what} failed: {e}");
    ApiError::internal("write failed")
}

/// 参数 / 业务校验失败 → 422（message 透出 db 层的人话）。
fn invalid(e: String) -> ApiError {
    ApiError::invalid(e)
}

// ---------------------------------------------------------------- 任务

pub fn create_task(ctx: &WriteCtx, title: &str, category: Option<&str>) -> Result<db::Task, ApiError> {
    ctx.require_all([category])?;
    db::create_task(ctx.conn, title, category).map_err(invalid)
}

/// 建任务 + 可选估值（EX-9：学业OS 一批一步，不用再发第二次 `updateTask`）。
///
/// 估值走 `db::update_task` 的既有口径：`0` / 负数 = 清空（新建任务上就是「没设」）。
/// 同一批里的写不另发事件（audit 只覆盖块事件，EX-10 口径）。
pub fn create_task_with_estimate(
    ctx: &WriteCtx,
    title: &str,
    category: Option<&str>,
    estimated_minutes: Option<i64>,
) -> Result<db::Task, ApiError> {
    let task = create_task(ctx, title, category)?;
    match estimated_minutes {
        None => Ok(task),
        Some(minutes) => {
            db::update_task(ctx.conn, &task.id, None, None, Some(minutes), None).map_err(invalid)
        }
    }
}

/// 改任务：分类改动要**旧 + 新**都授权（否则等于越权搬走一条任务）。
pub fn update_task(
    ctx: &WriteCtx,
    id: &str,
    title: Option<&str>,
    category: Option<Option<&str>>,
    estimated_minutes: Option<i64>,
) -> Result<db::Task, ApiError> {
    let before = ctx.task(id)?;
    ctx.require_all([before.category.as_deref()])?;
    if let Some(next) = category {
        ctx.require_all([next])?;
    }
    // db 层的口径：`Some("")` = 清成未分类，`None` = 不动
    let category = category.map(|c| c.map(str::to_string).unwrap_or_default());
    db::update_task(ctx.conn, id, title.map(str::to_string), category, estimated_minutes, None)
        .map_err(invalid)
}

pub fn rename_task(ctx: &WriteCtx, id: &str, title: &str) -> Result<db::Task, ApiError> {
    let before = ctx.task(id)?;
    ctx.require_all([before.category.as_deref()])?;
    db::rename_task(ctx.conn, id, title).map_err(invalid)
}

/// 重排：涉及的任务都要授权（跨分类重排等于同时动多个分类）。
pub fn reorder_tasks(ctx: &WriteCtx, ids: &[String]) -> Result<usize, ApiError> {
    let mut cats: Vec<Option<String>> = Vec::with_capacity(ids.len());
    for id in ids {
        cats.push(ctx.task(id)?.category);
    }
    ctx.require_all(cats.iter().map(|c| c.as_deref()))?;
    db::reorder_tasks(ctx.conn, ids).map_err(invalid)
}

/// 删任务：不存在 → 404（db 层是幂等 0，这里按契约要求给 404）。
pub fn delete_task(ctx: &WriteCtx, id: &str) -> Result<i64, ApiError> {
    let before = ctx.task(id)?;
    ctx.require_all([before.category.as_deref()])?;
    db::delete_task(ctx.conn, id).map_err(invalid)
}

pub fn archive_task(ctx: &WriteCtx, id: &str) -> Result<(), ApiError> {
    let before = ctx.task(id)?;
    ctx.require_all([before.category.as_deref()])?;
    db::archive_task(ctx.conn, id).map_err(invalid)
}

// ---------------------------------------------------------------- 块

/// 建块（普通 / 可带层）。时间区间与融合规则全由 `db::create_block*` 负责。
pub fn create_block(
    ctx: &WriteCtx,
    task_id: &str,
    start_at: i64,
    end_at: i64,
    layer: Option<&str>,
) -> Result<db::CreateOutcome, ApiError> {
    let task = ctx.task(task_id)?;
    ctx.require_all([task.category.as_deref()])?;
    // 融合判定与命令层同一口径：块数「该涨没涨」= 这次把一块并掉了
    let before = db::count_blocks(ctx.conn).map_err(|e| failed("count blocks", e))?;
    let block = match layer {
        Some(l) => db::create_block_with_layer(ctx.conn, task_id, start_at, end_at, l, true),
        None => db::create_block(ctx.conn, task_id, start_at, end_at),
    }
    .map_err(invalid)?;
    let after = db::count_blocks(ctx.conn).map_err(|e| failed("count blocks", e))?;
    Ok(db::CreateOutcome { block, merged: after <= before })
}

/// 建块 + 可选块名（EX-9）。
///
/// label 只走 `db::update_block` 的 label-only 分支：**不碰**时间 / 层 / 融合 / 级联，
/// 也不产生事件（audit 只覆盖块事件，EX-10 口径）。空串 / 全空白 = 按不传处理。
/// 融合时 `create_block` 回的是**存活的那块** —— 名字写在它上面（与界面手感一致）。
pub fn create_block_with_label(
    ctx: &WriteCtx,
    task_id: &str,
    start_at: i64,
    end_at: i64,
    layer: Option<&str>,
    label: Option<&str>,
) -> Result<db::CreateOutcome, ApiError> {
    let res = create_block(ctx, task_id, start_at, end_at, layer)?;
    let Some(label) = label.filter(|l| !l.trim().is_empty()) else { return Ok(res) };
    let updated =
        db::update_block(ctx.conn, &res.block.id, None, None, None, Some(label)).map_err(invalid)?;
    Ok(db::CreateOutcome { block: updated.block, merged: res.merged })
}

/// 复制手势（`/blocks/copy`）：逐条判定（同一批里可能有不同分类）。
/// 返回每条落地结果（`CopyResult`：存活的块 + 是否就地融合）。
pub fn create_copy_blocks(ctx: &WriteCtx, specs: &[CopySpec]) -> Result<Vec<db::CopyResult>, ApiError> {
    let mut cats: Vec<Option<String>> = Vec::with_capacity(specs.len());
    for spec in specs {
        cats.push(ctx.task(&spec.task_id)?.category);
    }
    ctx.require_all(cats.iter().map(|c| c.as_deref()))?;

    let tx = ctx.conn.unchecked_transaction().map_err(|e| failed("begin copy", e.to_string()))?;
    let mut out = Vec::with_capacity(specs.len());
    for spec in specs {
        let res = db::create_copy_block(
            &tx,
            &spec.task_id,
            spec.start_at,
            spec.end_at,
            &spec.layer,
            spec.label.as_deref(),
            spec.sanity_exempt,
        )
        .map_err(invalid)?;
        out.push(res);
    }
    tx.commit().map_err(|e| failed("commit copy", e.to_string()))?;
    Ok(out)
}

/// 改块（层 / 时间 / 名字）：块 → 分类判权。
pub fn update_block(
    ctx: &WriteCtx,
    id: &str,
    layer: Option<&str>,
    start_at: Option<i64>,
    end_at: Option<i64>,
    label: Option<&str>,
) -> Result<db::MoveOutcome, ApiError> {
    let (_, cat) = ctx.block(id)?;
    ctx.require_all([cat.as_deref()])?;
    db::update_block(ctx.conn, id, layer, start_at, end_at, label).map_err(invalid)
}

/// 平移（单条 / 批量）：每个块逐个判权；已标记块不能挪（db 层挡）。
pub fn move_blocks(ctx: &WriteCtx, moves: &[(String, i64)]) -> Result<db::BatchOutcome, ApiError> {
    let mut cats: Vec<Option<String>> = Vec::with_capacity(moves.len());
    for (id, _) in moves {
        cats.push(ctx.block(id)?.1);
    }
    ctx.require_all(cats.iter().map(|c| c.as_deref()))?;
    db::move_blocks(ctx.conn, moves).map_err(invalid)
}

pub fn set_layer(ctx: &WriteCtx, ids: &[String], layer: &str) -> Result<db::BatchOutcome, ApiError> {
    let mut cats: Vec<Option<String>> = Vec::with_capacity(ids.len());
    for id in ids {
        cats.push(ctx.block(id)?.1);
    }
    ctx.require_all(cats.iter().map(|c| c.as_deref()))?;
    db::set_blocks_layer(ctx.conn, ids, layer).map_err(invalid)
}

/// 删块：不存在 → 404（db 层幂等 0）。
pub fn delete_block(ctx: &WriteCtx, id: &str) -> Result<usize, ApiError> {
    let (_, cat) = ctx.block(id)?;
    ctx.require_all([cat.as_deref()])?;
    db::delete_block(ctx.conn, id).map_err(invalid)
}

pub fn delete_blocks(ctx: &WriteCtx, ids: &[String]) -> Result<usize, ApiError> {
    if ids.is_empty() {
        return Err(ApiError::invalid("ids must not be empty"));
    }
    let mut cats: Vec<Option<String>> = Vec::with_capacity(ids.len());
    for id in ids {
        cats.push(ctx.block(id)?.1);
    }
    ctx.require_all(cats.iter().map(|c| c.as_deref()))?;
    db::delete_blocks(ctx.conn, ids).map_err(invalid)
}

/// 标记（done / missed）：批量走 `db::mark_blocks`（一步撤销 + 一条事件）。
pub fn mark_blocks(ctx: &WriteCtx, ids: &[String], status: &str) -> Result<usize, ApiError> {
    if !matches!(status, "done" | "missed") {
        return Err(ApiError::invalid("status must be done or missed"));
    }
    if ids.is_empty() {
        return Err(ApiError::invalid("ids must not be empty"));
    }
    let mut cats: Vec<Option<String>> = Vec::with_capacity(ids.len());
    for id in ids {
        cats.push(ctx.block(id)?.1);
    }
    ctx.require_all(cats.iter().map(|c| c.as_deref()))?;
    db::mark_blocks(ctx.conn, ids, status).map_err(invalid)
}

pub fn mark_one(ctx: &WriteCtx, id: &str, status: &str) -> Result<db::Block, ApiError> {
    let (_, cat) = ctx.block(id)?;
    ctx.require_all([cat.as_deref()])?;
    match status {
        "done" => db::mark_block_done(ctx.conn, id).map_err(invalid),
        "missed" => db::mark_block_missed(ctx.conn, id).map_err(invalid),
        _ => Err(ApiError::invalid("status must be done or missed")),
    }
}

pub fn postpone(ctx: &WriteCtx, id: &str, new_start_at: i64) -> Result<db::MoveOutcome, ApiError> {
    let (_, cat) = ctx.block(id)?;
    ctx.require_all([cat.as_deref()])?;
    db::postpone_block(ctx.conn, id, new_start_at).map_err(invalid)
}

// ---------------------------------------------------------------- 序列

pub fn create_sequence(
    ctx: &WriteCtx,
    name: &str,
    block_ids: &[String],
) -> Result<db::Sequence, ApiError> {
    let mut cats: Vec<Option<String>> = Vec::with_capacity(block_ids.len());
    for id in block_ids {
        cats.push(ctx.block(id)?.1);
    }
    ctx.require_all(cats.iter().map(|c| c.as_deref()))?;
    db::create_sequence(ctx.conn, name, block_ids).map_err(invalid)
}

pub fn link_after(
    ctx: &WriteCtx,
    after_block_id: &str,
    block_id: &str,
    name: Option<&str>,
) -> Result<db::MoveOutcome, ApiError> {
    let (_, a) = ctx.block(after_block_id)?;
    let (_, b) = ctx.block(block_id)?;
    ctx.require_all([a.as_deref(), b.as_deref()])?;
    db::link_after(ctx.conn, after_block_id, block_id, name).map_err(invalid)
}

pub fn remove_sequence_member(
    ctx: &WriteCtx,
    sequence_id: &str,
    block_id: &str,
) -> Result<bool, ApiError> {
    let (_, cat) = ctx.block(block_id)?;
    ctx.require_all([cat.as_deref()])?;
    // 序列不存在 → 404（db 层对「不是成员」只给人话错误，那是 422）
    if db::get_sequence(ctx.conn, sequence_id)
        .map_err(|e| failed("load sequence", e))?
        .is_none()
    {
        return Err(ApiError::not_found(format!("sequence not found: {sequence_id}")));
    }
    db::remove_member(ctx.conn, sequence_id, block_id).map_err(invalid)
}

/// 删序列（只解链，不删块）：涉及的全部成员分类都要授权。
///
/// 返回**被解链的成员数**（契约 `removedMembers`），不是 `db::delete_sequence` 的「删了几行」——
/// 序列只有一行，行数没有信息量（round99 实现时与契约对齐）。
pub fn delete_sequence(ctx: &WriteCtx, id: &str) -> Result<usize, ApiError> {
    let cats = ctx.sequence_categories(id)?;
    let Some(seq) = db::get_sequence(ctx.conn, id).map_err(|e| failed("load sequence", e))? else {
        return Err(ApiError::not_found(format!("sequence not found: {id}")));
    };
    let members = seq.members.len();
    ctx.require_all(cats.iter().map(|c| c.as_deref()))?;
    let rows = db::delete_sequence(ctx.conn, id).map_err(invalid)?;
    Ok(if rows == 0 { 0 } else { members })
}

#[cfg(test)]
mod tests {
    use super::*;
    /// 默认测试范围：只允许写「学业 OS」（未分类 / 新建分类关）。
    fn ctx(conn: &Connection) -> WriteCtx<'_> {
        WriteCtx::load(
            conn,
            WriteScope::from_parts(vec!["学业 OS".to_string()], false, false),
        )
        .unwrap()
    }

    fn conn() -> Connection {
        db::test_conn()
    }

    fn task(conn: &Connection, title: &str, cat: Option<&str>) -> db::Task {
        db::create_task(conn, title, cat).unwrap()
    }

    /// 判权：白名单内的分类可写；未分类 / 别的分类 403（含 message 里的分类名）。
    #[test]
    fn test_scope_enforced_on_task_and_block_ops() {
        let conn = conn();
        let ok = task(&conn, "线代", Some("学业 OS"));
        let other = task(&conn, "开会", Some("工作"));
        let uncat = task(&conn, "杂事", None);
        let ctx = ctx(&conn);

        assert!(create_task(&ctx, "新任务", Some("学业 OS")).is_ok());
        let e = create_task(&ctx, "越权", Some("工作")).expect_err("不在白名单");
        assert_eq!(e.http, 403);
        assert!(e.message.contains("工作"), "{}", e.message);

        let e = create_task(&ctx, "未分类", None).expect_err("未分类开关没开");
        assert_eq!(e.http, 403);

        assert!(create_block(&ctx, &ok.id, 1_000, 2_800, None).is_ok());
        let e = create_block(&ctx, &other.id, 1_000, 2_800, None).expect_err("越权任务");
        assert_eq!(e.http, 403);
        let e = create_block(&ctx, &uncat.id, 1_000, 2_800, None).expect_err("未分类任务");
        assert_eq!(e.http, 403);
        let e = create_block(&ctx, "不存在的任务", 1_000, 2_800, None).expect_err("404");
        assert_eq!(e.http, 404);
    }

    /// 改任务分类要**旧 + 新**都授权。
    #[test]
    fn test_update_task_needs_both_sides() {
        let conn = conn();
        let t = task(&conn, "线代", Some("学业 OS"));
        let ctx = ctx(&conn);

        assert!(update_task(&ctx, &t.id, Some("线代 3.2"), None, None).is_ok());
        // 搬到没授权的分类 → 403
        let e = update_task(&ctx, &t.id, None, Some(Some("工作")), None).expect_err("目标分类越权");
        assert_eq!(e.http, 403);
        // 搬到未分类 → 403（开关没开）
        let e = update_task(&ctx, &t.id, None, Some(None), None).expect_err("未分类越权");
        assert_eq!(e.http, 403);
        // 不动分类 → 只判旧的
        assert!(update_task(&ctx, &t.id, Some("改名"), None, Some(45)).is_ok());
    }

    /// 批量里任一条越权 → 整条命令 403（一个都不写）。
    #[test]
    fn test_bulk_denied_if_any_target_is_out_of_scope() {
        let conn = conn();
        let ok = task(&conn, "线代", Some("学业 OS"));
        let other = task(&conn, "开会", Some("工作"));
        let b_ok = db::create_block(&conn, &ok.id, 1_000, 2_800).unwrap();
        let b_other = db::create_block(&conn, &other.id, 4_000, 5_800).unwrap();
        let ctx = ctx(&conn);

        let before_layer = db::load_block(&conn, &b_ok.id).unwrap().unwrap().layer;
        let e = set_layer(&ctx, &[b_ok.id.clone(), b_other.id.clone()], "required").expect_err("混入越权");
        assert_eq!(e.http, 403);
        assert_eq!(
            db::load_block(&conn, &b_ok.id).unwrap().unwrap().layer,
            before_layer,
            "整条命令被拒后，合法的那一条也**不该**被改"
        );

        let one = vec![b_ok.id.clone()];
        assert!(set_layer(&ctx, &one, "required").is_ok());
        let moved = move_blocks(&ctx, &[(b_ok.id.clone(), 9_000)]).expect("单条平移");
        assert_eq!(moved.changed, 1);
    }

    /// 删 / 标记 / 推迟：不存在 → 404；越权 → 403；正常路径改到库。
    #[test]
    fn test_mutation_ops() {
        let conn = conn();
        let ok = task(&conn, "线代", Some("学业 OS"));
        let other = task(&conn, "开会", Some("工作"));
        let b = db::create_block(&conn, &ok.id, 1_000, 2_800).unwrap();
        let b2 = db::create_block(&conn, &ok.id, 4_000, 5_800).unwrap();
        let b_other = db::create_block(&conn, &other.id, 7_000, 8_800).unwrap();
        let ctx = ctx(&conn);

        // 先推迟（块还是 planned —— 移动而不是「另起一块」），再标记
        assert!(postpone(&ctx, &b2.id, 10_000).is_ok());
        assert_eq!(postpone(&ctx, "nope", 1).unwrap_err().http, 404);
        assert_eq!(postpone(&ctx, &b_other.id, 10_000).unwrap_err().http, 403);

        assert!(mark_one(&ctx, &b.id, "done").is_ok());
        assert!(mark_blocks(&ctx, &[b.id.clone(), b2.id.clone()], "missed").is_ok());
        assert_eq!(mark_blocks(&ctx, &[], "done").unwrap_err().http, 422);
        let one = vec![b.id.clone()];
        assert_eq!(mark_blocks(&ctx, &one, "skip").unwrap_err().http, 422);
        assert_eq!(mark_one(&ctx, "nope", "done").unwrap_err().http, 404);
        assert_eq!(mark_one(&ctx, &b_other.id, "done").unwrap_err().http, 403);

        assert_eq!(delete_block(&ctx, "nope").unwrap_err().http, 404);
        assert_eq!(delete_block(&ctx, &b_other.id).unwrap_err().http, 403);
        assert_eq!(delete_blocks(&ctx, &[b.id.clone(), b2.id.clone()]).unwrap(), 2);
        assert_eq!(delete_blocks(&ctx, &[]).unwrap_err().http, 422);
    }

    /// 序列：建 / 接 / 摘 / 删都要判成员分类；删序列按**全部成员**判。
    #[test]
    fn test_sequence_ops() {
        let conn = conn();
        let a = task(&conn, "线代", Some("学业 OS"));
        let b = task(&conn, "开会", Some("工作"));
        let ba = db::create_block(&conn, &a.id, 1_000, 2_800).unwrap();
        let bb = db::create_block(&conn, &a.id, 4_000, 5_800).unwrap();
        let bx = db::create_block(&conn, &b.id, 7_000, 8_800).unwrap();
        let ctx = ctx(&conn);

        assert_eq!(
            create_sequence(&ctx, "混分类", &[ba.id.clone(), bx.id.clone()]).unwrap_err().http,
            403
        );
        let seq = create_sequence(&ctx, "一环", &[ba.id.clone(), bb.id.clone()]).expect("合法序列");
        assert_eq!(seq.members.len(), 2);

        // linkAfter：两块都在白名单内 → 允许
        let bc = db::create_block(&conn, &a.id, 10_000, 11_800).unwrap();
        assert!(link_after(&ctx, &bb.id, &bc.id, None).is_ok());
        assert_eq!(link_after(&ctx, &bb.id, &bx.id, None).unwrap_err().http, 403);

        assert!(remove_sequence_member(&ctx, &seq.id, &ba.id).is_ok());
        assert_eq!(remove_sequence_member(&ctx, "nope", &bb.id).unwrap_err().http, 404);

        // 删序列：纯白名单成员 → 成功（新造两块，免得撞上已有序列的成员约束）
        let bd = db::create_block(&conn, &a.id, 13_000, 14_800).unwrap();
        let be = db::create_block(&conn, &a.id, 16_000, 17_800).unwrap();
        let seq2 = db::create_sequence(&conn, "二环", &[bd.id.clone(), be.id.clone()]).unwrap();
        assert!(delete_sequence(&ctx, &seq2.id).is_ok());

        // 混入越权成员的序列：用两块**没进过别的序列**的块（an 在白名单里、bx2 不在）
        let an = db::create_block(&conn, &a.id, 20_000, 21_800).unwrap();
        let bx2 = db::create_block(&conn, &b.id, 24_000, 25_800).unwrap();
        let seq3 = db::create_sequence(&conn, "三环", &[an.id.clone(), bx2.id.clone()]).unwrap();
        assert_eq!(delete_sequence(&ctx, &seq3.id).unwrap_err().http, 403);
    }

    /// 复制：一批里混入越权任务 → 403 且**一条都不写**（先查后写）。
    #[test]
    fn test_copy_blocks_all_or_nothing() {
        let conn = conn();
        let ok = task(&conn, "线代", Some("学业 OS"));
        let other = task(&conn, "开会", Some("工作"));
        let ctx = ctx(&conn);
        let before = db::count_blocks(&conn).unwrap();

        let specs = vec![
            CopySpec {
                task_id: ok.id.clone(),
                start_at: 1_000,
                end_at: 2_800,
                layer: "suggested".into(),
                label: None,
                sanity_exempt: false,
            },
            CopySpec {
                task_id: other.id.clone(),
                start_at: 4_000,
                end_at: 5_800,
                layer: "suggested".into(),
                label: None,
                sanity_exempt: false,
            },
        ];
        assert_eq!(create_copy_blocks(&ctx, &specs).err().expect("越权批次该被拒").http, 403);
        assert_eq!(db::count_blocks(&conn).unwrap(), before, "越权批次不许落库");

        let ok_specs = vec![specs[0].clone()];
        assert_eq!(create_copy_blocks(&ctx, &ok_specs).unwrap().len(), 1);
        assert_eq!(db::count_blocks(&conn).unwrap(), before + 1);
    }
}
