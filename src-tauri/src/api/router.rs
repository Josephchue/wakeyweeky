//! round98（外部协同 v1）：**纯路由 + 参数校验 + 错误映射** —— 不碰 HTTP、不碰 DB。
//!
//! 输入只有 `method` / `target`（path + query），输出 `Route` 或 `ApiError`。
//! 这样「路径 / 参数 / 错误码」可以逐条单测（路由之外的鉴权在 `auth.rs`，读实现在 `query.rs`）。
//!
//! 硬口径（契约 `limits` / `errors`）：
//! - v1 只读：**非 GET 一律 404**（写路由在 round99 才存在）；
//! - 查询区间 ≤ **63 天**、events 一次 ≤ **500 条**、请求目标 ≤ 4 KiB；
//! - 未声明的查询参数 / 重复参数一律 422（不静默忽略，也不做 SQL 透传）。

use serde_json::{json, Map, Value};

use crate::api::write::WriteCall;

/// 查询区间上限（契约 `limits.maxQueryRangeDays`）
pub const MAX_RANGE_SECONDS: i64 = 63 * 86_400;
/// events 单次上限（契约 `limits.maxEventsPerQuery`）
pub const MAX_EVENTS: usize = 500;
/// 请求目标（path + `?query`）长度上限：本机调用够用，挡住离谱输入
pub const MAX_TARGET_CHARS: usize = 4096;
/// 一周的秒数（weekStart 的 `+7 天` 溢出检查用）
const WEEK_SECONDS: i64 = 7 * 86_400;

/// v1 的全部读路由（`event.dataChanged` 是 PUSH，不在 HTTP 路由里）。
#[derive(Debug, Clone, PartialEq)]
pub enum Route {
    Ping,
    Whoami,
    QueryTasks { include_archived: bool },
    QueryBlocks { from: i64, to: i64 },
    QuerySequences { from: i64, to: i64 },
    QueryWeek { week_start: i64 },
    QueryWeekSummary { week_start: i64 },
    QueryCategories,
    QueryEvents { from: i64, to: i64, block_id: Option<String> },
    QueryTemplates,
    QueryRepeats { task_id: Option<String> },
    /// round99：外部写摘要（只读；`GET /audit`）
    Audit { batch_id: Option<String>, from: Option<i64>, to: Option<i64> },
}

/// 对外错误（9 个码里本批用到 5 个：UNAUTHORIZED / SCOPE_DENIED / NOT_FOUND / INVALID / INTERNAL）。
/// `SCOPE_DENIED` 在 v1 只来自 Host / Origin 检查（写权限是 round99）。
#[derive(Debug, Clone, PartialEq)]
pub struct ApiError {
    pub code: &'static str,
    pub http: u16,
    pub message: String,
    /// 附加字段（如 409 的 `currentVersion` / `changed`）—— 合并进 `error` 对象
    pub extra: Option<Value>,
}

impl ApiError {
    pub fn unauthorized() -> Self {
        Self { code: "UNAUTHORIZED", http: 401, message: "invalid token".into(), extra: None }
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self { code: "SCOPE_DENIED", http: 403, message: message.into(), extra: None }
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self { code: "NOT_FOUND", http: 404, message: message.into(), extra: None }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self { code: "INVALID", http: 422, message: message.into(), extra: None }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self { code: "INTERNAL", http: 500, message: message.into(), extra: None }
    }

    /// 队列满 / App 忙 → 429（响应带 `Retry-After: 1`，由 server 补头）。
    pub fn busy() -> Self {
        Self {
            code: "BUSY",
            http: 429,
            message: "write queue is full, retry in 1 second".into(),
            extra: None,
        }
    }

    /// 请求体过大 → 413（契约 `PAYLOAD_TOO_LARGE`）
    pub fn too_large() -> Self {
        Self {
            code: "PAYLOAD_TOO_LARGE",
            http: 413,
            message: "request body is too large (max 1 MiB)".into(),
            extra: None,
        }
    }

    /// 响应体：`{"error":{"code":…,"message":…}}`（契约 `errors`）
    pub fn body(&self) -> String {
        let mut err = json!({ "code": self.code, "message": self.message });
        if let Some(extra) = &self.extra {
            if let (Some(obj), Some(extra_obj)) = (err.as_object_mut(), extra.as_object()) {
                for (k, v) in extra_obj {
                    obj.insert(k.clone(), v.clone());
                }
            }
        }
        json!({ "error": err }).to_string()
    }
}

