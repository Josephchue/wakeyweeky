//! round98（外部协同 v1）：**传输层 + 请求处理**（tiny_http）。
//!
//! 结构（为了可测，传输与业务分开）：
//! - `respond()`：纯请求处理（鉴权链 → 路由 → 读 → JSON），只依赖 `Mutex<Connection>` + 端口；
//!   集成测试直接喂它，不需要 `AppHandle`（本机 `MockRuntime` 不可用，见 `commands/history.rs` 的注释）。
//! - `start()`：绑端口 + 起线程 + 关停手柄；线程只做「读请求 → 调 handler → 写响应」。
//! - 生产环境的 handler 由 `api::sync` 提供（每次请求 `app.state::<AppState>()` 拿库）。
//!
//! 安全口径：只绑 `127.0.0.1`；`Host` 白名单 + 拒 `Origin` + Bearer（详见 `auth.rs`）；
//! 请求目标长度 / 查询区间 / events 条数上限在 `router.rs`。本批只读，不碰 `record`。

use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use rusqlite::Connection;
use tiny_http::{Header, Response, StatusCode};

use crate::api::auth;
use crate::api::query;
use crate::api::router::{self, ApiError, Route};

/// 请求里我们需要的头（其余忽略）。
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ReqHeaders {
    pub host: Option<String>,
    pub origin: Option<String>,
    pub authorization: Option<String>,
    /// round99：`Idempotency-Key`（只对写生效；≤128 可见 ASCII）
    pub idempotency_key: Option<String>,
}

/// 一个响应：状态码 + body + 可选的关联 id（500 时给）。
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub status: u16,
    pub body: String,
    pub correlation: Option<String>,
    /// 429 时带 `Retry-After`（秒）
    pub retry_after: Option<u32>,
}

impl Reply {
    fn json(status: u16, body: String) -> Self {
        Self { status, body, correlation: None, retry_after: None }
    }

    /// 带 `Retry-After` 的响应（429 用；契约 `errors.BUSY`）。
    fn with_retry_after(e: &ApiError, secs: u32) -> Self {
        Self { status: e.http, body: e.body(), correlation: None, retry_after: Some(secs) }
    }

    fn from_error(e: &ApiError) -> Self {
        Self::json(e.http, e.body())
    }

    /// 500：对外只说 `unexpected failure`（契约口径）；细节已 eprintln，另给 8 位关联 id。
    pub(crate) fn internal(what: &str) -> Self {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let id = id[..8].to_string();
        eprintln!("[api] {what}（correlation={id}）");
        Self {
            status: 500,
            body: ApiError::internal("unexpected failure").body(),
            correlation: Some(id),
            retry_after: None,
        }
    }
}

/// 生产环境注入的「写执行器」：排队 + 执行 + 推送（在 `api::sync` 里构造）。
///
/// 为什么把「取 AppHandle / 队列」做成**注入**而不是让 `respond` 自己持有：
/// 本仓的 **lib 测试**不能链 tauri 的 dialog/menu 代码（本机 `comctl32.dll` 是 v5.82，
/// 会 `STATUS_ENTRYPOINT_NOT_FOUND` 起不来）—— 而 `respond` 是被测试**直接调**的。
/// 一旦 `respond` 里调 `AppHandle::state()`，测试 exe 就会把 `tauri-runtime-wry` 的对话框代码拉进来。
/// 注入之后：测试走就地执行、生产走队列，两边共用同一段「执行 + 响应」逻辑。
pub type RunWrite = dyn Fn(
        &crate::api::write::WriteCall,
        &crate::db::ApiToken,
        &str,
        &str,
        &[u8],
        Option<&str>,
        &str,
    ) -> Reply
    + Send
    + Sync;

pub struct RespondCtx<'a> {
    pub state: &'a crate::AppState,
    pub port: u16,
    /// 生产环境的写执行器（排队 + 推送）；测试为 None（就地执行、不推送）
    pub runner: Option<&'a RunWrite>,
    /// EX-1：网关读专用只读连接；None = 读主连接（测试 / 还没开）
    pub read_only: Option<&'a Mutex<Connection>>,
}

impl<'a> RespondCtx<'a> {
    /// 测试与「只读 / 不推送」场景的便捷构造（生产走 `api::sync` 里的 runner）。
    #[cfg(test)]
    pub fn new(state: &'a crate::AppState, port: u16) -> Self {
        Self { state, port, runner: None, read_only: None }
    }
}

