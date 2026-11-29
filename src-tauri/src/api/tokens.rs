//! round99（外部协同 v2 · D7=A）：**一 agent 一 token** —— 生成 / 列表 / 删除 / `last_used` 节流。
//! round100（验收修正）：**删除式吊销** · 每 token 自己的写范围 · 空标签 = `新建 token N`。
//!
//! 口径（你 2026-11-29 手测）：
//! - 每条 token 有标签（审计与撤销提示都靠它归属）、创建时间、最后使用时间、**自己的写范围**；
//! - 吊销 = **删行**（列表里不留「已吊销」）；删了就是删了，网关在跑时不会当场补一条；
//! - 空标签按**最小未用编号**生成 `新建 token N`（英文界面 `New token N`；标签是用户数据，存下来不翻译）；
//! - 新 token 默认只勾「未分类」（`allow_uncategorized = true`），命名分类一个不给、允许新建分类关。
//!
//! 表与读写实现在 `db.rs`（`api_tokens`，迁移 012/013）；本文件是**命令层的纯逻辑**（可单测，不依赖 `AppHandle`）。
//! 鉴权（逐条比较）在 `auth.rs`；IPC 在 `commands/api.rs`。

use std::collections::HashSet;

use rusqlite::Connection;

use crate::api::new_token;
use crate::db::{self, ApiToken};
use crate::i18n;
use crate::AppState;

/// 标签长度上限（与分类名同一口径：40 字）。
pub const MAX_TOKEN_LABEL_CHARS: usize = 40;
/// `last_used_at` 的写库节流：60 秒内不重复写（否则每个请求都在写库）。
pub const LAST_USED_GAP_SECS: i64 = 60;

/// 新 token 的默认写范围：**只勾「未分类」**（命名分类空、允许新建分类关）。
pub fn default_scope() -> (Vec<String>, bool, bool) {
    (Vec::new(), false, true)
}

/// 规范标签：trim → 空时用「新建 token N」（最小未用编号）→ 长度不超过 40 字。
pub fn normalize_label(conn: &Connection, raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let label = if trimmed.is_empty() {
        next_default_label(conn)?
    } else {
        trimmed.to_string()
    };
    if label.chars().count() > MAX_TOKEN_LABEL_CHARS {
        return Err(format!("token label too long (max {MAX_TOKEN_LABEL_CHARS} chars)"));
    }
    Ok(label)
}

/// `新建 token N` / `New token N`：取**最小未用编号**（删了 2，下次还填 2，不会撞名）。
fn next_default_label(conn: &Connection) -> Result<String, String> {
    let mut stmt = conn
        .prepare("SELECT label FROM api_tokens")
        .map_err(|e| format!("read token labels: {e}"))?;
    let labels: HashSet<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| format!("read token labels: {e}"))?
        .collect::<rusqlite::Result<HashSet<_>>>()
        .map_err(|e| format!("read token labels: {e}"))?;
    for n in 1..=9_999 {
        let candidate = i18n::fill(i18n::msg::UI_EXTERNAL_API_36, &[("n", n.to_string())]);
        if !labels.contains(&candidate) {
            return Ok(candidate);
        }
    }
    Err("could not find a free default token label".to_string())
}

/// 分类列表归一（与设置层同一条规范化器：trim / 非空 / ≤40 字 / 去重 / ≤200 项）。
pub fn normalize_categories(names: &[String]) -> Result<Vec<String>, String> {
    let raw = serde_json::to_string(names).map_err(|e| format!("encode categories: {e}"))?;
    let canonical = crate::commands::settings::normalize_api_write_categories(&raw)
        .ok_or_else(|| "invalid token write categories".to_string())?;
    serde_json::from_str(&canonical).map_err(|e| format!("decode categories: {e}"))
}

/// 生成一条**唯一**的 token（32 位 hex）；极端碰撞时换一个，最多试 8 次。
fn unique_token(conn: &Connection) -> Result<String, String> {
    for _ in 0..8 {
        let candidate = new_token();
        let exists: Option<String> = conn
            .query_row("SELECT id FROM api_tokens WHERE token = ?1", [&candidate], |r| r.get(0))
            .ok();
        if exists.is_none() {
            return Ok(candidate);
        }
    }
    Err("could not generate a unique token".to_string())
}

