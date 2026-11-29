//! round99（外部协同 v2）：**`POST /v1/plan/apply` 的计划执行器**。
//!
//! 两段式（契约 `planStep` / 设计 §2.6）：
//! - `validate`（`dryRun:true`）：只做解析 / 引用 / 存在性 / scope / 时间区间 / 重叠预检，**不写库、不压栈**；
//! - `apply`（`dryRun:false`）：逐条执行（复用 `ops.rs` 的原语），返回 changed 计数与受影响 id；
//!   整批要么全成、要么由调用方（`record_batch`）整批回滚。
//!
//! 引用：`taskRef: "$n"` 指向**同批第 n 步**新建的任务（只允许**后向**引用，`n < 当前步`）。
//! 步骤上限 = 契约 `limits.maxPlanSteps`（200）；解析一律**严格**（未知 op / 未知字段 / 类型不对都 422）。

use std::collections::{HashMap, HashSet};

use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::api::ops::{self, WriteCtx};
use crate::api::router::ApiError;
use crate::db;

/// 契约 `limits.maxPlanSteps`
pub const MAX_STEPS: usize = 200;
/// `createTask.estimatedMinutes` 的上限（与 `db::update_task` 的 24h 同一口径）
pub const MAX_ESTIMATE_MINUTES: i64 = 1440;
/// `createBlock.label` 的上限（与 `db::MAX_TITLE_CHARS` 同一口径，见 `db::update_block`）
pub const MAX_LABEL_CHARS: usize = 200;
/// dryRun 的 `conflicts` 最多报几条（避免把 200 步的冲突全塞进响应）
const MAX_CONFLICTS: usize = 20;

/// 同批任务引用：字面 id 或第 n 步新建的任务。
#[derive(Debug, Clone, PartialEq)]
pub enum TaskRef {
    Id(String),
    Step(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    CreateTask {
        title: String,
        category: Option<String>,
        /// round100.1（EX-9）：建完在同一批里写估值（`0` / 负数 = 不设）。
        estimated_minutes: Option<i64>,
    },
    CreateBlock {
        task: TaskRef,
        start_at: i64,
        end_at: i64,
        layer: Option<String>,
        /// round100.1（EX-9）：建完在同一批里写块名（空 = 按不传处理）。
        label: Option<String>,
    },
    UpdateBlock {
        block_id: String,
        layer: Option<String>,
        start_at: Option<i64>,
        end_at: Option<i64>,
        label: Option<String>,
    },
    MoveBlock { block_id: String, start_at: i64 },
    SetLayer { block_ids: Vec<String>, layer: String },
    DeleteBlock { block_id: String },
    MarkDone { block_ids: Vec<String> },
    MarkMissed { block_ids: Vec<String> },
    Postpone { block_id: String, new_start_at: i64 },
    LinkAfter { after_block_id: String, block_id: String, name: Option<String> },
    RemoveSequenceMember { sequence_id: String, block_id: String },
    CreateSequence { name: String, block_ids: Vec<String> },
}

/// dryRun 的返回：将改多少 + 预检到的重叠。
#[derive(Debug, Clone, PartialEq)]
pub struct PlanPreview {
    pub tasks: usize,
    pub blocks: usize,
    pub sequences: usize,
    pub conflicts: Vec<Value>,
    /// 解析后每步涉及的块（apply 时拿来填 `data-changed.weeks`）
    pub touched_blocks: usize,
}

/// apply 的返回：计数 + 受影响 id（审计 / 推送用）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlanApplied {
    pub tasks: usize,
    pub blocks: usize,
    pub sequences: usize,
    pub task_ids: Vec<String>,
    pub block_ids: Vec<String>,
    pub weeks: Vec<i64>,
}

impl PlanApplied {
    fn push_unique(list: &mut Vec<String>, id: &str) {
        if !list.iter().any(|x| x == id) {
            list.push(id.to_string());
        }
    }

    fn push_week(&mut self, at: i64) {
        let week = crate::sanity::week_start_of(crate::sanity::local_day_start(at));
        if !self.weeks.contains(&week) {
            self.weeks.push(week);
        }
    }
}

// ---------------------------------------------------------------- 解析（严格）

/// 解析整批步骤（JSON 数组 → `Vec<Step>`）；步骤超过 200 / 形状不对一律 422。
pub fn parse_steps(value: &Value) -> Result<Vec<Step>, ApiError> {
    let arr = value.as_array().ok_or_else(|| ApiError::invalid("steps must be an array"))?;
    if arr.is_empty() {
        return Err(ApiError::invalid("steps must not be empty"));
    }
    if arr.len() > MAX_STEPS {
        return Err(ApiError::invalid(format!("too many steps (max {MAX_STEPS})")));
    }
    arr.iter().map(parse_step).collect()
}