/// **纯请求处理**：鉴权链 → 路由 → 读 / 写 → JSON。
///
/// 顺序按契约：Host → Origin → token → 路由 / 参数 → 执行。
/// （参数校验放在鉴权之后：未授权的调用者不该拿到「这个路由存在」的信息。）
pub fn respond(
    ctx: &RespondCtx,
    method: &str,
    target: &str,
    headers: &ReqHeaders,
    body: &[u8],
) -> Reply {
    // ① Host 白名单（防 DNS rebinding）
    match headers.host.as_deref() {
        Some(host) if auth::host_ok(host, ctx.port) => {}
        _ => {
            return Reply::from_error(&ApiError::forbidden(format!(
                "bad host (expected 127.0.0.1:{} or localhost:{})",
                ctx.port, ctx.port
            )))
        }
    }
    // ② 浏览器跨站请求：带 Origin 一律拒
    if !auth::origin_ok(headers.origin.as_deref()) {
        return Reply::from_error(&ApiError::forbidden("browser origin is not allowed"));
    }

    // ③ token：round99（D7=A）—— 多行表现查 + 常量时间逐条比对；命中后顺手记一次 `last_used`（60s 节流）。
    //    每个请求现查表：吊销 / 新建下一条就生效（不用重启网关）。
    let conn = match ctx.state.db.lock() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[api] 数据库锁中毒：{e}");
            return Reply::internal("db lock poisoned");
        }
    };
    let tokens = match crate::db::active_api_tokens(&conn) {
        Ok(rows) => rows,
        Err(e) => {
            eprintln!("[api] 读 token 表失败：{e}");
            return Reply::internal("read tokens failed");
        }
    };
    let Some(identity) = auth::identify(&tokens, headers.authorization.as_deref()) else {
        return Reply::from_error(&ApiError::unauthorized());
    };
    // 失败只记日志（"用过了" 记不上不该让请求失败）
    if let Err(e) = crate::db::touch_api_token(
        &conn,
        &identity.id,
        crate::db::now(),
        crate::api::tokens::LAST_USED_GAP_SECS,
    ) {
        eprintln!("[api] touch token 失败（忽略）：{e}");
    }
    // 只读请求优先走独立的只读连接（EX-1：慢读不占界面 / 写的锁）
    let identity = identity.clone();
    drop(conn);

    // ④ GET：路由 / 参数 → 读
    if method == "GET" {
        let route = match router::route(method, target) {
            Ok(r) => r,
            Err(e) => return Reply::from_error(&e),
        };
        let read_guard = match ctx.read_only {
            Some(ro) => ro.lock().map_err(|e| e.to_string()),
            None => ctx.state.db.lock().map_err(|e| e.to_string()),
        };
        let conn = match read_guard {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[api] 数据库锁中毒：{e}");
                return Reply::internal("db lock poisoned");
            }
        };
        begin_read();
        let out: Result<serde_json::Value, ApiError> = match route {
            Route::Ping => query::ping(&conn, ctx.port, &identity),
            Route::Whoami => query::whoami(&conn, &identity),
            Route::QueryTasks { include_archived } => {
                query::tasks(&conn, include_archived).and_then(to_value)
            }
            Route::QueryBlocks { from, to } => query::blocks(&conn, from, to).and_then(to_value),
            Route::QuerySequences { from, to } => {
                query::sequences(&conn, from, to).and_then(to_value)
            }
            Route::QueryWeek { week_start } => query::week(&conn, week_start).and_then(to_value),
            Route::QueryWeekSummary { week_start } => {
                query::week_summary(&conn, week_start).and_then(to_value)
            }
            Route::QueryCategories => query::categories(&conn).and_then(to_value),
            Route::QueryEvents { from, to, block_id } => {
                query::events(&conn, from, to, block_id.as_deref()).and_then(to_value)
            }
            Route::QueryTemplates => query::templates(&conn).and_then(to_value),
            Route::QueryRepeats { task_id } => {
                query::repeats(&conn, task_id.as_deref()).and_then(to_value)
            }
            Route::Audit { batch_id, from, to } => {
                crate::api::audit::entries(&conn, batch_id.as_deref(), from, to).and_then(to_value)
            }
        };
        end_read();
        return match out {
            Ok(v) => Reply::json(200, v.to_string()),
            Err(e) if e.http >= 500 => Reply::internal(&e.message),
            Err(e) => Reply::from_error(&e),
        };
    }

    // ⑤ POST：写路由 → 幂等 → 队列 → 撤销 → 推送
    let call = match router::write_call(method, target, body) {
        Ok(c) => c,
        Err(e) => return Reply::from_error(&e),
    };
    let batch_id = uuid::Uuid::new_v4().simple().to_string();
    let idem = headers.idempotency_key.clone();

    match ctx.runner {
        Some(run) => run(&call, &identity, method, target, body, idem.as_deref(), &batch_id),
        None => inline_write(ctx.state, &identity, method, target, body, idem.as_deref(), &call, &batch_id),
    }
}

/// 无队列时的就地执行（测试 / 无 AppHandle 场景）：不推送、不排队。
#[allow(clippy::too_many_arguments)] // 内部函数：参数与 HTTP 请求一一对应，拆结构体反而更难读
fn inline_write(
    state: &crate::AppState,
    identity: &crate::db::ApiToken,
    method: &str,
    target: &str,
    body: &[u8],
    idem: Option<&str>,
    call: &crate::api::write::WriteCall,
    batch_id: &str,
) -> Reply {
    let result = crate::api::write::execute_request(
        state,
        Some(identity),
        method,
        target,
        body,
        idem,
        call,
        batch_id,
        crate::db::now(),
    );
    write_reply(result)
}

/// `execute_request` 的结果 → HTTP 响应（生产 runner 与就地执行共用；生产在 runner 里另行推送）。
pub fn write_reply(result: Result<crate::api::write::WriteReply, ApiError>) -> Reply {
    match result {
        Ok(crate::api::write::WriteReply::Fresh(out)) => Reply::json(200, out.body.to_string()),
        Ok(crate::api::write::WriteReply::Replayed { status, body }) => Reply::json(status, body),
        Err(e) if e.http >= 500 => Reply::internal(&e.message),
        Err(e) => Reply::from_error(&e),
    }
}

/// 网关没跑写队列时的响应（正常不会发生：写在网关里才有意义）。
pub(crate) fn queue_missing_reply() -> Reply {
    Reply::internal("write queue is not running")
}

