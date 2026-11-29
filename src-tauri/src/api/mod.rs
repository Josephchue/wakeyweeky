//! round98（外部协同 v1）：本机只读网关的**状态 + 设置读取 + token**。
//!
//! 契约（round97 已批）：`docs/外部协同/api-contract.json`。设计：`docs/素材库/外部协同API设计.md` §2。
//!
//! 本文件只管三件事：
//! - `ExternalApi`：Tauri managed state（监听状态 / 实际端口 / 最后一个错误）；
//! - `read_settings`：把设置键读成一份**已归一**的值（坏值回默认，与 `get_settings` 同一套规则）；
//! - scope 计算（`scopes_with`）与「开启时补一条 token」的启动逻辑。
//!
//! round99（v2）：token 是 `api_tokens` 表里的**多行**（`tokens.rs`）；settings 里的
//! `external_api_token` 只剩「v1 迁移来源」一个用途。

use std::sync::Mutex;

use rusqlite::Connection;
use serde::Serialize;
use uuid::Uuid;

pub mod audit;
pub mod auth;
pub mod dto;
pub mod idempotency;
pub mod push;
pub mod ops;
pub mod plan;
pub mod query;
pub mod queue;
pub mod router;
pub mod scope;
pub mod server;
pub mod tokens;
pub mod write;

use crate::commands::settings::{
    self, DEFAULT_API_PORT, KEY_API_STATE_VERSION, KEY_EXTERNAL_API_ENABLED, KEY_EXTERNAL_API_PORT,
};
use crate::db;
use crate::AppState;

/// 网关的对外状态（设置页 / `/v1/ping` 共用）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiStatus {
    pub running: bool,
    /// 监听中的实际端口；没在监听时 = 设置里的期望端口（方便设置页显示）
    pub port: u16,
    /// 最近一次启动失败的原因（成功启动后清空）
    pub error: Option<String>,
}

impl Default for ApiStatus {
    fn default() -> Self {
        Self {
            running: false,
            port: DEFAULT_API_PORT as u16,
            error: None,
        }
    }
}

/// Tauri managed state：状态 + 当前监听的手柄 + 串行写队列（启停与状态读取都在毫秒级）。
///
/// `queue` 用 `Arc` 包着：网关 handler 每个请求都要拿它，但**不能长期持锁**
/// （否则改设置时 `sync` 会等一个在飞的写最长 15s）。`Arc<WriteQueue>` 的 `stop(&self)` 也支持。
#[derive(Default)]
pub struct ExternalApi {
    pub status: Mutex<ApiStatus>,
    pub control: Mutex<server::Control>,
    pub queue: Mutex<Option<std::sync::Arc<queue::WriteQueue>>>,
    /// EX-1：网关读用的**独立只读连接**（不占 `AppState.db` 的锁）
    pub read_only: Mutex<Option<std::sync::Arc<Mutex<Connection>>>>,
    /// 上面那条连接开自哪个库文件 —— 换库（便携切换 / 恢复备份）后要重开
    pub read_only_path: Mutex<Option<std::path::PathBuf>>,
}

/// 设置键归一后的快照（读一次 = 一次 DB 锁；请求热路径只在需要时读）。
///
/// round99：**token 不在这里了** —— D7=A 之后 token 是 `api_tokens` 表里的多行，
/// 鉴权走 `auth::identify(active_api_tokens)`；settings 里的 `external_api_token` 只作 v1 的迁移来源。
#[derive(Debug, Clone, PartialEq)]
pub struct ApiSettings {
    pub enabled: bool,
    pub port: u16,
    pub state_version: i64,
}

/// 生成一个 token：`Uuid::new_v4().simple()` = **32 位小写 hex**（128 bit）。
pub fn new_token() -> String {
    Uuid::new_v4().simple().to_string()
}

/// 读 4 个键（缺键 / 坏值都回默认；与 `get_settings_impl` 的读法一致）。
pub fn read_settings(conn: &Connection) -> Result<ApiSettings, String> {
    let raw = |key: &str| db::get_setting(conn, key).map(|v| v.unwrap_or_default());

    let enabled = raw(KEY_EXTERNAL_API_ENABLED)?.trim() == "1";
    let port = settings::normalize_api_port(&raw(KEY_EXTERNAL_API_PORT)?)
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(DEFAULT_API_PORT as u16);
    let state_version = settings::normalize_api_state_version(&raw(KEY_API_STATE_VERSION)?)
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);

    Ok(ApiSettings { enabled, port, state_version })
}