fn parse_step(value: &Value) -> Result<Step, ApiError> {
    let mut obj = value
        .as_object()
        .cloned()
        .ok_or_else(|| ApiError::invalid("each step must be an object"))?;
    let op = req_str(&mut obj, "op")?;
    let step = match op.as_str() {
        "createTask" => Step::CreateTask {
            title: req_str(&mut obj, "title")?,
            category: opt_str(&mut obj, "category")?,
            estimated_minutes: opt_i64(&mut obj, "estimatedMinutes")?,
        },
        "createBlock" => {
            let task = match (opt_str(&mut obj, "taskId")?, opt_str(&mut obj, "taskRef")?) {
                (Some(id), None) => TaskRef::Id(id),
                (None, Some(r)) => TaskRef::Step(parse_ref(&r)?),
                (Some(_), Some(_)) => {
                    return Err(ApiError::invalid("use either taskId or taskRef, not both"))
                }
                (None, None) => return Err(ApiError::invalid("createBlock needs taskId or taskRef")),
            };
            Step::CreateBlock {
                task,
                start_at: req_i64(&mut obj, "startAt")?,
                end_at: req_i64(&mut obj, "endAt")?,
                layer: opt_str(&mut obj, "layer")?,
                label: opt_str(&mut obj, "label")?,
            }
        }
        "updateBlock" => Step::UpdateBlock {
            block_id: req_str(&mut obj, "blockId")?,
            layer: opt_str(&mut obj, "layer")?,
            start_at: opt_i64(&mut obj, "startAt")?,
            end_at: opt_i64(&mut obj, "endAt")?,
            label: opt_str(&mut obj, "label")?,
        },
        "moveBlock" => Step::MoveBlock {
            block_id: req_str(&mut obj, "blockId")?,
            start_at: req_i64(&mut obj, "startAt")?,
        },
        "setLayer" => Step::SetLayer {
            block_ids: req_str_array(&mut obj, "blockIds")?,
            layer: req_str(&mut obj, "layer")?,
        },
        "deleteBlock" => Step::DeleteBlock { block_id: req_str(&mut obj, "blockId")? },
        "markDone" => Step::MarkDone { block_ids: req_str_array(&mut obj, "blockIds")? },
        "markMissed" => Step::MarkMissed { block_ids: req_str_array(&mut obj, "blockIds")? },
        "postpone" => Step::Postpone {
            block_id: req_str(&mut obj, "blockId")?,
            new_start_at: req_i64(&mut obj, "newStartAt")?,
        },
        "linkAfter" => Step::LinkAfter {
            after_block_id: req_str(&mut obj, "afterBlockId")?,
            block_id: req_str(&mut obj, "blockId")?,
            name: opt_str(&mut obj, "name")?,
        },
        "removeSequenceMember" => Step::RemoveSequenceMember {
            sequence_id: req_str(&mut obj, "sequenceId")?,
            block_id: req_str(&mut obj, "blockId")?,
        },
        "createSequence" => Step::CreateSequence {
            name: req_str(&mut obj, "name")?,
            block_ids: req_str_array(&mut obj, "blockIds")?,
        },
        other => return Err(ApiError::invalid(format!("unknown op: {other}"))),
    };
    if let Some(extra) = obj.keys().next() {
        return Err(ApiError::invalid(format!("unknown field in step: {extra}")));
    }
    Ok(step)
}

fn parse_ref(raw: &str) -> Result<usize, ApiError> {
    raw.strip_prefix('$')
        .and_then(|n| n.parse::<usize>().ok())
        .ok_or_else(|| ApiError::invalid(format!("bad taskRef: {raw} (expected \"$n\")")))
}

fn req_str(obj: &mut Map<String, Value>, key: &str) -> Result<String, ApiError> {
    match obj.remove(key) {
        Some(Value::String(s)) => Ok(s),
        Some(_) => Err(ApiError::invalid(format!("{key} must be a string"))),
        None => Err(ApiError::invalid(format!("missing {key}"))),
    }
}

fn opt_str(obj: &mut Map<String, Value>, key: &str) -> Result<Option<String>, ApiError> {
    match obj.remove(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(ApiError::invalid(format!("{key} must be a string or null"))),
    }
}

fn req_i64(obj: &mut Map<String, Value>, key: &str) -> Result<i64, ApiError> {
    match obj.remove(key) {
        Some(Value::Number(n)) => n
            .as_i64()
            .ok_or_else(|| ApiError::invalid(format!("{key} must be an integer (unix seconds)"))),
        Some(_) => Err(ApiError::invalid(format!("{key} must be an integer (unix seconds)"))),
        None => Err(ApiError::invalid(format!("missing {key}"))),
    }
}