/// 把一个请求解析成 `Route`；任何不合规输入都以契约里的错误码返回。
pub fn route(method: &str, target: &str) -> Result<Route, ApiError> {
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };
    if target.len() > MAX_TARGET_CHARS {
        return Err(ApiError::invalid("request target too long"));
    }
    if method != "GET" {
        // v1 没有写路由：POST/PUT/… 与不存在的路径同一种结果（不是 405，契约里没有这个码）。
        return Err(ApiError::not_found("not found"));
    }
    let Some(rest) = path.strip_prefix("/v1") else {
        return Err(ApiError::not_found("not found"));
    };
    if !rest.starts_with('/') {
        return Err(ApiError::not_found("not found"));
    }

    let mut p = Params::parse(query)?;
    let out = match rest {
        "/ping" => Route::Ping,
        "/whoami" => Route::Whoami,
        "/query/tasks" => {
            let include_archived = match p.take("includeArchived")? {
                None => false,
                Some(v) => parse_bool("includeArchived", &v)?,
            };
            Route::QueryTasks { include_archived }
        }
        "/query/blocks" => {
            let (from, to) = take_range(&mut p)?;
            Route::QueryBlocks { from, to }
        }
        "/query/sequences" => {
            let (from, to) = take_range(&mut p)?;
            Route::QuerySequences { from, to }
        }
        "/query/week" => Route::QueryWeek { week_start: take_week_start(&mut p)? },
        "/query/week-summary" => {
            Route::QueryWeekSummary { week_start: take_week_start(&mut p)? }
        }
        "/query/categories" => Route::QueryCategories,
        "/query/events" => {
            let (from, to) = take_range(&mut p)?;
            let block_id = match p.take("blockId")? {
                None => None,
                Some(v) => Some(check_id("blockId", &v)?),
            };
            Route::QueryEvents { from, to, block_id }
        }
        "/audit" => {
            // round99：`batchId` / `from` / `to` 都可选；区间上限沿用 63 天
            let batch_id = match p.take("batchId")? {
                None => None,
                Some(v) => Some(check_id("batchId", &v)?),
            };
            let from = match p.take("from")? {
                None => None,
                Some(v) => Some(
                    v.trim()
                        .parse::<i64>()
                        .map_err(|_| ApiError::invalid("`from` must be an integer"))?,
                ),
            };
            let to = match p.take("to")? {
                None => None,
                Some(v) => Some(
                    v.trim()
                        .parse::<i64>()
                        .map_err(|_| ApiError::invalid("`to` must be an integer"))?,
                ),
            };
            if let (Some(f), Some(t)) = (from, to) {
                if t <= f {
                    return Err(ApiError::invalid("`to` must be greater than `from`"));
                }
                if t - f > MAX_RANGE_SECONDS {
                    return Err(ApiError::invalid("range is too large (max 63 days)"));
                }
            }
            Route::Audit { batch_id, from, to }
        }
        "/query/templates" => Route::QueryTemplates,
        "/query/repeats" => {
            let task_id = match p.take("taskId")? {
                None => None,
                Some(v) => Some(check_id("taskId", &v)?),
            };
            Route::QueryRepeats { task_id }
        }
        _ => return Err(ApiError::not_found("not found")),
    };
    p.finish()?;
    Ok(out)
}

// ---------------------------------------------------------------- 参数工具

fn take_range(p: &mut Params) -> Result<(i64, i64), ApiError> {
    let from = take_int(p, "from")?;
    let to = take_int(p, "to")?;
    if to <= from {
        return Err(ApiError::invalid("`to` must be greater than `from`"));
    }
    let span = to
        .checked_sub(from)
        .ok_or_else(|| ApiError::invalid("range is too large"))?;
    if span > MAX_RANGE_SECONDS {
        return Err(ApiError::invalid("range is too large (max 63 days)"));
    }
    Ok((from, to))
}

fn take_week_start(p: &mut Params) -> Result<i64, ApiError> {
    let week_start = take_int(p, "weekStart")?;
    // 必须是**本机周一 00:00**（契约与 SKILL 都这么写；`/query/week` 与 `/query/week-summary`
    // 内部都用 `local_day_start` 对齐，不校验的话同一个值会得到两个窗口）。
    week_start
        .checked_add(WEEK_SECONDS)
        .ok_or_else(|| ApiError::invalid("weekStart is out of range"))?;
    let day = crate::sanity::local_day_start(week_start);
    if crate::sanity::week_start_of(day) != week_start {
        return Err(ApiError::invalid("`weekStart` must be Monday 00:00 (local time)"));
    }
    Ok(week_start)
}

fn take_int(p: &mut Params, name: &str) -> Result<i64, ApiError> {
    let raw = p
        .take(name)?
        .ok_or_else(|| ApiError::invalid(format!("`{name}` is required")))?;
    raw.trim()
        .parse::<i64>()
        .map_err(|_| ApiError::invalid(format!("`{name}` must be an integer")))
}

fn parse_bool(name: &str, raw: &str) -> Result<bool, ApiError> {
    match raw.trim() {
        "1" | "true" => Ok(true),
        "0" | "false" => Ok(false),
        _ => Err(ApiError::invalid(format!("`{name}` must be 0/1 or true/false"))),
    }
}

/// 外部 id（UUID / 分类名）：非空、≤ 64 字符、不含控制字符。
fn check_id(name: &str, raw: &str) -> Result<String, ApiError> {
    let v = raw.trim();
    if v.is_empty() || v.chars().count() > 64 || v.chars().any(char::is_control) {
        return Err(ApiError::invalid(format!("`{name}` is invalid")));
    }
    Ok(v.to_string())
}

/// 查询串：拆成键值对，**保留次序**（`take` 一次取一个，重复即 422）。
struct Params(Vec<(String, String)>);