/// 一条 token 的 scope 列表（`/ping` 与 `/whoami` 共用；写端点按它判权）。
///
/// 口径（契约 `auth.scopes` + D7=A + round100）：`read` 恒有；写范围在**这条 token 的行**上 ——
/// 每个可写分类一条 `write:category:<name>`，另加 `write:new-category` / `write:uncategorized`。
/// 改范围立即生效（每请求现查 token 表，不用重发 token）。
pub fn scopes_of(token: &db::ApiToken) -> Vec<String> {
    let mut out = vec!["read".to_string()];
    for name in &token.scope.write_categories {
        out.push(format!("write:category:{name}"));
    }
    if token.scope.allow_new_category {
        out.push("write:new-category".to_string());
    }
    if token.scope.allow_uncategorized {
        out.push("write:uncategorized".to_string());
    }
    out
}

/// 按当前设置同步监听（开 / 关 / 换端口）—— **幂等**，可以从 setup、改设置、轮换 token 任意调用。
///
/// 规则：
/// - 关 → 停掉（端口立即释放）；
/// - 开但还没 token → 先生成一个（32 位 hex）再起；
/// - 已在跑且端口一致 → 什么都不做（只刷新状态）；
/// - 固定端口被占 → `server::start` 回落系统端口，并把**实际端口写回设置**（下次不再回落）。
///
/// 锁顺序：DB 用完即放；`control` 只在起停这一小段持有；端口写回放在 `drop(ctl)` 之后
/// （避免「持 control 等 DB」与别处的「持 DB 等 control」互等）。
pub fn sync(app: &tauri::AppHandle) {
    use tauri::Manager;

    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let api = app.state::<ExternalApi>();

    let s = match state.db.lock() {
        Ok(conn) => match read_settings(&conn) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[api] 读设置失败（不启停）：{e}");
                set_status(&api, ApiStatus { running: false, port: DEFAULT_API_PORT as u16, error: Some(e) });
                return;
            }
        },
        Err(e) => {
            eprintln!("[api] 数据库锁中毒（不启停）：{e}");
            return;
        }
    };

    // 开启但**一条有效 token 都没有**：生成一条（token 在 `api_tokens` 表里；直接写库，
    // 不走 set_setting 命令的副作用，避免递归 sync）。
    //
    // round100：只在**网关没在跑**时补（启动 / 重开开关）。网关已经在跑时你把最后一条删掉
    // 就是真的删掉，不现场补一条 —— 下次启动 / 重开开关才补。
    let already_running = api.status.lock().map(|g| g.running).unwrap_or(false);
    if s.enabled && !already_running {
        let created = match state.db.lock() {
            Ok(conn) => {
                let none_active = db::active_api_tokens(&conn).map(|v| v.is_empty()).unwrap_or(false);
                if none_active {
                    tokens::create_default_in(&conn, db::now()).err()
                } else {
                    None
                }
            }
            Err(e) => Some(e.to_string()),
        };
        if let Some(e) = created {
            eprintln!("[api] 生成 token 失败：{e}");
            set_status(&api, ApiStatus { running: false, port: s.port, error: Some(e) });
            return;
        }
    }

    let mut ctl = match api.control.lock() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[api] 控制锁中毒：{e}");
            return;
        }
    };

    if !s.enabled {
        if let Some(run) = ctl.running.take() {
            run.stop();
        }
        // 关网关 = 同时关写队列与只读连接（在飞的那个 job 会跑完再退出）
        stop_queue(&api);
        if let Ok(mut guard) = api.read_only.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = api.read_only_path.lock() {
            *guard = None;
        }
        set_status(&api, ApiStatus { running: false, port: s.port, error: None });
        return;
    }

    // 已在跑：端口没变就直接复用（token 每请求现查，不用重启）
    if let Some(run) = ctl.running.as_ref() {
        if run.port == s.port {
            let port = run.port;
            drop(ctl);
            set_status(&api, ApiStatus { running: true, port, error: None });
            return;
        }
        if let Some(run) = ctl.running.take() {
            run.stop();
        }
    }

    // EX-1：起网关前备好只读连接（库路径变了才重开 —— 便携切换 / 恢复备份后会变）
    ensure_read_only(app, &api);

    // 起网关前先备好写队列（8 槽串行）；重复起不会重建
    if api.queue.lock().map(|g| g.is_none()).unwrap_or(false) {
        let q = std::sync::Arc::new(queue::WriteQueue::start());
        match api.queue.lock() {
            Ok(mut guard) => *guard = Some(q),
            Err(e) => eprintln!("[api] 写队列状态锁中毒：{e}"),
        }
    }

    let app_for_handler = app.clone();
    let started = server::start(s.port, |port| {
        let app = app_for_handler.clone();
        std::sync::Arc::new(move |m: &str, t: &str, h: &server::ReqHeaders, body: &[u8]| {
            let st = app.state::<AppState>();
            // 写执行器：排队（8 槽 / 15s）→ 执行 → 推送。构造在这里而不是 `respond` 里，
            // 是为了让**测试用的 lib**（不链 tauri 的窗口/对话框代码）还能直接调 `respond`。
            let runner = {
                let app = app.clone();
                move |call: &write::WriteCall,
                      identity: &crate::db::ApiToken,
                      method: &str,
                      target: &str,
                      body: &[u8],
                      idem: Option<&str>,
                      batch: &str|
                      -> server::Reply {
                    let api = app.state::<ExternalApi>();
                    // 只在拿 Arc 的这一小段持锁；请求本身不持（改设置不会被在飞的写卡住）
                    let queue = api.queue.lock().ok().and_then(|g| g.clone());
                    let Some(queue) = queue else {
                        return server::queue_missing_reply();
                    };
                    let job_app = app.clone();
                    let call = call.clone();
                    let identity = identity.clone();
                    let method = method.to_string();
                    let target = target.to_string();
                    let body = body.to_vec();
                    let idem = idem.map(str::to_string);
                    let batch = batch.to_string();
                    match queue.submit(queue::WAIT_TIMEOUT, move || {
                        let st = job_app.state::<AppState>();
                        let result = write::execute_request(
                            &st,
                            Some(&identity),
                            &method,
                            &target,
                            &body,
                            idem.as_deref(),
                            &call,
                            &batch,
                            crate::db::now(),
                        );
                        if let Ok(write::WriteReply::Fresh(out)) = &result {
                            write::after_write(&job_app, out, &batch);
                        }
                        server::write_reply(result)
                    }) {
                        Ok(reply) => reply,
                        Err(e) => server::queue_error_reply(e),
                    }
                }
            };
            // 只读连接：拿 Arc 的这段很短；请求期间用它的引用（不持 queue 锁）
            let ro = app.state::<ExternalApi>();
            let ro_conn = ro.read_only.lock().ok().and_then(|g| g.clone());
            let ctx = server::RespondCtx {
                state: &st,
                port,
                runner: Some(&runner),
                read_only: ro_conn.as_deref(),
            };
            server::respond(&ctx, m, t, h, body)
        })
    });

    match started {
        Ok(run) => {
            let port = run.port;
            ctl.running = Some(run);
            drop(ctl);
            // 回落过：把实际端口写回设置（下次启动直接用这个端口）
            if port != s.port {
                if let Ok(conn) = state.db.lock() {
                    if let Err(e) = db::set_setting(&conn, KEY_EXTERNAL_API_PORT, &port.to_string()) {
                        eprintln!("[api] 写回实际端口失败（下次仍会回落）：{e}");
                    }
                }
            }
            set_status(&api, ApiStatus { running: true, port, error: None });
        }
        Err(e) => {
            eprintln!("[api] 启动失败：{e}");
            drop(ctl);
            set_status(&api, ApiStatus { running: false, port: s.port, error: Some(e) });
        }
    }
}