/// 队列失败 → 契约里的响应（429 带 `Retry-After: 1`；其余 500）。
pub(crate) fn queue_error_reply(e: crate::api::queue::QueueError) -> Reply {
    use crate::api::queue::QueueError;
    match e {
        QueueError::Busy => Reply::with_retry_after(&ApiError::busy(), 1),
        QueueError::Timeout => Reply::internal("write queue timed out"),
        QueueError::Stopped => Reply::internal("write queue is stopped"),
        QueueError::Panicked => Reply::internal("write worker panicked"),
    }
}

fn to_value<T: serde::Serialize>(v: T) -> Result<serde_json::Value, ApiError> {
    serde_json::to_value(&v).map_err(|e| {
        eprintln!("[api] 序列化失败：{e}");
        ApiError::internal("serialize failed")
    })
}

// ---------------------------------------------------------------- 传输层

// ---------------------------------------------------------------- EX-1：独立只读连接 + 15s 中断

/// 网关读的超时（契约 `limits.requestTimeoutMs`）
pub const READ_TIMEOUT_SECS: i64 = 15;
/// 当前读的截止时刻（Unix 秒；0 = 没有截止）。只有网关读会设它 ——
/// 读走**独立只读连接**，所以这个开关不会误伤界面的写。
static READ_DEADLINE: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// 开一条**只读**连接（EX-1）：不占 `AppState.db` 的锁，慢读不挡界面 / 写；
/// 每条语句都受 15s 截止约束（`progress_handler` 每 10k 条 VM 指令问一次）。
pub fn open_read_only(path: &std::path::Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("open read-only failed: {e}"))?;
    if let Err(e) = conn.pragma_update(None, "query_only", true) {
        eprintln!("[api] 只读连接设 query_only 失败（忽略）：{e}");
    }
    if let Err(e) = conn.busy_timeout(std::time::Duration::from_secs(5)) {
        eprintln!("[api] 只读连接设 busy_timeout 失败（忽略）：{e}");
    }
    conn.progress_handler(10_000, Some(|| {
        let deadline = READ_DEADLINE.load(std::sync::atomic::Ordering::Relaxed);
        deadline != 0 && chrono::Utc::now().timestamp() >= deadline
    }))
    .map_err(|e| format!("progress handler failed: {e}"))?;
    Ok(conn)
}

