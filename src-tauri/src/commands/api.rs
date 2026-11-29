//! 设置页要用的外部协同命令。
//!
//! round98（v1）：
//! - `external_api_status`：监听中吗 / 实际端口 / 最后一个错误（打开设置页与改完开关都问它）；
//! - `external_api_rotate_token`：一键换新 token（旧 token 下一个请求就 401）。
//!
//! round99（v2 · D7=A）：一 agent 一 token —— 列表 / 新建（带标签）/ 按条吊销；
//! `rotate` 保留成「全部作废 + 换一条」（泄漏时最稳的一刀）。
//!
//! round100（验收修正）：吊销 = **删行**（不回显已吊销）；新建时一次带上写范围；
//! 每条 token 的范围可单独改；空标签 = `新建 token N`。
//!
//! 这些命令**不进外部契约**（设置面不给外部 agent），在 `api-contract.json` 的 `excluded` 里。

use tauri::{Manager, State};

use crate::api::{self, tokens, ApiStatus, ExternalApi};
use crate::db::ApiToken;
use crate::AppState;

#[tauri::command]
pub fn external_api_status(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<ApiStatus, String> {
    // 没在监听时显示「设置里的期望端口」，监听中显示「实际端口」（被占回落过就不同）。
    let configured = {
        let conn = state.db.lock().map_err(|e| e.to_string())?;
        api::read_settings(&conn)?.port
    };
    let ext = app.state::<ExternalApi>();
    let status = ext.status.lock().map_err(|e| e.to_string())?;
    Ok(ApiStatus {
        running: status.running,
        port: if status.running { status.port } else { configured },
        error: status.error.clone(),
    })
}

/// 全部作废 + 换一条新的（默认标签 `新建 token N` + 默认范围「只勾未分类」）。返回新 token 的明文。
#[tauri::command]
pub fn external_api_rotate_token(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let fresh = tokens::rotate_impl(&state, crate::db::now())?;
    // token 是每请求现查的，理论上不用重启；走一次 sync 保持「改设置 → 立即生效」的单一入口。
    api::sync(&app);
    Ok(fresh.token)
}

/// round100（D7=A）：全部**有效** token —— 设置页列表用（删除即消失）。
#[tauri::command]
pub fn external_api_tokens(state: State<'_, AppState>) -> Result<Vec<ApiToken>, String> {
    tokens::list_impl(&state)
}

/// round100：新建一条（标签 1–40 字，空 = `新建 token N`；写范围一次带上）。
/// 返回整行（含明文 token，页面可复制）。
#[tauri::command]
pub fn external_api_create_token(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    label: String,
    write_categories: Vec<String>,
    allow_new_category: bool,
    allow_uncategorized: bool,
) -> Result<ApiToken, String> {
    let row = tokens::create_impl(
        &state,
        &label,
        &write_categories,
        allow_new_category,
        allow_uncategorized,
        crate::db::now(),
    )?;
    // 第一次开启时可能「有 token 但网关没起」—— 走一次 sync 保证「加一条就能用」。
    api::sync(&app);
    Ok(row)
}

/// round100：改某条 token 的写范围（行不存在 → 报错；前端保留旧值）。
#[tauri::command]
pub fn external_api_update_token_scope(
    state: State<'_, AppState>,
    id: String,
    write_categories: Vec<String>,
    allow_new_category: bool,
    allow_uncategorized: bool,
) -> Result<ApiToken, String> {
    tokens::update_scope_impl(
        &state,
        &id,
        &write_categories,
        allow_new_category,
        allow_uncategorized,
    )
}

/// round100：删除一条 token（幂等：不存在返回 false）。**不调 sync** ——
/// 网关在跑时删掉最后一条就是删掉，不现场补一条新的。
#[tauri::command]
pub fn external_api_revoke_token(state: State<'_, AppState>, id: String) -> Result<bool, String> {
    tokens::delete_impl(&state, &id)
}