/// EX-1：确保只读连接存在且指向**当前**库文件（幂等；路径没变就不重开）。
fn ensure_read_only(app: &tauri::AppHandle, api: &ExternalApi) {
    use tauri::Manager;

    let Some(paths) = app.try_state::<crate::portable::DataPaths>() else {
        eprintln!("[api] 拿不到数据目录（只读连接不建）");
        return;
    };
    let path = crate::portable::db_path(&paths.dir);
    let unchanged = api
        .read_only_path
        .lock()
        .map(|p| p.as_deref() == Some(path.as_path()))
        .unwrap_or(false);
    let has_conn = api.read_only.lock().map(|g| g.is_some()).unwrap_or(false);
    if unchanged && has_conn {
        return;
    }
    match server::open_read_only(&path) {
        Ok(conn) => {
            if let Ok(mut guard) = api.read_only.lock() {
                *guard = Some(std::sync::Arc::new(Mutex::new(conn)));
            }
            if let Ok(mut guard) = api.read_only_path.lock() {
                *guard = Some(path);
            }
            eprintln!("[api] 只读连接已打开（EX-1）");
        }
        Err(e) => {
            eprintln!("[api] 只读连接打开失败（回落到主连接读）：{e}");
            if let Ok(mut guard) = api.read_only.lock() {
                *guard = None;
            }
            if let Ok(mut guard) = api.read_only_path.lock() {
                *guard = None;
            }
        }
    }
}

