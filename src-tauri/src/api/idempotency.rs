//! round99（外部协同 v2）：**幂等**（`Idempotency-Key` 回放）与**乐观锁**（`api_state_version`）的纯逻辑。
//!
//! 口径（契约 `headers.request` / `limits.idempotencyRetentionHours`，设计 §2.4–§2.5）：
//! - `Idempotency-Key` 只对写生效；同 key **同指纹** → 回放首次响应（含 2xx 与 409/422 终态）；
//!   同 key **不同指纹** → 422（不换一个错误码，message 写明 key 被复用）；
//! - **不缓存** 401 / 403 / 429 / 5xx（可重试类：token 可能刚轮换、队列刚满）；
//! - 保留 **24h**；写时顺手清一次（`prune`）。
//!
//! 指纹：`sha256` 太重（不为它加依赖），用 **128 位 FNV-1a**。它只防「内容变了却当成同一次」，
//! 不是安全原语 —— 能拿到 token 的人本来就能直接写。body 先尝试 JSON 规范化
//! （`serde_json::Value` 的键序确定），同一份 JSON 换个键序不会被当成不同请求。

use rusqlite::Connection;

use crate::db;

/// 契约 `limits.idempotencyRetentionHours`
pub const RETENTION_SECS: i64 = 24 * 3600;
/// key 长度上限（契约 `headers.request`：≤128 字符）
pub const MAX_KEY_CHARS: usize = 128;

/// 128 位 FNV-1a（十六进制 32 位）。
pub fn fnv1a_128(bytes: &[u8]) -> String {
    const OFFSET: u128 = 0x6c62272e07bb014262b821756295c58d;
    const PRIME: u128 = 0x0000000001000000000000000000013b;
    let mut hash = OFFSET;
    for b in bytes {
        hash ^= u128::from(*b);
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{hash:032x}")
}

/// 请求指纹：`method + path + 规范化 body`。
///
/// 规范化 = 能解析成 JSON 就按 `serde_json` 的输出（键序确定）再算，否则按原始字节。
pub fn fingerprint(method: &str, target: &str, body: &[u8]) -> String {
    let normalized: Vec<u8> = match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(v) => v.to_string().into_bytes(),
        Err(_) => body.to_vec(),
    };
    let mut buf = Vec::with_capacity(method.len() + target.len() + normalized.len() + 4);
    buf.extend_from_slice(method.as_bytes());
    buf.push(b' ');
    buf.extend_from_slice(target.as_bytes());
    buf.push(b' ');
    buf.extend_from_slice(&normalized);
    fnv1a_128(&buf)
}

/// key 形状：1–128 个可见 ASCII（空 / 控制字符 / 非 ASCII 一律拒）。
pub fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.chars().count() <= MAX_KEY_CHARS
        && key.chars().all(|c| c.is_ascii_graphic())
}

/// 只有**终态**才值得缓存（2xx / 409 / 422）；401/403/429/5xx 允许客户端重试。
pub fn is_terminal(status: u16) -> bool {
    matches!(status, 200..=299 | 409 | 422)
}

/// 幂等查询结果。
#[derive(Debug, Clone, PartialEq)]
pub enum Idem {
    /// 没见过这个 key
    Miss,
    /// 同 key 同指纹 → 原样回放
    Replay { status: u16, body: String },
    /// 同 key 不同指纹 → 422
    Conflict,
}

/// 查一次（不写库）。
pub fn check(conn: &Connection, key: &str, fp: &str) -> Result<Idem, String> {
    match db::get_api_idempotency(conn, key)? {
        None => Ok(Idem::Miss),
        Some(row) if row.fingerprint == fp => {
            Ok(Idem::Replay { status: row.status, body: row.response })
        }
        Some(_) => Ok(Idem::Conflict),
    }
}

/// 记下首次响应（调用方只在「首次 + 终态」时调）。
pub fn remember(
    conn: &Connection,
    key: &str,
    fp: &str,
    status: u16,
    body: &str,
    now: i64,
) -> Result<(), String> {
    db::put_api_idempotency(conn, key, fp, status, body, now)
}

/// 清掉超过保留窗的记录。
pub fn prune(conn: &Connection, now: i64) -> Result<usize, String> {
    db::prune_api_idempotency(conn, now - RETENTION_SECS)
}

// ---------------------------------------------------------------- 乐观锁