/// 在一条连接上建 token（IPC 与 `api::sync` 自动补 token 共用；标签空 = 自动编号）。
pub fn create_in(
    conn: &Connection,
    label: &str,
    categories: &[String],
    allow_new_category: bool,
    allow_uncategorized: bool,
    at: i64,
) -> Result<ApiToken, String> {
    let label = normalize_label(conn, label)?;
    let scope = db::ApiTokenScope {
        write_categories: normalize_categories(categories)?,
        allow_new_category,
        allow_uncategorized,
    };
    let token = unique_token(conn)?;
    let id = uuid::Uuid::new_v4().to_string();
    db::insert_api_token(conn, &id, &label, &token, &scope, at)
}

/// 新 token（默认范围：只勾未分类）。
pub fn create_impl(
    state: &AppState,
    label: &str,
    categories: &[String],
    allow_new_category: bool,
    allow_uncategorized: bool,
    at: i64,
) -> Result<ApiToken, String> {
    let conn = state.db.lock().map_err(|e| e.to_string())?;
    create_in(
        &conn,
        label,
        categories,
        allow_new_category,
        allow_uncategorized,
        at,
    )
}

/// 自动补一条（`api::sync`：开启网关但一条有效 token 都没有时）—— 默认标签 + 默认范围。
pub fn create_default_in(conn: &Connection, at: i64) -> Result<ApiToken, String> {
    let (categories, allow_new, allow_uncat) = default_scope();
    create_in(conn, "", &categories, allow_new, allow_uncat, at)
}

/// 全部有效 token（新的在后；已吊销行由迁移 / 启动清理，不再出现）。
pub fn list_impl(state: &AppState) -> Result<Vec<ApiToken>, String> {
    let conn = state.db.lock().map_err(|e| e.to_string())?;
    db::list_api_tokens(&conn)
}

/// 删除一条；不存在返回 false（幂等）。
pub fn delete_impl(state: &AppState, id: &str) -> Result<bool, String> {
    let conn = state.db.lock().map_err(|e| e.to_string())?;
    db::delete_api_token(&conn, id)
}

/// 改一条 token 的写范围；行不存在 → 报错（IPC 回给前端）。
pub fn update_scope_impl(
    state: &AppState,
    id: &str,
    categories: &[String],
    allow_new_category: bool,
    allow_uncategorized: bool,
) -> Result<ApiToken, String> {
    let scope = db::ApiTokenScope {
        write_categories: normalize_categories(categories)?,
        allow_new_category,
        allow_uncategorized,
    };
    let conn = state.db.lock().map_err(|e| e.to_string())?;
    db::update_api_token_scope(&conn, id, &scope)?
        .ok_or_else(|| "token not found".to_string())
}

/// 「全部作废 + 换一条新的」—— v1 的「轮换」在 v2 的等价语义（泄漏时最稳的一刀）。
pub fn rotate_impl(state: &AppState, at: i64) -> Result<ApiToken, String> {
    let conn = state.db.lock().map_err(|e| e.to_string())?;
    db::delete_all_api_tokens(&conn)?;
    create_default_in(&conn, at)
}

