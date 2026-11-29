-- round100（外部协同 v2 验收修正）：写范围从「全局 3 键」改成「每条 token 自己带」。
--
-- 你的原话（2026-11-29）：
-- - 「每个 token 的可写范围应该都是不一样的」；
-- - 「吊销还留着，既然作废了直接删掉不就好了」。
--
-- 本迁移做四件事：
-- 1. token 表加三列（分类 JSON / 允许新建分类 / 允许写未分类）；
-- 2. 把现在全局生效的写范围**抄进每一条现存 token** —— 升级不改变已有 agent 的权限；
-- 3. 删掉全局 3 个设置键（从本版起没有「全局写范围」，也没有「新建 token 的默认范围」）；
-- 4. 删掉历史上「已吊销」的行（他们本来就无法鉴权）。
--
-- `revoked_at` 列**保留不删**：1.3.0 仍可降级回 1.2.0（旧代码照旧读这张表）。
-- 新代码只认 `revoked_at IS NULL`，并在启动时再清一次非空行（降级期间旧版吊销的行不会复活）。
--
-- 注意：`allow_uncategorized` 在 UI 上就是分类 chips 里的「未分类」那一项（新建 token 默认勾上），
-- 但存储仍是布尔列 —— 不把「未分类」当字符串塞进分类名（用户可能真有一个叫「未分类」的分类）。

ALTER TABLE api_tokens ADD COLUMN write_categories TEXT NOT NULL DEFAULT '[]';
ALTER TABLE api_tokens ADD COLUMN allow_new_category INTEGER NOT NULL DEFAULT 0;
ALTER TABLE api_tokens ADD COLUMN allow_uncategorized INTEGER NOT NULL DEFAULT 0;

-- 升级不改变权限：现有 token 继承当时全局生效的范围。
-- 值域坏值照旧由读侧兜底（scope 判定读到时归一，坏 JSON = 空 = 只读），这里只做原样搬运。
UPDATE api_tokens SET
  write_categories = COALESCE(
    (SELECT value FROM settings WHERE key = 'external_api_write_categories'),
    '[]'
  ),
  allow_new_category = CASE
    WHEN COALESCE((SELECT value FROM settings WHERE key = 'external_api_allow_new_category'), '0') = '1'
    THEN 1 ELSE 0 END,
  allow_uncategorized = CASE
    WHEN COALESCE((SELECT value FROM settings WHERE key = 'external_api_allow_uncategorized'), '0') = '1'
    THEN 1 ELSE 0 END;

DELETE FROM settings WHERE key IN (
  'external_api_write_categories',
  'external_api_allow_new_category',
  'external_api_allow_uncategorized'
);

DELETE FROM api_tokens WHERE revoked_at IS NOT NULL;