/// 开始一次网关读：设 15s 截止。
fn begin_read() {
    READ_DEADLINE.store(
        chrono::Utc::now().timestamp() + READ_TIMEOUT_SECS,
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// 结束一次网关读：撤掉截止（否则下一次用户操作触发的慢语句也会被误杀 —— 虽然只读连接不跑写，防御仍必要）。
fn end_read() {
    READ_DEADLINE.store(0, std::sync::atomic::Ordering::Relaxed);
}

/// 网关 handler：方法 / 目标 / 头 / **请求体** → 响应（round99 写端点要 body）。
pub type Handler = Arc<dyn Fn(&str, &str, &ReqHeaders, &[u8]) -> Reply + Send + Sync>;

/// 当前监听（`None` = 没在听）。由 `api::sync` 持有；`Running::stop` 会 join 线程。
#[derive(Default)]
pub struct Control {
    pub running: Option<Running>,
}

/// 一个正在跑的网关（关停需要它）。
pub struct Running {
    pub port: u16,
    server: Arc<tiny_http::Server>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl Running {
    /// 优雅关停：先置停止位，再 `unblock` 唤醒阻塞的 `recv`，最后 join。
    /// `Server` 随 `self` 一起析构 → 监听端口立即释放。
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.server.unblock();
        if let Some(join) = self.join.take() {
            if join.join().is_err() {
                eprintln!("[api] 网关线程 panic（已忽略）");
            }
        }
    }
}

/// 绑定 `127.0.0.1:<preferred>`；被占则改用系统分配端口（`0`）。
fn bind(preferred: u16) -> Result<tiny_http::Server, String> {
    match tiny_http::Server::http(("127.0.0.1", preferred)) {
        Ok(s) => Ok(s),
        Err(e) => {
            eprintln!("[api] 端口 {preferred} 绑定失败（{e}）；改用系统分配端口");
            tiny_http::Server::http(("127.0.0.1", 0)).map_err(|e| format!("bind failed: {e}"))
        }
    }
}

/// 起一个网关：`make(actual_port)` 拿到「知道真实端口」的 handler 再起线程。
///
/// 为什么 handler 要在绑定之后造：`Host` 白名单必须匹配**实际**端口
/// （固定端口被占回落时，请求里的 Host 是实际端口，不是设置里的期望端口）。
pub fn start(preferred: u16, make: impl FnOnce(u16) -> Handler) -> Result<Running, String> {
    let server = bind(preferred)?;
    let port = server
        .server_addr()
        .to_ip()
        .map(|a| a.port())
        .ok_or_else(|| "bound endpoint is not an IP socket".to_string())?;
    let server = Arc::new(server);
    let stop = Arc::new(AtomicBool::new(false));
    let handler = make(port);

    let srv = Arc::clone(&server);
    let flag = Arc::clone(&stop);
    let join = std::thread::Builder::new()
        .name("ww-api".into())
        .spawn(move || {
            for mut req in srv.incoming_requests() {
                if flag.load(Ordering::SeqCst) {
                    break;
                }
                let method = req.method().as_str().to_string();
                let target = req.url().to_string();
                let headers = extract_headers(&req);
                // 请求体：① 先看 `Content-Length`（超了就立刻 413，不必读 1 MiB）；
                // ② 再真读，最多 1 MiB + 1 字节（读多一个字节 = 能判「超了」）。契约 413。
                let declared = req
                    .headers()
                    .iter()
                    .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("content-length"))
                    .and_then(|h| h.value.as_str().trim().parse::<usize>().ok());
                let over_declared = declared
                    .map(|n| n > crate::api::router::MAX_BODY_BYTES)
                    .unwrap_or(false);
                let mut body = Vec::new();
                if !over_declared {
                    let mut reader =
                        req.as_reader().take((crate::api::router::MAX_BODY_BYTES as u64) + 1);
                    if let Err(e) = reader.read_to_end(&mut body) {
                        eprintln!("[api] 读请求体失败：{e}");
                    }
                }
                let reply = if over_declared || body.len() > crate::api::router::MAX_BODY_BYTES {
                    Reply::from_error(&ApiError::too_large())
                } else {
                    handler(&method, &target, &headers, &body)
                };
                let mut resp = Response::from_data(reply.body.into_bytes())
                    .with_status_code(StatusCode(reply.status));
                if let Ok(h) =
                    Header::from_bytes(&b"Content-Type"[..], &b"application/json; charset=utf-8"[..])
                {
                    resp.add_header(h);
                }
                if let Some(id) = reply.correlation {
                    if let Ok(h) = Header::from_bytes(&b"X-Correlation-Id"[..], id.as_bytes()) {
                        resp.add_header(h);
                    }
                }
                if let Some(secs) = reply.retry_after {
                    if let Ok(h) = Header::from_bytes(&b"Retry-After"[..], secs.to_string().as_bytes())
                    {
                        resp.add_header(h);
                    }
                }
                let _ = req.respond(resp);
            }
        })
        .map_err(|e| format!("spawn gateway thread failed: {e}"))?;

    Ok(Running { port, server, stop, join: Some(join) })
}

fn extract_headers(req: &tiny_http::Request) -> ReqHeaders {
    let mut h = ReqHeaders::default();
    for header in req.headers() {
        let name = header.field.as_str().as_str().to_ascii_lowercase();
        let value = header.value.as_str().to_string();
        match name.as_str() {
            "host" => h.host = Some(value),
            "origin" => h.origin = Some(value),
            "authorization" => h.authorization = Some(value),
            "idempotency-key" => h.idempotency_key = Some(value),
            _ => {}
        }
    }
    h
}

/// 集成测试用的极简 HTTP 客户端（不引依赖）：一次请求 → (状态码, body)。
#[cfg(test)]
fn http_once(
    port: u16,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (u16, String) {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("连不上网关");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let mut req = format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    req.push_str("\r\n");
    req.push_str(body);
    stream.write_all(req.as_bytes()).expect("写请求失败");

    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("读响应失败");
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((raw.as_str(), ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    (status, body.to_string())
}

/// 同 `http_once`，但**显式声明** Content-Length（测 413：声明超 1 MiB、只发小 body）。
#[cfg(test)]
fn http_once_with_length(
    port: u16,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &str,
    length: usize,
) -> (u16, String) {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("连不上网关");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let mut req = format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!("Content-Length: {length}\r\n"));
    req.push_str("\r\n");
    req.push_str(body);
    stream.write_all(req.as_bytes()).expect("写请求失败");

    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("读响应失败");
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((raw.as_str(), ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    (status, body.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::history::History;
    use crate::db;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn scope(cats: &[&str], allow_new: bool, allow_uncat: bool) -> db::ApiTokenScope {
        db::ApiTokenScope {
            write_categories: cats.iter().map(|c| c.to_string()).collect(),
            allow_new_category: allow_new,
            allow_uncategorized: allow_uncat,
        }
    }

    /// 一个带任务 / 块的测试状态 + 一条有效 token（round99：token 在 `api_tokens` 表里）。
    fn test_state() -> Arc<crate::AppState> {
        let conn = db::test_conn();
        db::insert_api_token(&conn, "t-test", "测试", TOKEN, &scope(&[], false, false), 1_000).unwrap();
        let t = db::create_task(&conn, "线代", Some("学业 OS")).unwrap();
        db::create_block(&conn, &t.id, 1_790_006_400 + 3600, 1_790_006_400 + 7200).unwrap();
        Arc::new(crate::AppState {
            db: Mutex::new(conn),
            history: Mutex::new(History::default()),
        })
    }

    fn auth_header() -> String {
        format!("Bearer {TOKEN}")
    }

    /// 本机的「2026-09-21 那一周」周一 00:00（路由按本机时区校验）
    fn week() -> i64 {
        crate::sanity::week_start_of(crate::sanity::local_day_start(1_790_006_400))
    }

    /// 直接喂 `respond`（不起 TCP）：测试路径没有 AppHandle / 队列 → 就地执行。
    fn call(state: &crate::AppState, method: &str, target: &str, h: &ReqHeaders, body: &[u8]) -> Reply {
        respond(&RespondCtx::new(state, 39123), method, target, h, body)
    }

    /// respond：三条鉴权全部能被证红；正确 token 才能读到。
    #[test]
    fn test_respond_auth_chain() {
        let state = test_state();
        let h = ReqHeaders {
            host: Some("127.0.0.1:39123".into()),
            ..Default::default()
        };
        let r = call(&state, "GET", "/v1/ping", &h, b"");
        assert_eq!(r.status, 401, "没 token 必须 401");

        let bad_token = ReqHeaders { authorization: Some("Bearer nope".into()), ..h.clone() };
        assert_eq!(call(&state, "GET", "/v1/ping", &bad_token, b"").status, 401);

        let bad_host = ReqHeaders {
            host: Some("evil.example:39123".into()),
            authorization: Some(auth_header()),
            ..Default::default()
        };
        assert_eq!(call(&state, "GET", "/v1/ping", &bad_host, b"").status, 403);

        let browser = ReqHeaders {
            origin: Some("http://127.0.0.1:39123".into()),
            authorization: Some(auth_header()),
            ..h.clone()
        };
        assert_eq!(call(&state, "GET", "/v1/ping", &browser, b"").status, 403);

        let ok = ReqHeaders { authorization: Some(auth_header()), ..h };
        let r = call(&state, "GET", "/v1/ping", &ok, b"");
        assert_eq!(r.status, 200);
        assert!(r.body.contains("\"scopes\":[\"read\"]"), "{}", r.body);

        // 去掉 Host 检查就会放行的那个请求：
        let no_host = ReqHeaders { authorization: Some(auth_header()), ..Default::default() };
        assert_eq!(call(&state, "GET", "/v1/ping", &no_host, b"").status, 403, "缺 Host 也拒");

        // 写端点同样要过鉴权（没 token → 401，先于路由 / body 校验）
        let no_token = ReqHeaders { host: Some("127.0.0.1:39123".into()), ..Default::default() };
        assert_eq!(call(&state, "POST", "/v1/tasks", &no_token, br#"{"title":"x"}"#).status, 401);
    }

    /// respond：404 / 422 形状；错误体带 code。
    #[test]
    fn test_respond_route_errors() {
        let state = test_state();
        let h = ReqHeaders {
            host: Some("localhost:39123".into()),
            authorization: Some(auth_header()),
            ..Default::default()
        };
        let r = call(&state, "GET", "/v1/blocks", &h, b"");
        assert_eq!(r.status, 404);
        assert!(r.body.contains("\"NOT_FOUND\""), "{}", r.body);

        let r = call(&state, "GET", "/v1/query/blocks?from=2&to=1", &h, b"");
        assert_eq!(r.status, 422);
        assert!(r.body.contains("\"INVALID\""), "{}", r.body);

        let week = week();
        let r = call(&state, "GET", &format!("/v1/query/week?weekStart={week}"), &h, b"");
        assert_eq!(r.status, 200);
        assert!(r.body.contains(&format!("\"weekStart\":{week}")), "{}", r.body);
    }

    /// 写端点：默认只读 → 403；勾了分类 → 200 且库真的变；未知路径 404；坏 body 422。
    #[test]
    fn test_write_endpoints_scope_and_shapes() {
        let state = test_state();
        let h = ReqHeaders {
            host: Some("127.0.0.1:39123".into()),
            authorization: Some(auth_header()),
            ..Default::default()
        };

        // 默认只读
        let body = r#"{"title":"新任务","category":"学业 OS"}"#.as_bytes();
        let r = call(&state, "POST", "/v1/tasks", &h, body);
        assert_eq!(r.status, 403, "{}", r.body);
        assert!(r.body.contains("SCOPE_DENIED"), "{}", r.body);

        // 勾上分类 → 200
        {
            let conn = state.db.lock().unwrap();
            db::update_api_token_scope(&conn, "t-test", &scope(&["学业 OS"], false, true)).unwrap();
        }
        let r = call(&state, "POST", "/v1/tasks", &h, body);
        assert_eq!(r.status, 200, "{}", r.body);
        assert!(r.body.contains("\"task\""), "{}", r.body);
        assert_eq!(db::list_tasks(&state.db.lock().unwrap()).unwrap().len(), 2);

        // 未知路径 / 方法
        assert_eq!(call(&state, "POST", "/v1/nope", &h, b"{}").status, 404);
        assert_eq!(call(&state, "PUT", "/v1/tasks", &h, body).status, 404);

        // 坏 body / 未知字段 / 缺字段
        assert_eq!(call(&state, "POST", "/v1/tasks", &h, b"{bad").status, 422);
        assert_eq!(
            call(&state, "POST", "/v1/tasks", &h, r#"{"title":"x","extra":1}"#.as_bytes()).status,
            422
        );
        assert_eq!(call(&state, "POST", "/v1/tasks", &h, b"{}").status, 422);

        // 带 query 的写端点 → 422
        assert_eq!(
            call(&state, "POST", "/v1/tasks?x=1", &h, body).status,
            422
        );
    }

    /// 幂等：同 key 两次 POST → 第二次回放同一 body，库里只多一条。
    #[test]
    fn test_idempotent_write_over_respond() {
        let state = test_state();
        {
            let conn = state.db.lock().unwrap();
            db::update_api_token_scope(&conn, "t-test", &scope(&["学业 OS"], false, true)).unwrap();
        }
        let h = ReqHeaders {
            host: Some("127.0.0.1:39123".into()),
            authorization: Some(auth_header()),
            idempotency_key: Some("w47-a".into()),
            ..Default::default()
        };
        let body = r#"{"title":"新任务","category":"学业 OS"}"#.as_bytes();
        let first = call(&state, "POST", "/v1/tasks", &h, body);
        assert_eq!(first.status, 200);
        let second = call(&state, "POST", "/v1/tasks", &h, body);
        assert_eq!(second.status, 200);
        assert_eq!(second.body, first.body, "回放首次响应");
        assert_eq!(db::list_tasks(&state.db.lock().unwrap()).unwrap().len(), 2, "只多一条");

        // 同 key 不同体 → 422
        let third = call(&state, "POST", "/v1/tasks", &h, r#"{"title":"别的","category":"学业 OS"}"#.as_bytes());
        assert_eq!(third.status, 422);
        assert!(third.body.contains("different request"), "{}", third.body);
    }

    /// 起真服务：鉴权 / Host / Origin / 200 / 404 / 422 / 写 全覆盖（真 TCP）。
    #[test]
    fn test_server_over_tcp() {
        let state = test_state();
        {
            let conn = state.db.lock().unwrap();
            db::update_api_token_scope(&conn, "t-test", &scope(&["学业 OS"], false, true)).unwrap();
        }
        let running = start(0, |port| {
            let state = Arc::clone(&state);
            Arc::new(move |m: &str, t: &str, h: &ReqHeaders, body: &[u8]| {
                respond(&RespondCtx::new(&state, port), m, t, h, body)
            })
        })
        .expect("起服务失败");
        let port = running.port;
        assert_ne!(port, 0);

        let (status, body) = http_once(port, "GET", "/v1/ping", &[("Authorization", &auth_header())], "");
        assert_eq!(status, 200);
        assert!(body.contains(&format!("\"port\":{port}")), "ping 要回实际端口：{body}");

        let (status, _) = http_once(port, "GET", "/v1/ping", &[], "");
        assert_eq!(status, 401);

        let (status, _) = http_once(
            port,
            "GET",
            "/v1/ping",
            &[("Authorization", &auth_header()), ("Origin", "http://evil.example")],
            "",
        );
        assert_eq!(status, 403);

        let (status, _) = http_once(
            port,
            "GET",
            "/v1/ping",
            &[("Authorization", &auth_header()), ("Host", "evil.example")],
            "",
        );
        assert_eq!(status, 403);

        let (status, _) = http_once(port, "GET", "/v1/query/nope", &[("Authorization", &auth_header())], "");
        assert_eq!(status, 404);

        let (status, body) = http_once(
            port,
            "GET",
            "/v1/query/blocks?from=1&to=999999999",
            &[("Authorization", &auth_header())],
            "",
        );
        assert_eq!(status, 422);
        assert!(body.contains("\"INVALID\""), "{body}");

        // 真 TCP 写：成功一次
        let (status, body) = http_once(
            port,
            "POST",
            "/v1/tasks",
            &[("Authorization", &auth_header()), ("Content-Type", "application/json")],
            r#"{"title":"线代 3.2","category":"学业 OS"}"#,
        );
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("线代 3.2"), "{body}");

        // body 超过 1 MiB → 413（用**声明的** Content-Length 判，不等 1 MiB 真的传完 —— 更快也更确定）
        let (status, body) = http_once_with_length(
            port,
            "POST",
            "/v1/tasks",
            &[("Authorization", &auth_header()), ("Content-Type", "application/json")],
            "{}",
            crate::api::router::MAX_BODY_BYTES + 1,
        );
        assert_eq!(status, 413, "{body}");
        assert!(body.contains("PAYLOAD_TOO_LARGE"), "{body}");

        running.stop();
        // 关停后端口必须真的没了
        assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
    }

    /// 多 token（D7=A）：新建一条立刻可用；吊销其中一条 → 它 401、另一条仍然 200（每请求现查表）。
    #[test]
    fn test_token_rotation_takes_effect_per_request() {
        let state = test_state();
        let old = ReqHeaders {
            host: Some("127.0.0.1:39123".into()),
            authorization: Some(auth_header()),
            ..Default::default()
        };
        assert_eq!(call(&state, "GET", "/v1/ping", &old, b"").status, 200);

        let new_token = "fedcba9876543210fedcba9876543210"; // privacy-scan:allow —— 测试用假 token
        {
            let conn = state.db.lock().unwrap();
            db::insert_api_token(&conn, "t-new", "第二个 agent", new_token, &scope(&[], false, true), 2_000)
                .unwrap();
        }
        let new = ReqHeaders { authorization: Some(format!("Bearer {new_token}")), ..old.clone() };
        assert_eq!(call(&state, "GET", "/v1/ping", &new, b"").status, 200);

        // 只删除第一条：它 401，第二条不受影响
        {
            let conn = state.db.lock().unwrap();
            assert!(db::delete_api_token(&conn, "t-test").unwrap());
        }
        assert_eq!(call(&state, "GET", "/v1/ping", &old, b"").status, 401, "被删除的 token 必须立刻失效");
        assert_eq!(call(&state, "GET", "/v1/ping", &new, b"").status, 200, "另一条不受影响");

        // 全部删除 → 谁都进不来
        {
            let conn = state.db.lock().unwrap();
            db::delete_all_api_tokens(&conn).unwrap();
        }
        assert_eq!(call(&state, "GET", "/v1/ping", &new, b"").status, 401);
    }

    /// 队列忙 → 429 + `Retry-After: 1`（队列本身的并发语义在 `api/queue.rs` 测；这里测映射）。
    #[test]
    fn test_queue_errors_map_to_contract_codes() {
        let busy = queue_error_reply(crate::api::queue::QueueError::Busy);
        assert_eq!(busy.status, 429);
        assert_eq!(busy.retry_after, Some(1));
        assert!(busy.body.contains("BUSY"), "{}", busy.body);

        for e in [
            crate::api::queue::QueueError::Timeout,
            crate::api::queue::QueueError::Stopped,
            crate::api::queue::QueueError::Panicked,
        ] {
            let r = queue_error_reply(e);
            assert_eq!(r.status, 500, "{e:?}");
            assert!(r.correlation.is_some(), "500 必须带关联 id");
        }
    }

    /// 500：body 是 INTERNAL，且响应头带 `X-Correlation-Id`（把库锁打毒制造真错误）。
    #[test]
    fn test_internal_error_has_correlation_header() {
        use std::io::{Read, Write};

        // 打毒 db 锁：读 token 表时就会失败 → 500
        let poisoned_state = Arc::new(crate::AppState {
            db: Mutex::new(db::test_conn()),
            history: Mutex::new(History::default()),
        });
        let poison = Arc::clone(&poisoned_state);
        let _ = std::thread::spawn(move || {
            let _guard = poison.db.lock().unwrap();
            panic!("故意打毒");
        })
        .join();

        let running = start(0, |port| {
            let state = Arc::clone(&poisoned_state);
            Arc::new(move |m: &str, t: &str, h: &ReqHeaders, body: &[u8]| {
                respond(&RespondCtx::new(&state, port), m, t, h, body)
            })
        })
        .expect("起服务失败");
        let port = running.port;

        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("连不上");
        stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let req = format!(
            "GET /v1/ping HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((raw.as_str(), ""));
        assert!(head.starts_with("HTTP/1.1 500"), "该是 500：{head}");
        assert!(
            head.to_ascii_lowercase().contains("x-correlation-id:"),
            "500 必须带关联 id：{head}"
        );
        assert!(body.contains("\"INTERNAL\""), "body：{body}");
        running.stop();
    }

    /// 固定端口被占 → 自动回落；回落的端口能正常服务。
    #[test]
    fn test_port_fallback() {
        let taken = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("占端口失败");
        let taken_port = taken.local_addr().unwrap().port();

        let state = test_state();
        let running = start(taken_port, |port| {
            let state = Arc::clone(&state);
            Arc::new(move |m: &str, t: &str, h: &ReqHeaders, body: &[u8]| {
                respond(&RespondCtx::new(&state, port), m, t, h, body)
            })
        })
        .expect("回落起服务失败");
        assert_ne!(running.port, taken_port, "被占时必须换端口");
        let (status, _) = http_once(
            running.port,
            "GET",
            "/v1/ping",
            &[("Authorization", &auth_header())],
            "",
        );
        assert_eq!(status, 200);
        running.stop();
        drop(taken);
    }

    /// 真 TCP 全链路：写 → 撤销（一步回滚）→ 409 → 幂等回放。
    #[test]
    fn test_tcp_write_undo_conflict_and_replay() {
        let state = test_state();
        {
            let conn = state.db.lock().unwrap();
            db::update_api_token_scope(&conn, "t-test", &scope(&["学业 OS"], false, true)).unwrap();
        }
        let running = start(0, |port| {
            let state = Arc::clone(&state);
            Arc::new(move |m: &str, t: &str, h: &ReqHeaders, body: &[u8]| {
                respond(&RespondCtx::new(&state, port), m, t, h, body)
            })
        })
        .expect("起服务失败");
        let port = running.port;
        let auth = auth_header();

        // ① 单写 → 库真的多一条；撤销一次就回去（说明写进了撤销栈）
        let (status, _) = http_once(
            port,
            "POST",
            "/v1/tasks",
            &[("Authorization", &auth)],
            r#"{"title":"新任务","category":"学业 OS"}"#,
        );
        assert_eq!(status, 200);
        assert_eq!(db::list_tasks(&state.db.lock().unwrap()).unwrap().len(), 2);
        let outcome = crate::commands::history::undo_impl(&state).expect("撤销");
        assert!(outcome.label.starts_with("外部：测试/"), "{}", outcome.label);
        assert_eq!(db::list_tasks(&state.db.lock().unwrap()).unwrap().len(), 1, "撤销回到批前");

        // ② 批量写 → 一步撤销整批
        let plan = r#"{"dryRun":false,"steps":[
            {"op":"createTask","title":"计划任务","category":"学业 OS"},
            {"op":"createBlock","taskRef":"$0","startAt":1790006400,"endAt":1790010000}
        ]}"#;
        let (status, body) = http_once(port, "POST", "/v1/plan/apply", &[("Authorization", &auth)], plan);
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"undo\":{\"steps\":1}"), "{body}");
        assert!(body.contains("\"batchId\":\""), "{body}");
        assert_eq!(db::list_tasks(&state.db.lock().unwrap()).unwrap().len(), 2);
        crate::commands::history::undo_impl(&state).expect("撤销整批");
        assert_eq!(db::list_tasks(&state.db.lock().unwrap()).unwrap().len(), 1, "整批一起回");
        assert_eq!(db::count_blocks(&state.db.lock().unwrap()).unwrap(), 1, "只剩种子块");

        // ③ 过期版本 → 409（带当前版本）
        let (status, body) = http_once(
            port,
            "POST",
            "/v1/plan/apply",
            &[("Authorization", &auth)],
            r#"{"dryRun":false,"expectedVersion":99,"steps":[{"op":"createTask","title":"x","category":"学业 OS"}]}"#,
        );
        assert_eq!(status, 409, "{body}");
        assert!(body.contains("VERSION_CONFLICT"), "{body}");

        // ④ 幂等：同 key 重放不重复建
        let body_json = r#"{"title":"重放测试","category":"学业 OS"}"#;
        let h = [
            ("Authorization", auth.as_str()),
            ("Idempotency-Key", "w47-a"),
        ];
        let (s1, b1) = http_once(port, "POST", "/v1/tasks", &h, body_json);
        let (s2, b2) = http_once(port, "POST", "/v1/tasks", &h, body_json);
        assert_eq!((s1, s2), (200, 200));
        assert_eq!(b1, b2, "第二次回放同一份 body");
        assert_eq!(db::list_tasks(&state.db.lock().unwrap()).unwrap().len(), 2, "只多一条");

        running.stop();
    }

    /// 真 TCP：队列忙 → 429 + `Retry-After: 1`（注入一个「总是忙」的 runner）。
    #[test]
    fn test_tcp_busy_has_retry_after_header() {
        use std::io::{Read, Write};

        let state = test_state();
        let runner = |_: &crate::api::write::WriteCall,
                      _: &crate::db::ApiToken,
                      _: &str,
                      _: &str,
                      _: &[u8],
                      _: Option<&str>,
                      _: &str|
         -> Reply { queue_error_reply(crate::api::queue::QueueError::Busy) };
        let running = start(0, |port| {
            let state = Arc::clone(&state);
            Arc::new(move |m: &str, t: &str, h: &ReqHeaders, body: &[u8]| {
                let ctx = RespondCtx {
                    state: &state,
                    port,
                    runner: Some(&runner),
                    read_only: None,
                };
                respond(&ctx, m, t, h, body)
            })
        })
        .expect("起服务失败");
        let port = running.port;

        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("连不上");
        stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let body = r#"{"title":"x"}"#;
        let req = format!(
            "POST /v1/tasks HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: {}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            auth_header(),
            body.len()
        );
        stream.write_all(req.as_bytes()).unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let (head, payload) = raw.split_once("\r\n\r\n").unwrap_or((raw.as_str(), ""));
        assert!(head.starts_with("HTTP/1.1 429"), "{head}");
        assert!(
            head.to_ascii_lowercase().contains("retry-after: 1"),
            "429 必须带 Retry-After：{head}"
        );
        assert!(payload.contains("BUSY"), "{payload}");
        running.stop();
    }

    /// EX-1：独立只读连接 —— 能读、**不能写**；15s 截止能真打断长查询（不是跑完再说）。
    #[test]
    fn test_read_only_connection_and_deadline() {
        let tmp = crate::testutil::TempDir::new("ww99-ro");
        let path = tmp.join("ww.sqlite");
        {
            let conn = db::init(&path).expect("建库");
            let t = db::create_task(&conn, "线代", Some("学业 OS")).unwrap();
            db::create_block(&conn, &t.id, 1_000, 2_800).unwrap();
        }
        let ro = open_read_only(&path).expect("开只读连接");
        let n: i64 = ro.query_row("SELECT COUNT(*) FROM blocks", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "只读连接能读");

        let err = ro.execute("DELETE FROM blocks", []).expect_err("只读连接不许写");
        assert!(format!("{err}").to_lowercase().contains("readonly"), "{err}");

        // 截止设在过去 → 递归 CTE 必须被中断（不等它算完）
        let start = std::time::Instant::now();
        READ_DEADLINE.store(
            chrono::Utc::now().timestamp() - 1,
            std::sync::atomic::Ordering::Relaxed,
        );
        let out = ro.query_row(
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT COUNT(*) FROM c",
            [],
            |r| r.get::<_, i64>(0),
        );
        READ_DEADLINE.store(0, std::sync::atomic::Ordering::Relaxed);
        let err = out.expect_err("长查询必须被截止打断");
        let msg = format!("{err}").to_lowercase();
        assert!(msg.contains("interrupt"), "该是中断错误：{err}");
        assert!(start.elapsed() < std::time::Duration::from_secs(3), "中断要快");

        // 截止清掉后又能读（不会永久挂上）
        let n: i64 = ro.query_row("SELECT COUNT(*) FROM blocks", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    /// 读超时映射：只读连接被中断 → 网关回 **500 INTERNAL**（不是 200 空数据、不是挂死）。
    ///
    /// 用一个「每条语句都立刻中断」的 progress handler 造真中断 —— 与 15s 截止走的是同一条路径。
    #[test]
    fn test_read_interrupt_maps_to_500() {
        let tmp = crate::testutil::TempDir::new("ww99-int");
        let path = tmp.join("ww.sqlite");
        {
            let conn = db::init(&path).expect("建库");
            db::insert_api_token(&conn, "t-test", "测试", TOKEN, &scope(&[], false, false), 1_000).unwrap();
        }
        let ro = open_read_only(&path).expect("开只读");
        // 让所有语句都被中断（progress_handler(1, true)）
        ro.progress_handler(1, Some(|| true)).expect("装 handler");
        let ro = Mutex::new(ro);
        let state = test_state();
        let ctx = RespondCtx {
            state: &state,
            port: 39123,
            runner: None,
            read_only: Some(&ro),
        };
        let h = ReqHeaders {
            host: Some("127.0.0.1:39123".into()),
            authorization: Some(auth_header()),
            ..Default::default()
        };
        let r = respond(&ctx, "GET", "/v1/ping", &h, b"");
        assert_eq!(r.status, 500, "中断必须映射成 500：{}", r.body);
        assert!(r.correlation.is_some(), "500 要带关联 id");
    }
}