impl Params {
    fn parse(query: &str) -> Result<Self, ApiError> {
        if query.is_empty() {
            return Ok(Self(Vec::new()));
        }
        let mut out = Vec::new();
        for kv in query.split('&') {
            if kv.is_empty() {
                continue; // 容忍结尾多一个 `&`
            }
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            let k = pct_decode(k).ok_or_else(|| ApiError::invalid("bad query encoding"))?;
            let v = pct_decode(v).ok_or_else(|| ApiError::invalid("bad query encoding"))?;
            if k.is_empty() {
                return Err(ApiError::invalid("empty query key"));
            }
            out.push((k, v));
        }
        Ok(Self(out))
    }

    fn take(&mut self, name: &str) -> Result<Option<String>, ApiError> {
        let mut found: Option<String> = None;
        let mut i = 0;
        while i < self.0.len() {
            if self.0[i].0 == name {
                let (_, v) = self.0.remove(i);
                if found.is_some() {
                    return Err(ApiError::invalid(format!("duplicate query param: `{name}`")));
                }
                found = Some(v);
            } else {
                i += 1;
            }
        }
        Ok(found)
    }

    fn finish(self) -> Result<(), ApiError> {
        match self.0.first() {
            Some((k, _)) => Err(ApiError::invalid(format!("unknown query param: `{k}`"))),
            None => Ok(()),
        }
    }
}

/// 最小 percent-decode（`%XX` + `+` = 空格）；非法 `%` 返回 None。
fn pct_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                if i + 2 >= bytes.len() {
                    return None;
                }
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

// ---------------------------------------------------------------- round99：写路由（POST）
//
// 为什么与读路由分开：写要**请求体**（`route()` 的签名里没有），而且写端点的形状更严
// （未知字段 / 缺字段 / 带 query 参数一律 422）。读路由的 11 条测试因此不用跟着改。

/// 契约 `limits.maxBodyBytes`
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

/// **机器可查的写路由清单**（与 `write_call` 的 match 一一对应；C18 把它与契约逐条对）。
///
/// 为什么单独列一份：`write_call` 用段匹配（`["tasks", id, "update"]`），正则抽不出来；
/// 这份清单 + 下面那条单测（每条路径用样本 id 都能进到路由）就是它的「唯一真相」。
#[allow(dead_code)] // 机器可查清单：`tools/external/contract-check.mjs`（C18）从源码里读它
pub const WRITE_PATHS: &[&str] = &[
    "/plan/apply",
    "/tasks",
    "/tasks/reorder",
    "/tasks/{id}/update",
    "/tasks/{id}/rename",
    "/tasks/{id}/delete",
    "/tasks/{id}/archive",
    "/blocks",
    "/blocks/copy",
    "/blocks/move",
    "/blocks/layer",
    "/blocks/delete",
    "/blocks/mark",
    "/blocks/{id}/update",
    "/blocks/{id}/delete",
    "/blocks/{id}/done",
    "/blocks/{id}/missed",
    "/blocks/{id}/postpone",
    "/sequences",
    "/sequences/link",
    "/sequences/{id}/delete",
    "/sequences/{sequenceId}/members/{blockId}/remove",
];

/// 严格 JSON body：空体 = `{}`（无参端点）；坏 JSON / 非对象 → 422；收尾时未知字段 → 422。
struct Body {
    obj: Map<String, Value>,
}

impl Body {
    fn parse(raw: &[u8]) -> Result<Self, ApiError> {
        if raw.len() > MAX_BODY_BYTES {
            return Err(ApiError::too_large());
        }
        let value: Value = if raw.iter().all(u8::is_ascii_whitespace) {
            Value::Object(Map::new())
        } else {
            serde_json::from_slice(raw).map_err(|_| ApiError::invalid("body must be valid JSON"))?
        };
        match value {
            Value::Object(obj) => Ok(Self { obj }),
            _ => Err(ApiError::invalid("body must be a JSON object")),
        }
    }

    fn take(&mut self, key: &str) -> Option<Value> {
        self.obj.remove(key)
    }

    fn req_str(&mut self, key: &str) -> Result<String, ApiError> {
        match self.take(key) {
            Some(Value::String(s)) => Ok(s),
            Some(_) => Err(ApiError::invalid(format!("{key} must be a string"))),
            None => Err(ApiError::invalid(format!("missing {key}"))),
        }
    }