/// `api_state_version` 的当前值（坏值当 0）。
pub fn current_version(conn: &Connection) -> Result<i64, String> {
    Ok(db::get_setting(conn, crate::commands::settings::KEY_API_STATE_VERSION)?
        .unwrap_or_default()
        .trim()
        .parse::<i64>()
        .unwrap_or(0))
}

/// 写成功后 +1（单调前进；settings 不在撤销快照里，所以撤销不会把它倒回去）。
///
/// ⚠️ 它与写**不在同一事务**（D5 已接受）：崩溃窗口只会产生一次「假冲突」，不会丢更新。
pub fn bump_version(conn: &Connection) -> Result<i64, String> {
    let next = current_version(conn)?.saturating_add(1);
    db::set_setting(conn, crate::commands::settings::KEY_API_STATE_VERSION, &next.to_string())?;
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 指纹：确定 / 对 method / target / body 敏感 / 键序无关。
    #[test]
    fn test_fingerprint_is_stable_and_normalized() {
        let a = fingerprint("POST", "/v1/tasks", br#"{"title":"a","category":"x"}"#);
        let b = fingerprint("POST", "/v1/tasks", br#"{"category":"x","title":"a"}"#);
        assert_eq!(a, b, "同一份 JSON 换键序不算新请求");
        assert_eq!(a.len(), 32);

        assert_ne!(a, fingerprint("PUT", "/v1/tasks", br#"{"title":"a","category":"x"}"#));
        assert_ne!(a, fingerprint("POST", "/v1/blocks", br#"{"title":"a","category":"x"}"#));
        assert_ne!(a, fingerprint("POST", "/v1/tasks", br#"{"title":"b","category":"x"}"#));
        // 非 JSON：按原始字节
        assert_ne!(fingerprint("POST", "/v1/p", b"a"), fingerprint("POST", "/v1/p", b"b"));
    }

    /// key 形状 / 终态判定。
    #[test]
    fn test_key_and_terminal_rules() {
        assert!(valid_key("w47-2026-11-21-a"));
        assert!(valid_key(&"k".repeat(128)));
        assert!(!valid_key(""));
        assert!(!valid_key(&"k".repeat(129)));
        assert!(!valid_key("键"));
        assert!(!valid_key("a b"), "空格不是 graphic");

        for s in [200, 201, 204, 409, 422] {
            assert!(is_terminal(s), "{s} 应缓存");
        }
        for s in [400, 401, 403, 404, 429, 500] {
            assert!(!is_terminal(s), "{s} 不缓存（可重试）");
        }
    }

    /// 查 / 记 / 冲突 / 24h 清理。
    #[test]
    fn test_check_remember_and_prune() {
        let conn = db::test_conn();
        let fp = fingerprint("POST", "/v1/tasks", br#"{"title":"a"}"#);
        assert_eq!(check(&conn, "k1", &fp).unwrap(), Idem::Miss);

        remember(&conn, "k1", &fp, 200, "{\"ok\":true}", 1_000).unwrap();
        assert_eq!(
            check(&conn, "k1", &fp).unwrap(),
            Idem::Replay { status: 200, body: "{\"ok\":true}".into() }
        );
        let other = fingerprint("POST", "/v1/tasks", br#"{"title":"b"}"#);
        assert_eq!(check(&conn, "k1", &other).unwrap(), Idem::Conflict);

        // 24h 保留：正好过期前留、过后清
        assert_eq!(prune(&conn, 1_000 + RETENTION_SECS).unwrap(), 0, "刚好 24h 还没清");
        assert_eq!(prune(&conn, 1_001 + RETENTION_SECS).unwrap(), 1, "超过 24h 清掉");
        assert_eq!(check(&conn, "k1", &fp).unwrap(), Idem::Miss);
    }

    /// 版本号：坏值当 0；+1 单调前进。
    #[test]
    fn test_version_bump() {
        let conn = db::test_conn();
        assert_eq!(current_version(&conn).unwrap(), 0);
        assert_eq!(bump_version(&conn).unwrap(), 1);
        assert_eq!(bump_version(&conn).unwrap(), 2);
        assert_eq!(current_version(&conn).unwrap(), 2);

        db::set_setting(&conn, crate::commands::settings::KEY_API_STATE_VERSION, "垃圾").unwrap();
        assert_eq!(current_version(&conn).unwrap(), 0, "坏值当 0");
        assert_eq!(bump_version(&conn).unwrap(), 1);
    }
}