fn stop_queue(api: &ExternalApi) {
    let q = api.queue.lock().ok().and_then(|mut g| g.take());
    if let Some(q) = q {
        q.stop();
    }
}

fn set_status(api: &ExternalApi, next: ApiStatus) {
    match api.status.lock() {
        Ok(mut st) => *st = next,
        Err(e) => eprintln!("[api] 状态锁中毒（忽略）：{e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::history::History;
    use std::sync::Mutex;

    fn test_state() -> AppState {
        AppState { db: Mutex::new(db::test_conn()), history: Mutex::new(History::default()) }
    }

    /// 读设置：缺键 / 坏值 → 默认；写入后原样读回。
    /// （token 已不在 `ApiSettings` 里 —— D7=A 后归 `api_tokens` 表，见 `tokens.rs` / 迁移 012）
    #[test]
    fn test_read_settings_defaults_and_garbage() {
        let state = test_state();
        {
            let conn = state.db.lock().unwrap();
            let s = read_settings(&conn).unwrap();
            assert!(!s.enabled);
            assert_eq!(s.port, DEFAULT_API_PORT as u16);
            assert_eq!(s.state_version, 0);

            // 绕过写侧塞坏值 → 读侧仍回默认
            db::set_setting(&conn, KEY_EXTERNAL_API_PORT, "70000").unwrap();
            db::set_setting(&conn, KEY_API_STATE_VERSION, "-3").unwrap();
            let s = read_settings(&conn).unwrap();
            assert_eq!(s.port, DEFAULT_API_PORT as u16);
            assert_eq!(s.state_version, 0);

            // 合法值
            db::set_setting(&conn, KEY_EXTERNAL_API_ENABLED, "1").unwrap();
            db::set_setting(&conn, KEY_EXTERNAL_API_PORT, "40000").unwrap();
            db::set_setting(&conn, KEY_API_STATE_VERSION, "7").unwrap();
            let s = read_settings(&conn).unwrap();
            assert!(s.enabled);
            assert_eq!(s.port, 40000);
            assert_eq!(s.state_version, 7);
        }
    }

    /// scope 按 token 现算：默认只有 read；勾了分类 / 打开开关 → 逐条出现；两条互不影响。
    #[test]
    fn test_scopes_reflect_token_scope() {
        let state = test_state();
        let conn = state.db.lock().unwrap();
        let a = db::insert_api_token(
            &conn,
            "t1",
            "学业OS",
            &"a".repeat(32),
            &db::ApiTokenScope {
                write_categories: vec!["学业 OS".into(), "工作".into()],
                allow_new_category: true,
                allow_uncategorized: true,
            },
            1_000,
        )
        .unwrap();
        assert_eq!(
            scopes_of(&a),
            vec![
                "read".to_string(),
                "write:category:学业 OS".to_string(),
                "write:category:工作".to_string(),
                "write:new-category".to_string(),
                "write:uncategorized".to_string()
            ]
        );

        let b = db::insert_api_token(
            &conn,
            "t2",
            "茶话会",
            &"b".repeat(32),
            &db::ApiTokenScope::default(),
            1_001,
        )
        .unwrap();
        assert_eq!(scopes_of(&b), vec!["read".to_string()], "新 token 可以是只读");
    }
}