    fn opt_str(&mut self, key: &str) -> Result<Option<String>, ApiError> {
        match self.take(key) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s)),
            Some(_) => Err(ApiError::invalid(format!("{key} must be a string"))),
        }
    }

    /// `string | null`：缺省 = `None`，`null` = `Some(None)`，字符串 = `Some(Some(s))`。
    fn opt_nullable_str(&mut self, key: &str) -> Result<Option<Option<String>>, ApiError> {
        match self.take(key) {
            None => Ok(None),
            Some(Value::Null) => Ok(Some(None)),
            Some(Value::String(s)) => Ok(Some(Some(s))),
            Some(_) => Err(ApiError::invalid(format!("{key} must be a string or null"))),
        }
    }

    fn req_i64(&mut self, key: &str) -> Result<i64, ApiError> {
        match self.take(key) {
            Some(Value::Number(n)) => n
                .as_i64()
                .ok_or_else(|| ApiError::invalid(format!("{key} must be an integer"))),
            Some(_) => Err(ApiError::invalid(format!("{key} must be an integer"))),
            None => Err(ApiError::invalid(format!("missing {key}"))),
        }
    }

    fn opt_i64(&mut self, key: &str) -> Result<Option<i64>, ApiError> {
        match self.take(key) {
            None => Ok(None),
            Some(Value::Number(n)) => n
                .as_i64()
                .map(Some)
                .ok_or_else(|| ApiError::invalid(format!("{key} must be an integer"))),
            Some(_) => Err(ApiError::invalid(format!("{key} must be an integer"))),
        }
    }

    fn req_bool(&mut self, key: &str) -> Result<bool, ApiError> {
        match self.take(key) {
            Some(Value::Bool(b)) => Ok(b),
            Some(_) => Err(ApiError::invalid(format!("{key} must be a boolean"))),
            None => Err(ApiError::invalid(format!("missing {key}"))),
        }
    }

    fn req_str_array(&mut self, key: &str) -> Result<Vec<String>, ApiError> {
        match self.take(key) {
            Some(Value::Array(items)) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        Value::String(s) => out.push(s),
                        _ => {
                            return Err(ApiError::invalid(format!("{key} must be an array of strings")))
                        }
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

    fn req_moves(&mut self, key: &str) -> Result<Vec<(String, i64)>, ApiError> {
        match self.take(key) {
            Some(Value::Array(items)) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    let obj = item
                        .as_object()
                        .ok_or_else(|| ApiError::invalid("each move must be an object"))?;
                    let id = obj
                        .get("id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ApiError::invalid("missing id"))?;
                    let start = obj
                        .get("startAt")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| ApiError::invalid("missing startAt"))?;
                    for k in obj.keys() {
                        if !matches!(k.as_str(), "id" | "startAt") {
                            return Err(ApiError::invalid(format!("unknown field: {k}")));
                        }
                    }
                    out.push((check_id("id", id)?, start));
                }
                if out.is_empty() {
                    return Err(ApiError::invalid("moves must not be empty"));
                }
                Ok(out)
            }
            Some(_) => Err(ApiError::invalid("moves must be an array")),
            None => Err(ApiError::invalid("missing moves")),
        }
    }

    fn finish(self) -> Result<(), ApiError> {
        match self.obj.keys().next() {
            Some(k) => Err(ApiError::invalid(format!("unknown field: {k}"))),
            None => Ok(()),
        }
    }
}