fn opt_i64(obj: &mut Map<String, Value>, key: &str) -> Result<Option<i64>, ApiError> {
    match obj.remove(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .map(Some)
            .ok_or_else(|| ApiError::invalid(format!("{key} must be an integer (unix seconds)"))),
        Some(_) => Err(ApiError::invalid(format!("{key} must be an integer (unix seconds)"))),
    }
}

fn req_str_array(obj: &mut Map<String, Value>, key: &str) -> Result<Vec<String>, ApiError> {
    match obj.remove(key) {
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(s) => out.push(s),
                    _ => return Err(ApiError::invalid(format!("{key} must be an array of strings"))),
                }
            }
            if out.is_empty() {
                return Err(ApiError::invalid(format!("{key} must not be empty")));
            }
            Ok(out)
        }
        Some(_) => Err(ApiError::invalid(format!("{key} must be an array of strings"))),
        None => Err(ApiError::invalid(format!("missing {key}"))),
    }
}

// ---------------------------------------------------------------- 引用解析

/// 把 `taskRef` 换成真实任务 id（只允许引用**同批更早**的 `createTask`）。
fn resolve_ref(steps: &[Step], index: usize, r: &TaskRef, created: &HashMap<usize, String>) -> Result<String, ApiError> {
    match r {
        TaskRef::Id(id) => Ok(id.clone()),
        TaskRef::Step(n) => {
            if *n >= index {
                return Err(ApiError::invalid(format!(
                    "taskRef ${n} must point to an earlier createTask step"
                )));
            }
            if !matches!(steps.get(*n), Some(Step::CreateTask { .. })) {
                return Err(ApiError::invalid(format!("taskRef ${n} is not a createTask step")));
            }
            created
                .get(n)
                .cloned()
                .ok_or_else(|| ApiError::invalid(format!("taskRef ${n} has no created task yet")))
        }
    }
}

/// 允许「引用别的块」的步骤都涉及哪些块（给 `affected` 用）。
fn step_block_targets(step: &Step) -> Vec<String> {
    match step {
        Step::CreateBlock { .. } | Step::CreateTask { .. } => Vec::new(),
        Step::UpdateBlock { block_id, .. }
        | Step::MoveBlock { block_id, .. }
        | Step::DeleteBlock { block_id }
        | Step::Postpone { block_id, .. } => vec![block_id.clone()],
        Step::SetLayer { block_ids, .. }
        | Step::MarkDone { block_ids }
        | Step::MarkMissed { block_ids }
        | Step::CreateSequence { block_ids, .. } => block_ids.clone(),
        Step::LinkAfter { after_block_id, block_id, .. } => {
            vec![after_block_id.clone(), block_id.clone()]
        }
        Step::RemoveSequenceMember { block_id, .. } => vec![block_id.clone()],
    }
}

// ---------------------------------------------------------------- 校验（dryRun 也走这里）