/// 记一次使用（节流 60 秒）。鉴权通过后调；失败只记日志，不影响请求。
///
/// 网关请求路径直接调 `db::touch_api_token`（它已经在锁里）；这个口留给**拿得到 `AppState`**
/// 的调用方（例如以后 CLI / 测试），所以本批暂时只有单测用。
#[allow(dead_code)]
pub fn touch_impl(state: &AppState, id: &str, at: i64) {
    match state.db.lock() {
        Ok(conn) => {
            if let Err(e) = db::touch_api_token(&conn, id, at, LAST_USED_GAP_SECS) {
                eprintln!("[api] touch token 失败（忽略）：{e}");
            }
        }
        Err(e) => eprintln!("[api] token 锁中毒（忽略）：{e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::history::History;
    use std::sync::Mutex;

    fn state() -> AppState {
        AppState { db: Mutex::new(db::test_conn()), history: Mutex::new(History::default()) }
    }

    fn default_label(n: usize) -> String {
        i18n::fill(i18n::msg::UI_EXTERNAL_API_36, &[("n", n.to_string())])
    }

    /// 生成：32 位 hex；标签 trim；**空标签 = 新建 token N（最小未用编号）**；太长拒。
    #[test]
    fn test_create_token_shape_and_default_label() {
        let st = state();
        let a = create_impl(&st, "  学业OS  ", &[], false, true, 1_000).expect("建 token");
        assert_eq!(a.label, "学业OS");
        assert_eq!(a.token.len(), 32, "128 bit = 32 hex");
        assert!(a.token.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(a.created_at, 1_000);
        assert!(a.last_used_at.is_none());
        assert!(a.revoked_at.is_none());
        assert!(a.scope.write_categories.is_empty());
        assert!(!a.scope.allow_new_category, "默认不给新建分类");
        assert!(a.scope.allow_uncategorized, "默认勾「未分类」");

        let b = create_impl(&st, "   ", &[], false, true, 1_001).expect("空标签自动编号");
        assert_eq!(b.label, default_label(1));
        let c = create_impl(&st, "", &[], false, true, 1_002).expect("再来一条");
        assert_eq!(c.label, default_label(2));
        assert_ne!(a.token, b.token, "两条 token 必须不同");

        // 删掉中间那条 → 下次仍填 2（最小未用，不撞名）
        assert!(delete_impl(&st, &c.id).unwrap());
        let d = create_impl(&st, "", &[], false, true, 1_003).unwrap();
        assert_eq!(d.label, default_label(2));

        let too_long = "x".repeat(MAX_TOKEN_LABEL_CHARS + 1);
        assert!(create_impl(&st, &too_long, &[], false, true, 1_004).is_err(), "超长标签要拒");
    }

    /// 写范围按 token：两条各带各的分类，互不影响；改一条不动另一条。
    #[test]
    fn test_scope_is_per_token() {
        let st = state();
        let a = create_impl(&st, "学业OS", &["学业".into()], false, false, 1_000).unwrap();
        let b = create_impl(&st, "茶话会", &["akjhf".into()], true, false, 1_001).unwrap();
        assert_eq!(a.scope.write_categories, vec!["学业"]);
        assert_eq!(b.scope.write_categories, vec!["akjhf"]);
        assert!(b.scope.allow_new_category);

        let a2 = update_scope_impl(&st, &a.id, &["工作".into()], true, true).unwrap();
        assert_eq!(a2.scope.write_categories, vec!["工作"]);
        assert!(a2.scope.allow_new_category && a2.scope.allow_uncategorized);

        let rows = list_impl(&st).unwrap();
        let got = |id: &str| rows.iter().find(|t| t.id == id).unwrap();
        assert_eq!(got(&b.id).scope.write_categories, vec!["akjhf"], "改 A 不能动 B");
        assert!(!got(&b.id).scope.allow_uncategorized);
        assert!(update_scope_impl(&st, "不存在", &[], false, false).is_err());
    }

    /// 删除式吊销：删了就从列表消失；重复删除返回 false；不会自动补一条。
    #[test]
    fn test_delete_not_revoke() {
        let st = state();
        let a = create_impl(&st, "a", &[], false, true, 1_000).unwrap();
        let b = create_impl(&st, "b", &[], false, true, 1_001).unwrap();
        assert_eq!(list_impl(&st).unwrap().len(), 2);

        assert!(delete_impl(&st, &a.id).unwrap());
        assert!(!delete_impl(&st, &a.id).unwrap(), "重复删除返回 false");
        assert!(!delete_impl(&st, "不存在").unwrap());
        let all = list_impl(&st).unwrap();
        assert_eq!(all.len(), 1, "删了就没了，不留已吊销行");
        assert_eq!(all[0].id, b.id);
    }

    /// 轮换：删光 + 只剩一条新的（默认标签 / 默认范围）。
    #[test]
    fn test_rotate_replaces_everything() {
        let st = state();
        let a = create_impl(&st, "a", &["学业".into()], true, true, 1_000).unwrap();
        let b = create_impl(&st, "b", &[], false, false, 1_001).unwrap();
        let fresh = rotate_impl(&st, 2_000).expect("轮换");
        assert_ne!(fresh.token, a.token);
        assert_ne!(fresh.token, b.token);
        assert_eq!(fresh.scope.write_categories, Vec::<String>::new(), "轮换后回到默认范围");
        assert!(!fresh.scope.allow_new_category);
        assert!(fresh.scope.allow_uncategorized);
        assert_eq!(fresh.label, default_label(1), "删光后编号从 1 重新来");

        let all = list_impl(&st).unwrap();
        assert_eq!(all.len(), 1, "只剩新的一条");
        assert_eq!(all[0].id, fresh.id);
    }

    /// `last_used` 节流：60 秒内第二次不写。
    #[test]
    fn test_touch_is_throttled() {
        let st = state();
        let t = create_impl(&st, "a", &[], false, true, 1_000).unwrap();
        touch_impl(&st, &t.id, 1_000);
        touch_impl(&st, &t.id, 1_030);
        let mid = list_impl(&st).unwrap()[0].last_used_at;
        assert_eq!(mid, Some(1_000), "30 秒内不重复写");
        touch_impl(&st, &t.id, 1_061);
        assert_eq!(list_impl(&st).unwrap()[0].last_used_at, Some(1_061));
    }
}
