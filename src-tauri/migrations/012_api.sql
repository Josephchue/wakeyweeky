-- round99（外部协同 v2）：写端点的两张表 —— 幂等回放 + 一 agent 一 token。
--
-- 为什么单独两张表而不是塞 settings：
-- - **幂等**记录是「每个 Idempotency-Key 一行」，settings 是单值键值库，塞进去等于造一个伪数组；
--   而且命中回放要原样吐回**状态码 + body**，需要结构化列。
-- - **token** 从「一个设置键」升级成「多条可单独吊销」，同理。
--
-- 两张表都**不进撤销快照**（`db.rs::SNAPSHOT_TABLES` 不加它们）：
-- - 撤销是「用户数据回到过去」，不该把 token 吊销 / 幂等记录一起倒回去（安全方向；与 `settings` 同一口径）；
-- - 代价写进验收：撤销一次外部批次后，重放同一个 key 仍回放原响应（不会重复写）。
--
-- 迁移是**只加表**：老库平滑升级，回退代码后表留着无害。

-- ---------- 幂等（契约 `headers.request` 的 Idempotency-Key；保留 24h）----------
CREATE TABLE IF NOT EXISTS api_idempotency (
  key         TEXT PRIMARY KEY,   -- 客户端生成的键（≤128 字符；形状校验在路由层）
  fingerprint TEXT NOT NULL,      -- sha256(method + path + 规范化 body)：同 key 不同体 → 422
  status      INTEGER NOT NULL,   -- 首次响应的 HTTP 状态（只缓存终态：2xx / 409 / 422）
  response    TEXT NOT NULL,      -- 首次响应体（原样回放）
  created_at  INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_api_idempotency_created ON api_idempotency(created_at);

-- ---------- 一 agent 一 token（D7=A）----------
-- 明文存 token：与 v1 的 settings 口径一致（设置页可随时复制 / 备份会带走 → 泄露就按条吊销）。
-- `revoked_at` 非空 = 已吊销：留在表里让审计与设置页能看见「这条曾经存在过」。
CREATE TABLE IF NOT EXISTS api_tokens (
  id           TEXT PRIMARY KEY,
  label        TEXT NOT NULL,
  token        TEXT NOT NULL UNIQUE,
  created_at   INTEGER NOT NULL,
  last_used_at INTEGER,
  revoked_at   INTEGER
);

CREATE INDEX IF NOT EXISTS idx_api_tokens_token ON api_tokens(token);

-- ---------- v1 → v2 的平滑升级：把现存的那一个 token 搬进表 ----------
-- round98 把 token 存在 settings 键 `external_api_token`；升级后如果丢掉它，
-- 用户已经配好的脚本会在升级当天全部 401。只搬**形状合法**（32 位十六进制）的值：
-- 坏值不搬（读侧本来就回默认），免得把垃圾带成一条「可用 token」。
INSERT INTO api_tokens (id, label, token, created_at)
SELECT 'legacy-v1', 'v1 token', TRIM(value), CAST(strftime('%s','now') AS INTEGER)
FROM settings
WHERE key = 'external_api_token'
  AND LENGTH(TRIM(value)) = 32
  AND TRIM(value) NOT GLOB '*[^0-9a-fA-F]*'
  AND NOT EXISTS (SELECT 1 FROM api_tokens WHERE token = TRIM(settings.value));