/// 只看不写的预检：存在性 / 引用 / scope / 时间区间 / 重叠。
///
/// **不调用任何写函数**（先证红：把 `validate` 换成 `apply`，dryRun 的「库不变」断言就会红）。
pub fn validate(ctx: &WriteCtx, steps: &[Step]) -> Result<PlanPreview, ApiError> {
    let mut created_tasks: HashSet<usize> = HashSet::new();
    let mut preview = PlanPreview { tasks: 0, blocks: 0, sequences: 0, conflicts: Vec::new(), touched_blocks: 0 };

    for (index, step) in steps.iter().enumerate() {
        match step {
            Step::CreateTask { category, estimated_minutes, .. } => {
                ctx.require_all([category.as_deref()])?;
                // 上限与 `db::update_task` 同口径；`0` / 负数 = 清空（新建任务上等价于不传）
                if let Some(minutes) = estimated_minutes {
                    if *minutes > MAX_ESTIMATE_MINUTES {
                        return Err(ApiError::invalid(format!(
                            "estimatedMinutes must be at most {MAX_ESTIMATE_MINUTES} (0 or negative clears it)"
                        )));
                    }
                }
                created_tasks.insert(index);
                preview.tasks += 1;
            }
            Step::CreateBlock { task, start_at, end_at, layer, label } => {
                preview.blocks += 1;
                if let Some(layer) = layer {
                    if !matches!(layer.as_str(), "required" | "elastic") {
                        return Err(ApiError::invalid("layer must be required or elastic"));
                    }
                }
                if let Some(label) = label {
                    if label.trim().chars().count() > MAX_LABEL_CHARS {
                        return Err(ApiError::invalid(format!(
                            "label must be at most {MAX_LABEL_CHARS} characters"
                        )));
                    }
                }
                match task {
                    TaskRef::Step(n) => {
                        if !created_tasks.contains(n) {
                            return Err(ApiError::invalid(format!(
                                "taskRef ${n} must point to an earlier createTask step"
                            )));
                        }
                    }
                    TaskRef::Id(id) => {
                        let t = ctx.task(id)?;
                        ctx.require_all([t.category.as_deref()])?;
                    }
                }
                db::validate_range(*start_at, *end_at).map_err(ApiError::invalid)?;
                if let TaskRef::Id(task_id) = task {
                    collect_conflicts(ctx.conn, Some(task_id), *start_at, *end_at, &mut preview.conflicts)?;
                }
            }
            Step::UpdateBlock { block_id, layer, start_at, end_at, .. } => {
                preview.blocks += 1;
                let (block, cat) = ctx.block(block_id)?;
                ctx.require_all([cat.as_deref()])?;
                if let Some(layer) = layer {
                    if !matches!(layer.as_str(), "required" | "elastic") {
                        return Err(ApiError::invalid("layer must be required or elastic"));
                    }
                }
                let from = start_at.unwrap_or(block.start_at);
                let to = end_at.unwrap_or(block.end_at);
                db::validate_range(from, to).map_err(ApiError::invalid)?;
                collect_conflicts(ctx.conn, Some(&block.task_id), from, to, &mut preview.conflicts)?;
            }
            Step::MoveBlock { block_id, start_at } => {
                preview.blocks += 1;
                let (block, cat) = ctx.block(block_id)?;
                ctx.require_all([cat.as_deref()])?;
                let duration = block.end_at - block.start_at;
                let end_at = start_at
                    .checked_add(duration)
                    .ok_or_else(|| ApiError::invalid("time overflow"))?;
                db::validate_range(*start_at, end_at).map_err(ApiError::invalid)?;
                collect_conflicts(ctx.conn, Some(&block.task_id), *start_at, end_at, &mut preview.conflicts)?;
            }
            Step::SetLayer { block_ids, layer } => {
                preview.blocks += 1;
                if !matches!(layer.as_str(), "required" | "elastic") {
                    return Err(ApiError::invalid("layer must be required or elastic"));
                }
                for id in block_ids {
                    let (_, cat) = ctx.block(id)?;
                    ctx.require_all([cat.as_deref()])?;
                }
            }
            Step::DeleteBlock { block_id } => {
                preview.blocks += 1;
                let (_, cat) = ctx.block(block_id)?;
                ctx.require_all([cat.as_deref()])?;
            }
            Step::MarkDone { block_ids } | Step::MarkMissed { block_ids } => {
                preview.blocks += 1;
                for id in block_ids {
                    let (_, cat) = ctx.block(id)?;
                    ctx.require_all([cat.as_deref()])?;
                }
            }
            Step::Postpone { block_id, .. } => {
                preview.blocks += 1;
                let (_, cat) = ctx.block(block_id)?;
                ctx.require_all([cat.as_deref()])?;
            }
            Step::LinkAfter { after_block_id, block_id, .. } => {
                preview.blocks += 1;
                let (_, a) = ctx.block(after_block_id)?;
                let (_, b) = ctx.block(block_id)?;
                ctx.require_all([a.as_deref(), b.as_deref()])?;
            }
            Step::RemoveSequenceMember { sequence_id, block_id } => {
                preview.blocks += 1;
                let (_, cat) = ctx.block(block_id)?;
                ctx.require_all([cat.as_deref()])?;
                if db::get_sequence(ctx.conn, sequence_id).map_err(|e| ops::failed("load sequence", e))?.is_none() {
                    return Err(ApiError::not_found(format!("sequence not found: {sequence_id}")));
                }
            }
            Step::CreateSequence { name, block_ids } => {
                preview.sequences += 1;
                if name.trim().is_empty() {
                    return Err(ApiError::invalid("sequence name must not be empty"));
                }
                for id in block_ids {
                    let (_, cat) = ctx.block(id)?;
                    ctx.require_all([cat.as_deref()])?;
                }
            }
        }
    }
    preview.touched_blocks = steps.iter().map(|s| step_block_targets(s).len()).sum();
    Ok(preview)
}