/// 把一个 POST 请求解析成 `WriteCall`（**严格**：未知字段 / 缺字段 / 带 query 一律 422）。
pub fn write_call(method: &str, target: &str, body: &[u8]) -> Result<WriteCall, ApiError> {
    if target.len() > MAX_TARGET_CHARS {
        return Err(ApiError::invalid("request target too long"));
    }
    if method != "POST" {
        // 契约里没有 405；POST 以外的写方法 = 路径不存在
        return Err(ApiError::not_found("not found"));
    }
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };
    if !query.is_empty() {
        return Err(ApiError::invalid("query params are not allowed on write endpoints"));
    }
    let Some(rest) = path.strip_prefix("/v1/") else {
        return Err(ApiError::not_found("not found"));
    };
    if rest.is_empty() || rest.ends_with('/') {
        return Err(ApiError::not_found("not found"));
    }
    let segs: Vec<&str> = rest.split('/').collect();
    let mut b = Body::parse(body)?;

    let call = match segs.as_slice() {
        ["plan", "apply"] => {
            let dry_run = b.req_bool("dryRun")?;
            let expected_version = b.opt_i64("expectedVersion")?;
            let steps_value = b
                .take("steps")
                .ok_or_else(|| ApiError::invalid("missing steps"))?;
            let steps = crate::api::plan::parse_steps(&steps_value)?;
            b.finish()?;
            return Ok(WriteCall::ApplyPlan { dry_run, expected_version, steps });
        }
        ["tasks"] => WriteCall::CreateTask {
            title: b.req_str("title")?,
            category: b.opt_nullable_str("category")?.unwrap_or(None),
        },
        ["tasks", "reorder"] => WriteCall::ReorderTasks { ids: b.req_str_array("ids")? },
        ["tasks", id, "update"] => WriteCall::UpdateTask {
            id: check_id("id", id)?,
            title: b.opt_str("title")?,
            category: b.opt_nullable_str("category")?,
            estimated_minutes: b.opt_i64("estimatedMinutes")?,
        },
        ["tasks", id, "rename"] => WriteCall::RenameTask {
            id: check_id("id", id)?,
            title: b.req_str("title")?,
        },
        ["tasks", id, "delete"] => WriteCall::DeleteTask { id: check_id("id", id)? },
        ["tasks", id, "archive"] => WriteCall::ArchiveTask { id: check_id("id", id)? },
        ["blocks"] => WriteCall::CreateBlock {
            task_id: check_id("taskId", &b.req_str("taskId")?)?,
            start_at: b.req_i64("startAt")?,
            end_at: b.req_i64("endAt")?,
            layer: b.opt_str("layer")?,
        },
        ["blocks", "copy"] => {
            let blocks = b
                .take("blocks")
                .ok_or_else(|| ApiError::invalid("missing blocks"))?;
            let specs = crate::api::write::parse_copy_specs(&blocks)?;
            b.finish()?;
            return Ok(WriteCall::CreateCopyBlocks { specs });
        }
        ["blocks", "move"] => WriteCall::MoveBlocks { moves: b.req_moves("moves")? },
        ["blocks", "layer"] => WriteCall::SetBlocksLayer {
            ids: b.req_str_array("ids")?,
            layer: b.req_str("layer")?,
        },
        ["blocks", "delete"] => WriteCall::DeleteBlocks { ids: b.req_str_array("ids")? },
        ["blocks", "mark"] => WriteCall::MarkBlocks {
            ids: b.req_str_array("ids")?,
            status: b.req_str("status")?,
        },
        ["blocks", id, "update"] => WriteCall::UpdateBlock {
            id: check_id("id", id)?,
            layer: b.opt_str("layer")?,
            start_at: b.opt_i64("startAt")?,
            end_at: b.opt_i64("endAt")?,
            // 契约：`label: string|null`；`null` = 清回默认名（空串），缺省 = 不动
            label: b.opt_nullable_str("label")?.map(|v| v.unwrap_or_default()),
        },
        ["blocks", id, "delete"] => WriteCall::DeleteBlock { id: check_id("id", id)? },
        ["blocks", id, "done"] => WriteCall::MarkBlockDone { id: check_id("id", id)? },
        ["blocks", id, "missed"] => WriteCall::MarkBlockMissed { id: check_id("id", id)? },
        ["blocks", id, "postpone"] => WriteCall::PostponeBlock {
            id: check_id("id", id)?,
            new_start_at: b.req_i64("newStartAt")?,
        },
        ["sequences"] => WriteCall::CreateSequence {
            name: b.req_str("name")?,
            block_ids: b.req_str_array("blockIds")?,
        },
        ["sequences", "link"] => WriteCall::LinkAfter {
            after_block_id: check_id("afterBlockId", &b.req_str("afterBlockId")?)?,
            block_id: check_id("blockId", &b.req_str("blockId")?)?,
            name: b.opt_str("name")?,
        },
        ["sequences", id, "delete"] => WriteCall::DeleteSequence { id: check_id("id", id)? },
        ["sequences", sid, "members", bid, "remove"] => WriteCall::RemoveSequenceMember {
            sequence_id: check_id("sequenceId", sid)?,
            block_id: check_id("blockId", bid)?,
        },
        _ => return Err(ApiError::not_found("not found")),
    };
    b.finish()?;
    Ok(call)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 本机的「2026-09-21 那一周」周一 00:00（**不能写死 UTC 值**：校验按本机时区算）。
    fn week() -> i64 {
        crate::sanity::week_start_of(crate::sanity::local_day_start(1_790_006_400))
    }

    fn err(method: &str, target: &str) -> ApiError {
        route(method, target).expect_err("这条该被拒")
    }

    /// 11 条读路由全部能解析；写路由 / 未知路径 / 非 GET → 404。
    #[test]
    fn test_v1_routes() {
        assert_eq!(route("GET", "/v1/ping").unwrap(), Route::Ping);
        assert_eq!(route("GET", "/v1/whoami").unwrap(), Route::Whoami);
        assert_eq!(
            route("GET", "/v1/query/tasks").unwrap(),
            Route::QueryTasks { include_archived: false }
        );
        assert_eq!(
            route("GET", "/v1/query/tasks?includeArchived=true").unwrap(),
            Route::QueryTasks { include_archived: true }
        );
        assert_eq!(
            route("GET", "/v1/query/blocks?from=100&to=200").unwrap(),
            Route::QueryBlocks { from: 100, to: 200 }
        );
        assert_eq!(
            route("GET", "/v1/query/sequences?from=1&to=2").unwrap(),
            Route::QuerySequences { from: 1, to: 2 }
        );
        assert_eq!(
            route("GET", &format!("/v1/query/week?weekStart={}", week())).unwrap(),
            Route::QueryWeek { week_start: week() }
        );
        assert_eq!(
            route("GET", &format!("/v1/query/week-summary?weekStart={}", week())).unwrap(),
            Route::QueryWeekSummary { week_start: week() }
        );
        assert_eq!(route("GET", "/v1/query/categories").unwrap(), Route::QueryCategories);
        assert_eq!(
            route("GET", "/v1/query/events?from=1&to=2&blockId=b%201").unwrap(),
            Route::QueryEvents { from: 1, to: 2, block_id: Some("b 1".into()) }
        );
        assert_eq!(route("GET", "/v1/query/templates").unwrap(), Route::QueryTemplates);
        assert_eq!(
            route("GET", "/v1/query/repeats").unwrap(),
            Route::QueryRepeats { task_id: None }
        );
        assert_eq!(
            route("GET", "/v1/query/repeats?taskId=t-1").unwrap(),
            Route::QueryRepeats { task_id: Some("t-1".into()) }
        );

        // v1 没有写路由：POST 与未知路径一样 404
        assert_eq!(err("POST", "/v1/blocks").code, "NOT_FOUND");
        assert_eq!(err("GET", "/v1/blocks").code, "NOT_FOUND");
        assert_eq!(err("GET", "/v1/query/nope").code, "NOT_FOUND");
        assert_eq!(err("GET", "/query/week?weekStart=1").code, "NOT_FOUND");
        assert_eq!(err("GET", "/v1/query/week/").code, "NOT_FOUND");
        assert_eq!(err("GET", "/v10/ping").code, "NOT_FOUND");
    }

    /// 区间：必填 / `to > from` / ≤63 天 / 不溢出。
    #[test]
    fn test_range_validation() {
        assert_eq!(err("GET", "/v1/query/blocks").code, "INVALID");
        assert_eq!(err("GET", "/v1/query/blocks?from=1").code, "INVALID");
        assert_eq!(err("GET", "/v1/query/blocks?from=a&to=2").code, "INVALID");
        assert_eq!(err("GET", "/v1/query/blocks?from=2&to=2").code, "INVALID");
        assert_eq!(err("GET", "/v1/query/blocks?from=2&to=1").code, "INVALID");
        // 正好 63 天：可以
        assert!(route("GET", &format!("/v1/query/blocks?from=0&to={MAX_RANGE_SECONDS}")).is_ok());
        // 63 天 + 1 秒：拒
        assert_eq!(
            err("GET", &format!("/v1/query/blocks?from=0&to={}", MAX_RANGE_SECONDS + 1)).code,
            "INVALID"
        );
        // i64 极值：不 panic，按「区间太大」拒
        assert_eq!(
            err("GET", "/v1/query/blocks?from=-9223372036854775808&to=9223372036854775807").code,
            "INVALID"
        );
        assert_eq!(err("GET", "/v1/query/sequences?from=1&to=999999999").code, "INVALID");
        assert_eq!(
            err("GET", "/v1/query/events?from=1&to=999999999").code,
            "INVALID"
        );
    }

    /// `weekStart`：必填 / 整数 / `+7 天` 不溢出。
    #[test]
    fn test_week_start_validation() {
        assert_eq!(err("GET", "/v1/query/week").code, "INVALID");
        assert_eq!(err("GET", "/v1/query/week?weekStart=abc").code, "INVALID");
        assert_eq!(
            err("GET", "/v1/query/week?weekStart=9223372036854775807").code,
            "INVALID"
        );
        assert_eq!(err("GET", "/v1/query/week-summary").code, "INVALID");
        // 不是本机周一 00:00（差 1 小时 / 差 1 天）→ 422（两个端点窗口不一致的根因）
        assert_eq!(
            err("GET", &format!("/v1/query/week?weekStart={}", week() + 3600)).code,
            "INVALID"
        );
        assert_eq!(
            err("GET", &format!("/v1/query/week-summary?weekStart={}", week() + 86_400)).code,
            "INVALID"
        );
    }

    /// 未知 / 重复 / 空参数一律 422；`includeArchived` 只认 0/1/true/false。
    #[test]
    fn test_params_strict() {
        assert_eq!(err("GET", "/v1/ping?x=1").code, "INVALID");
        assert_eq!(err("GET", "/v1/query/blocks?from=1&to=2&x=1").code, "INVALID");
        assert_eq!(err("GET", "/v1/query/blocks?from=1&from=1&to=2").code, "INVALID");
        assert_eq!(err("GET", "/v1/query/tasks?includeArchived=yes").code, "INVALID");
        assert_eq!(err("GET", "/v1/query/events?from=1&to=2&blockId=").code, "INVALID");
        assert_eq!(err("GET", "/v1/query/repeats?taskId=").code, "INVALID");
        // id 长度 / 控制字符（`check_id` 的两条分支）
        let long = "a".repeat(65);
        assert_eq!(err("GET", &format!("/v1/query/repeats?taskId={long}")).code, "INVALID");
        assert_eq!(err("GET", "/v1/query/repeats?taskId=a%00b").code, "INVALID");
        // 非法 UTF-8 的 percent 编码（`%ff`）→ 解码失败 → 422
        assert_eq!(err("GET", "/v1/query/repeats?taskId=%ff").code, "INVALID");
        assert!(route("GET", "/v1/query/tasks?includeArchived=0").is_ok());
        assert!(route("GET", "/v1/query/tasks?includeArchived=false").is_ok());
        // 结尾多余的 & 容忍
        assert!(route("GET", "/v1/query/blocks?from=1&to=2&").is_ok());
        // 非法 percent 编码
        assert_eq!(err("GET", "/v1/query/blocks?from=1&to=2&x=%zz").code, "INVALID");
    }

    /// 查询串也有长度上限（不读 body，但也不吃离谱 URL）。
    #[test]
    fn test_target_length() {
        let long = "a".repeat(MAX_TARGET_CHARS + 1);
        assert_eq!(err("GET", &format!("/v1/ping?x={long}")).code, "INVALID");
    }

    /// 错误体形状与契约一致。
    #[test]
    fn test_error_body_shape() {
        let e = ApiError::invalid("bad `to`");
        assert_eq!(e.http, 422);
        let v: serde_json::Value = serde_json::from_str(&e.body()).unwrap();
        assert_eq!(v["error"]["code"], "INVALID");
        assert_eq!(v["error"]["message"], "bad `to`");
        assert_eq!(ApiError::unauthorized().http, 401);
        assert_eq!(ApiError::forbidden("bad host").code, "SCOPE_DENIED");
        assert_eq!(ApiError::internal("boom").http, 500);
    }

    /// 去掉任意一条检查（区间 / 未知参数 / 方法 / 溢出），对应断言就会红。
    #[test]
    fn test_checks_are_not_decorative() {
        assert_eq!(err("GET", "/v1/query/blocks?from=2&to=1").code, "INVALID");
        assert_eq!(err("GET", "/v1/ping?sql=1").code, "INVALID");
        assert_eq!(err("DELETE", "/v1/ping").code, "NOT_FOUND");
        assert_eq!(err("GET", "/v1/query/week?weekStart=9223372036854775807").code, "INVALID");
    }

    /// round99：22 条写路由各解析一次（路径 / 参数形状）；写端点**不接受 query**。
    #[test]
    fn test_write_routes_parse_all_endpoints() {
        let cases: Vec<(&str, String, WriteCall)> = vec![
            (
                "/v1/tasks",
                r#"{"title":"线代","category":"学业 OS"}"#.into(),
                WriteCall::CreateTask { title: "线代".into(), category: Some("学业 OS".into()) },
            ),
            (
                "/v1/tasks/t1/update",
                r#"{"title":"改名","category":null,"estimatedMinutes":45}"#.into(),
                WriteCall::UpdateTask {
                    id: "t1".into(),
                    title: Some("改名".into()),
                    category: Some(None),
                    estimated_minutes: Some(45),
                },
            ),
            (
                "/v1/tasks/t1/rename",
                r#"{"title":"改名"}"#.into(),
                WriteCall::RenameTask { id: "t1".into(), title: "改名".into() },
            ),
            (
                "/v1/tasks/reorder",
                r#"{"ids":["t1","t2"]}"#.into(),
                WriteCall::ReorderTasks { ids: vec!["t1".into(), "t2".into()] },
            ),
            ("/v1/tasks/t1/delete", "{}".into(), WriteCall::DeleteTask { id: "t1".into() }),
            ("/v1/tasks/t1/archive", "{}".into(), WriteCall::ArchiveTask { id: "t1".into() }),
            (
                "/v1/blocks",
                r#"{"taskId":"t1","startAt":1000,"endAt":2800}"#.into(),
                WriteCall::CreateBlock {
                    task_id: "t1".into(),
                    start_at: 1_000,
                    end_at: 2_800,
                    layer: None,
                },
            ),
            (
                "/v1/blocks/move",
                r#"{"moves":[{"id":"b1","startAt":5000}]}"#.into(),
                WriteCall::MoveBlocks { moves: vec![("b1".into(), 5_000)] },
            ),
            (
                "/v1/blocks/layer",
                r#"{"ids":["b1"],"layer":"required"}"#.into(),
                WriteCall::SetBlocksLayer { ids: vec!["b1".into()], layer: "required".into() },
            ),
            ("/v1/blocks/b1/delete", "{}".into(), WriteCall::DeleteBlock { id: "b1".into() }),
            (
                "/v1/blocks/delete",
                r#"{"ids":["b1","b2"]}"#.into(),
                WriteCall::DeleteBlocks { ids: vec!["b1".into(), "b2".into()] },
            ),
            ("/v1/blocks/b1/done", "{}".into(), WriteCall::MarkBlockDone { id: "b1".into() }),
            ("/v1/blocks/b1/missed", "{}".into(), WriteCall::MarkBlockMissed { id: "b1".into() }),
            (
                "/v1/blocks/mark",
                r#"{"ids":["b1"],"status":"done"}"#.into(),
                WriteCall::MarkBlocks { ids: vec!["b1".into()], status: "done".into() },
            ),
            (
                "/v1/blocks/b1/postpone",
                r#"{"newStartAt":9000}"#.into(),
                WriteCall::PostponeBlock { id: "b1".into(), new_start_at: 9_000 },
            ),
            (
                "/v1/blocks/b1/update",
                r#"{"layer":"elastic","label":null}"#.into(),
                WriteCall::UpdateBlock {
                    id: "b1".into(),
                    layer: Some("elastic".into()),
                    start_at: None,
                    end_at: None,
                    label: Some(String::new()),
                },
            ),
            (
                "/v1/sequences",
                r#"{"name":"一环","blockIds":["b1","b2"]}"#.into(),
                WriteCall::CreateSequence { name: "一环".into(), block_ids: vec!["b1".into(), "b2".into()] },
            ),
            (
                "/v1/sequences/link",
                r#"{"afterBlockId":"b1","blockId":"b2"}"#.into(),
                WriteCall::LinkAfter {
                    after_block_id: "b1".into(),
                    block_id: "b2".into(),
                    name: None,
                },
            ),
            ("/v1/sequences/s1/delete", "{}".into(), WriteCall::DeleteSequence { id: "s1".into() }),
            (
                "/v1/sequences/s1/members/b1/remove",
                "{}".into(),
                WriteCall::RemoveSequenceMember { sequence_id: "s1".into(), block_id: "b1".into() },
            ),
        ];
        for (path, body, want) in cases {
            let got = write_call("POST", path, body.as_bytes()).unwrap_or_else(|e| panic!("{path} 解析失败：{e:?}"));
            assert_eq!(got, want, "{path}");
        }

        // 复制（块数组）与计划（steps）单独验
        let copy = write_call(
            "POST",
            "/v1/blocks/copy",
            r#"{"blocks":[{"taskId":"t1","startAt":1000,"endAt":2800}]}"#.as_bytes(),
        )
        .expect("copy 解析");
        match copy {
            WriteCall::CreateCopyBlocks { specs } => {
                assert_eq!(specs.len(), 1);
                assert_eq!(specs[0].task_id, "t1");
                assert_eq!(specs[0].layer, "suggested", "缺省层");
            }
            other => panic!("{other:?}"),
        }

        let plan = write_call(
            "POST",
            "/v1/plan/apply",
            r#"{"dryRun":true,"steps":[{"op":"createTask","title":"线代","category":"学业 OS"}]}"#.as_bytes(),
        )
        .expect("plan 解析");
        match plan {
            WriteCall::ApplyPlan { dry_run, expected_version, steps } => {
                assert!(dry_run);
                assert_eq!(expected_version, None);
                assert_eq!(steps.len(), 1);
            }
            other => panic!("{other:?}"),
        }
    }

    /// 写路由的严格性：query 参数 / 未知路径 / 非 POST / 未知字段 / 缺字段 / 坏 JSON / 超长目标。
    #[test]
    fn test_write_routes_are_strict() {
        let bad: Vec<(&str, &str, &[u8], &str)> = vec![
            ("POST", "/v1/tasks?x=1", r#"{"title":"a"}"#.as_bytes(), "INVALID"),
            ("POST", "/v1/nope", b"{}", "NOT_FOUND"),
            ("PUT", "/v1/tasks", r#"{"title":"a"}"#.as_bytes(), "NOT_FOUND"),
            ("POST", "/v1/tasks/", b"{}", "NOT_FOUND"),
            ("POST", "/v1/tasks", r#"{"title":"a","extra":1}"#.as_bytes(), "INVALID"),
            ("POST", "/v1/tasks", b"{}", "INVALID"),
            ("POST", "/v1/tasks", b"{bad", "INVALID"),
            ("POST", "/v1/tasks", r#"["x"]"#.as_bytes(), "INVALID"),
            ("POST", "/v1/blocks", r#"{"taskId":"t1","startAt":"x","endAt":2}"#.as_bytes(), "INVALID"),
            ("POST", "/v1/blocks/b1/done", r#"{"extra":1}"#.as_bytes(), "INVALID"),
            ("POST", "/v1/tasks/reorder", r#"{"ids":[]}"#.as_bytes(), "INVALID"),
        ];
        for (method, path, body, code) in bad {
            let e = write_call(method, path, body).expect_err(&format!("{method} {path} 该被拒"));
            assert_eq!(e.code, code, "{method} {path}");
        }

        // 超过 1 MiB 的 body → 413
        let big = format!("{{\"title\":\"{}\"}}", "x".repeat(MAX_BODY_BYTES));
        assert_eq!(write_call("POST", "/v1/tasks", big.as_bytes()).unwrap_err().http, 413);

        // 超长目标
        let long = format!("/v1/tasks/{}", "x".repeat(MAX_TARGET_CHARS));
        assert_eq!(write_call("POST", &long, b"{}").unwrap_err().code, "INVALID");
    }

    /// round99：`WRITE_PATHS` 里的每条都在 `write_call` 里真有路由（不是只写在清单里）。
    ///
    /// 判据：把路径参数换成 `x`、body 给 `{}` —— 路由存在的结果是 `INVALID`（422，缺字段），
    /// **不能是 `NOT_FOUND`**（那是路径不存在）。清单与 match 漂移时这里会红。
    #[test]
    fn test_every_write_path_is_routed() {
        for pattern in WRITE_PATHS {
            let path = pattern
                .replace("{sequenceId}", "s")
                .replace("{blockId}", "b")
                .replace("{id}", "x");
            if let Err(e) = write_call("POST", &format!("/v1{path}"), b"{}") {
                assert_ne!(
                    e.code, "NOT_FOUND",
                    "{pattern} 在清单里，但 write_call 没有这条路由"
                );
            }
            // `Ok` 也算「路由存在」（例如 `/tasks/x/update` 的字段全是可选）
        }
        assert_eq!(WRITE_PATHS.len(), 22, "22 条写路由（含 plan/apply）");
        // 清单外 / 版本不对 → 404
        assert_eq!(write_call("POST", "/v1/nope", b"{}").unwrap_err().code, "NOT_FOUND");
    }
}
