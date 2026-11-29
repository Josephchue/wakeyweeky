//! round98（外部协同 v1）：`data-changed` 推送的**发射端** —— payload 形状 + emit 助手。
//!
//! v1 只读 → 本批没有调用者（网关不会写库）；round99 的写队列在每批成功后调一次
//! `emit_data_changed`，前端 `stores/datasync.svelte.ts` 已经在监听同一个事件名。
//!
//! 契约：`docs/外部协同/api-contract.json` 的 `events.dataChanged`：
//! `{ batchId: string|null, weeks: int[], tasks: string[], source: "api"|"legacy" }`。

use serde::Serialize;
use tauri::Emitter;

/// 事件名（**唯一常量**：前端 `listen("data-changed")` 与契约 `events.dataChanged.name` 都指它）。
pub const EVENT: &str = "data-changed";

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DataChanged {
    pub batch_id: Option<String>,
    pub weeks: Vec<i64>,
    pub tasks: Vec<String>,
    /// `api` = 网关写；`legacy` = 别的连接直写（round94 的轮询才用这个来源）
    pub source: &'static str,
}

impl DataChanged {
    pub fn api(batch_id: Option<String>, weeks: Vec<i64>, tasks: Vec<String>) -> Self {
        Self { batch_id, weeks, tasks, source: "api" }
    }

    /// `source: "legacy"` 的 payload 只有前端轮询那条路会自己造；Rust 侧留一个对称构造器给测试/以后用。
    #[allow(dead_code)]
    pub fn legacy() -> Self {
        Self { batch_id: None, weeks: Vec::new(), tasks: Vec::new(), source: "legacy" }
    }
}

/// 广播一次「数据变了」。失败只记日志（推送不到 ≠ 写没成功）。
///
/// round99：写队列每批成功后调一次（`write::after_write`）。
pub fn emit_data_changed(app: &tauri::AppHandle, payload: &DataChanged) -> Result<(), String> {
    app.emit(EVENT, payload).map_err(|e| {
        eprintln!("[api] 广播 {EVENT} 失败（忽略）：{e}");
        e.to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_payload_matches_contract_shape() {
        let api = DataChanged::api(Some("ba1".into()), vec![1_790_006_400], vec!["t1".into()]);
        let v = serde_json::to_value(&api).unwrap();
        assert_eq!(v["batchId"], "ba1");
        assert_eq!(v["weeks"], serde_json::json!([1_790_006_400i64]));
        assert_eq!(v["tasks"], serde_json::json!(["t1"]));
        assert_eq!(v["source"], "api");
        assert!(v.get("batch_id").is_none(), "camelCase：不能漏 snake_case");

        let legacy = serde_json::to_value(DataChanged::legacy()).unwrap();
        assert_eq!(legacy["batchId"], serde_json::Value::Null);
        assert_eq!(legacy["weeks"], serde_json::json!([]));
        assert_eq!(legacy["source"], "legacy");
    }

    #[test]
    fn test_event_name_is_the_contract_one() {
        // 前端 `src/lib/ipc/events.ts` 与契约 `events.dataChanged.name` 都必须是这个串；
        // contract-check 的 C16 会再机器对一次（本测试是 Rust 侧的锚）。
        assert_eq!(EVENT, "data-changed");
    }
}