/// 与**别的任务**的块重叠（同任务的相邻块会就地融合，不算冲突）。
fn collect_conflicts(
    conn: &Connection,
    task_id: Option<&str>,
    start_at: i64,
    end_at: i64,
    out: &mut Vec<Value>,
) -> Result<(), ApiError> {
    if out.len() >= MAX_CONFLICTS {
        return Ok(());
    }
    let mut stmt = conn
        .prepare(
            "SELECT b.id, b.start_at, b.end_at
               FROM blocks b
              WHERE b.start_at < ?1 AND b.end_at > ?2
                AND b.task_id <> ?3
              ORDER BY b.start_at
              LIMIT ?4",
        )
        .map_err(|e| ops::failed("prepare conflicts", e.to_string()))?;
    let limit = i64::try_from(MAX_CONFLICTS - out.len()).unwrap_or(20);
    let rows = stmt
        .query_map(
            rusqlite::params![end_at, start_at, task_id.unwrap_or(""), limit],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
        )
        .map_err(|e| ops::failed("query conflicts", e.to_string()))?;
    for row in rows {
        let (id, from, to) = row.map_err(|e| ops::failed("read conflicts", e.to_string()))?;
        out.push(serde_json::json!({ "blockId": id, "startAt": from, "endAt": to }));
    }
    Ok(())
}

// ---------------------------------------------------------------- 执行

/// 真写：逐条执行（整批的原子性 / 一步撤销由调用方的 `record_batch` 保证）。
pub fn apply(ctx: &WriteCtx, steps: &[Step]) -> Result<PlanApplied, ApiError> {
    let mut created_tasks: HashMap<usize, String> = HashMap::new();
    let mut out = PlanApplied::default();

    for (index, step) in steps.iter().enumerate() {
        match step {
            Step::CreateTask { title, category, estimated_minutes } => {
                let task = ops::create_task_with_estimate(
                    ctx,
                    title,
                    category.as_deref(),
                    *estimated_minutes,
                )?;
                created_tasks.insert(index, task.id.clone());
                PlanApplied::push_unique(&mut out.task_ids, &task.id);
                out.tasks += 1;
            }
            Step::CreateBlock { task, start_at, end_at, layer, label } => {
                let task_id = resolve_ref(steps, index, task, &created_tasks)?;
                let res = ops::create_block_with_label(
                    ctx,
                    &task_id,
                    *start_at,
                    *end_at,
                    layer.as_deref(),
                    label.as_deref(),
                )?;
                PlanApplied::push_unique(&mut out.task_ids, &task_id);
                PlanApplied::push_unique(&mut out.block_ids, &res.block.id);
                out.push_week(res.block.start_at);
                out.blocks += 1;
            }
            Step::UpdateBlock { block_id, layer, start_at, end_at, label } => {
                let res = ops::update_block(
                    ctx,
                    block_id,
                    layer.as_deref(),
                    *start_at,
                    *end_at,
                    label.as_deref(),
                )?;
                PlanApplied::push_unique(&mut out.task_ids, &res.block.task_id);
                PlanApplied::push_unique(&mut out.block_ids, &res.block.id);
                out.push_week(res.block.start_at);
                out.blocks += 1;
            }
            Step::MoveBlock { block_id, start_at } => {
                let res = ops::move_blocks(ctx, &[(block_id.clone(), *start_at)])?;
                PlanApplied::push_unique(&mut out.block_ids, block_id);
                out.push_week(*start_at);
                out.blocks += res.changed.max(1);
            }
            Step::SetLayer { block_ids, layer } => {
                let res = ops::set_layer(ctx, block_ids, layer)?;
                for id in block_ids {
                    PlanApplied::push_unique(&mut out.block_ids, id);
                }
                out.blocks += res.changed.max(1);
            }
            Step::DeleteBlock { block_id } => {
                ops::delete_block(ctx, block_id)?;
                PlanApplied::push_unique(&mut out.block_ids, block_id);
                out.blocks += 1;
            }
            Step::MarkDone { block_ids } | Step::MarkMissed { block_ids } => {
                let status = if matches!(step, Step::MarkDone { .. }) { "done" } else { "missed" };
                let changed = ops::mark_blocks(ctx, block_ids, status)?;
                for id in block_ids {
                    PlanApplied::push_unique(&mut out.block_ids, id);
                }
                out.blocks += changed.max(1);
            }
            Step::Postpone { block_id, new_start_at } => {
                let res = ops::postpone(ctx, block_id, *new_start_at)?;
                PlanApplied::push_unique(&mut out.task_ids, &res.block.task_id);
                PlanApplied::push_unique(&mut out.block_ids, &res.block.id);
                out.push_week(res.block.start_at);
                out.blocks += 1;
            }
            Step::LinkAfter { after_block_id, block_id, name } => {
                let res = ops::link_after(ctx, after_block_id, block_id, name.as_deref())?;
                PlanApplied::push_unique(&mut out.task_ids, &res.block.task_id);
                for id in [after_block_id, block_id] {
                    PlanApplied::push_unique(&mut out.block_ids, id);
                }
                out.push_week(res.block.start_at);
                out.blocks += 1;
            }
            Step::RemoveSequenceMember { sequence_id, block_id } => {
                ops::remove_sequence_member(ctx, sequence_id, block_id)?;
                PlanApplied::push_unique(&mut out.block_ids, block_id);
                out.blocks += 1;
            }
            Step::CreateSequence { name, block_ids } => {
                let seq = ops::create_sequence(ctx, name, block_ids)?;
                for m in &seq.members {
                    PlanApplied::push_unique(&mut out.block_ids, &m.block_id);
                }
                out.sequences += 1;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::scope::WriteScope;
    use serde_json::json;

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

    fn steps(v: serde_json::Value) -> Vec<Step> {
        parse_steps(&v).expect("解析步骤")
    }

    /// 解析严格：未知 op / 未知字段 / 缺字段 / 超过 200 步 / 坏的 taskRef 都 422。
    #[test]
    fn test_parse_is_strict() {
        let bad = [
            json!([{ "op": "nope" }]),
            json!([{ "op": "createTask", "title": "a", "extra": 1 }]),
            json!([{ "op": "createTask" }]),
            json!([{ "op": "createTask", "title": 1 }]),
            json!([{ "op": "createBlock", "taskId": "t", "startAt": 1, "endAt": 2, "taskRef": "$0" }]),
            json!([{ "op": "createBlock", "taskId": "t", "startAt": 1 }]),
            json!([{ "op": "linkAfter", "afterBlockId": "a", "blockId": "b", "name": 3 }]),
            json!([{ "op": "markDone", "blockIds": [] }]),
            json!([{ "op": "markDone", "blockIds": [1] }]),
            json!([]),
        ];
        for v in bad {
            let e = parse_steps(&v).expect_err("该被拒");
            assert_eq!(e.http, 422, "{v} 应是 422，实际 {e:?}");
        }

        let many: Vec<Value> = (0..201).map(|i| json!({ "op": "createTask", "title": format!("t{i}") })).collect();
        assert_eq!(parse_steps(&json!(many)).unwrap_err().http, 422, "步数上限 200");

        let ok = steps(json!([
            { "op": "createTask", "title": "线代 3.2", "category": "学业 OS" },
            { "op": "createBlock", "taskRef": "$0", "startAt": 1_790_006_400, "endAt": 1_790_008_200 },
        ]));
        assert_eq!(ok.len(), 2);
    }

    /// dryRun：**不写库**（任务 / 块 / 序列 / 事件四条计数都不变），但返回将改多少。
    #[test]
    fn test_validate_does_not_write() {
        let conn = conn();
        let ctx = ctx(&conn);
        let plan = steps(json!([
            { "op": "createTask", "title": "线代 3.2", "category": "学业 OS" },
            { "op": "createBlock", "taskRef": "$0", "startAt": 1_790_006_400, "endAt": 1_790_008_200 },
            { "op": "createBlock", "taskRef": "$0", "startAt": 1_790_010_000, "endAt": 1_790_012_000 },
        ]));
        let before = (
            db::list_tasks(&conn).unwrap().len(),
            db::count_blocks(&conn).unwrap(),
            db::list_sequences(&conn, 0, i64::MAX).unwrap().len(),
        );
        let preview = validate(&ctx, &plan).expect("预检通过");
        assert_eq!((preview.tasks, preview.blocks, preview.sequences), (1, 2, 0));
        assert!(preview.conflicts.is_empty());
        let after = (
            db::list_tasks(&conn).unwrap().len(),
            db::count_blocks(&conn).unwrap(),
            db::list_sequences(&conn, 0, i64::MAX).unwrap().len(),
        );
        assert_eq!(after, before, "dryRun 不许写库");
    }

    /// apply：引用解析 + 真落库 + changed 计数 + 受影响 id / 周。
    #[test]
    fn test_apply_with_task_ref() {
        let conn = conn();
        let ctx = ctx(&conn);
        let plan = steps(json!([
            { "op": "createTask", "title": "线代 3.2", "category": "学业 OS" },
            { "op": "createBlock", "taskRef": "$0", "startAt": 1_790_006_400, "endAt": 1_790_008_200, "layer": "required" },
            { "op": "createBlock", "taskRef": "$0", "startAt": 1_790_010_000, "endAt": 1_790_012_000 },
        ]));
        let out = apply(&ctx, &plan).expect("执行");
        assert_eq!((out.tasks, out.blocks), (1, 2));
        assert_eq!(out.task_ids.len(), 1);
        assert_eq!(out.block_ids.len(), 2);
        assert_eq!(out.weeks.len(), 1, "同一周");

        let tasks = db::list_tasks(&conn).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(db::count_blocks(&conn).unwrap(), 2);
        let blocks = db::list_blocks(&conn, 0, i64::MAX).unwrap();
        assert!(blocks.iter().any(|b| b.layer == "required"));
    }

    /// EX-9（round100.1）：一批就能带估值 / 块名 —— 落库正确，且不多算步数。
    #[test]
    fn test_create_task_estimate_and_block_label() {
        let conn = conn();
        let ctx = ctx(&conn);
        let plan = steps(json!([
            { "op": "createTask", "title": "线代 3.2", "category": "学业 OS", "estimatedMinutes": 45 },
            { "op": "createBlock", "taskRef": "$0", "startAt": 1_000, "endAt": 2_800, "label": "  课后作业  " },
        ]));
        let out = apply(&ctx, &plan).expect("执行");
        assert_eq!((out.tasks, out.blocks), (1, 1), "同一批里补字段不算步数");
        let tasks = db::list_tasks(&conn).unwrap();
        assert_eq!(tasks[0].estimated_minutes, Some(45), "估值应在同一批里落库");
        let blocks = db::list_blocks(&conn, 0, i64::MAX).unwrap();
        assert_eq!(blocks[0].label.as_deref(), Some("课后作业"), "label 去空白后落库");

        // `0` / 负数 = 清空（新建任务上就是「没设」）；空白 label = 按不传处理
        let cleared = steps(json!([
            { "op": "createTask", "title": "开会", "category": "学业 OS", "estimatedMinutes": 0 },
            { "op": "createBlock", "taskRef": "$0", "startAt": 4_000, "endAt": 5_800, "label": "   " },
        ]));
        let out2 = apply(&ctx, &cleared).expect("0 = 清空、空白 label = 不传");
        assert_eq!(out2.blocks, 1);
        let t2 = db::list_tasks(&conn)
            .unwrap()
            .into_iter()
            .find(|t| t.title == "开会")
            .expect("第二个任务");
        assert_eq!(t2.estimated_minutes, None);
        let b2 = db::list_blocks(&conn, 0, i64::MAX)
            .unwrap()
            .into_iter()
            .find(|b| b.task_id == t2.id)
            .expect("第二个块");
        assert_eq!(b2.label, None, "空白 label 不该写成空串");
    }

    /// EX-9 边界：超范围 → 422，而且**干跑也拦**（与 layer / 时间区间同一口径）。
    #[test]
    fn test_estimate_and_label_limits() {
        let conn = conn();
        let ctx = ctx(&conn);
        let too_long: String = "字".repeat(MAX_LABEL_CHARS + 1);
        let bad = [
            json!([{ "op": "createTask", "title": "线代", "category": "学业 OS", "estimatedMinutes": MAX_ESTIMATE_MINUTES + 1 }]),
            json!([{ "op": "createTask", "title": "线代", "category": "学业 OS" },
                   { "op": "createBlock", "taskRef": "$0", "startAt": 1_000, "endAt": 2_800, "label": too_long }]),
        ];
        for v in bad {
            assert_eq!(validate(&ctx, &steps(v.clone())).unwrap_err().http, 422, "{v} 应被拦");
        }
        // 类型不对在解析阶段就 422（不是字符串数字）
        assert_eq!(
            parse_steps(&json!([{ "op": "createTask", "title": "线代", "estimatedMinutes": "45" }]))
                .unwrap_err()
                .http,
            422
        );

        // 正好 1440 / 正好 200 字：合法
        let ok = steps(json!([
            { "op": "createTask", "title": "线代", "category": "学业 OS", "estimatedMinutes": MAX_ESTIMATE_MINUTES },
            { "op": "createBlock", "taskRef": "$0", "startAt": 1_000, "endAt": 2_800, "label": "字".repeat(MAX_LABEL_CHARS) },
        ]));
        assert!(validate(&ctx, &ok).is_ok(), "边界值应合法");
    }

    /// 引用只能后向，且只能指向 createTask。
    #[test]
    fn test_forward_reference_is_rejected() {
        let conn = conn();
        let ctx = ctx(&conn);
        let plan = steps(json!([
            { "op": "createBlock", "taskRef": "$1", "startAt": 1_000, "endAt": 2_800 },
            { "op": "createTask", "title": "线代", "category": "学业 OS" },
        ]));
        assert_eq!(validate(&ctx, &plan).unwrap_err().http, 422);

        let plan2 = steps(json!([
            { "op": "createTask", "title": "线代", "category": "学业 OS" },
            { "op": "createBlock", "taskRef": "$0", "startAt": 1_000, "endAt": 2_800 },
            { "op": "createBlock", "taskRef": "$1", "startAt": 4_000, "endAt": 5_800 },
        ]));
        assert_eq!(validate(&ctx, &plan2).unwrap_err().http, 422, "指向 createBlock 也不行");
    }

    /// 整批 scope：`validate` 阶段就 403（dryRun 也不许「假装能写」）；
    /// 真写时如果绕过 validate 直接 apply，中途失败会留半批 —— 所以网关必须把它包在 `record_batch` 里。
    #[test]
    fn test_batch_scope_all_or_nothing() {
        let conn = conn();
        let other = db::create_task(&conn, "开会", Some("工作")).unwrap();
        let ctx = ctx(&conn);
        let plan = steps(json!([
            { "op": "createTask", "title": "线代", "category": "学业 OS" },
            { "op": "createBlock", "taskRef": "$0", "startAt": 1_000, "endAt": 2_800 },
            { "op": "createBlock", "taskId": other.id, "startAt": 4_000, "endAt": 5_800 },
        ]));
        let tasks_before = db::list_tasks(&conn).unwrap().len();
        assert_eq!(validate(&ctx, &plan).unwrap_err().http, 403, "dryRun 也判 scope");
        assert_eq!(db::list_tasks(&conn).unwrap().len(), tasks_before, "validate 不写库");

        // 真写由调用方包 record_batch：越权 → 整批回滚（库 = 批前）
        let state = crate::AppState {
            db: std::sync::Mutex::new(conn),
            history: std::sync::Mutex::new(crate::commands::history::History::default()),
        };
        let err = crate::commands::history::record_batch(&state, "外部：测试/越权", |conn| {
            let ctx = WriteCtx::load(
                conn,
                WriteScope::from_parts(vec!["学业 OS".to_string()], false, false),
            )
            .map_err(|e| e.message)?;
            apply(&ctx, &plan).map(|_| ()).map_err(|e| e.message)
        })
        .expect_err("越权批次该失败");
        assert!(err.contains("write scope"), "{err}");
        {
            let conn = state.db.lock().unwrap();
            assert_eq!(db::list_tasks(&conn).unwrap().len(), tasks_before, "整批回滚，一行不留");
            assert_eq!(db::count_blocks(&conn).unwrap(), 0);
        }
    }

    /// 冲突预检：与**别的任务**重叠会报出来；同任务不报（会就地融合）。
    #[test]
    fn test_conflicts_only_across_tasks() {
        let conn = conn();
        let mine = db::create_task(&conn, "线代", Some("学业 OS")).unwrap();
        let other = db::create_task(&conn, "开会", Some("学业 OS")).unwrap();
        // 同任务已有一块（1_000–4_000）
        db::create_block(&conn, &mine.id, 1_000, 4_000).unwrap();
        let ctx = ctx(&conn);

        let same_task = steps(json!([
            { "op": "createBlock", "taskId": mine.id, "startAt": 1_500, "endAt": 5_000 },
        ]));
        assert!(validate(&ctx, &same_task).unwrap().conflicts.is_empty(), "同任务会融，不报冲突");

        // 换到 other 任务上落一块，与 mine 的块重叠 → 跨任务要报
        db::create_block(&conn, &other.id, 10_000, 12_000).unwrap();
        let cross = steps(json!([
            { "op": "createBlock", "taskId": mine.id, "startAt": 11_000, "endAt": 13_000 },
        ]));
        let conflicts = validate(&ctx, &cross).unwrap().conflicts;
        assert_eq!(conflicts.len(), 1, "跨任务重叠要报");
        assert_eq!(conflicts[0]["startAt"], 10_000);
    }

    /// 序列 / 标记 / 推迟 / 删除都在同一批里跑通（不依赖 HTTP）。
    #[test]
    fn test_apply_mixed_ops() {
        let conn = conn();
        // createSequence 需要 ≥2 个真实块 id —— 空数组在解析阶段就 422
        assert_eq!(parse_steps(&json!([{ "op": "createSequence", "name": "一环", "blockIds": [] }])).unwrap_err().http, 422);

        let task = db::create_task(&conn, "线代 2", Some("学业 OS")).unwrap();
        let b1 = db::create_block(&conn, &task.id, 10_000, 11_800).unwrap();
        let b2 = db::create_block(&conn, &task.id, 13_000, 14_800).unwrap();
        let ctx = ctx(&conn);
        let plan = steps(json!([
            { "op": "createSequence", "name": "一环", "blockIds": [b1.id, b2.id] },
            { "op": "markDone", "blockIds": [b1.id] },
            { "op": "setLayer", "blockIds": [b2.id], "layer": "required" },
        ]));
        let out = apply(&ctx, &plan).expect("混合批");
        assert_eq!(out.sequences, 1);
        assert_eq!(out.blocks, 2);
        let blocks = db::list_blocks(&conn, 0, i64::MAX).unwrap();
        assert!(blocks.iter().any(|b| b.status == "done"));
        assert!(blocks.iter().any(|b| b.layer == "required"));
        assert_eq!(db::list_sequences(&conn, 0, i64::MAX).unwrap().len(), 1);
    }
}
