//! round99（外部协同 v2）：**写权限判定** —— 只认用户显式授权的分类（威胁模型 T3）。
//!
//! 口径（契约 `auth.scopes` + `docs/素材库/外部协同API设计.md` §2.3）：
//! - **范围在 token 行上**（round100）：每条 token 自己的可写分类 + 两个开关，互不影响；
//! - 一条命名分类都不勾 = 只能写「未分类」（若未分类也没勾 = 只读）；
//! - 写按「目标块 → 任务 → 分类」派生；`createTask` 直接看新分类；
//! - 分类名不在白名单：
//!   - 库里**不存在** → 需要「允许新建分类」开关（否则 403）；
//!   - 库里已存在 → 403（message 写明是哪个分类）；
//! - `category = null`（含临时块挂的隐藏任务）→ 需要「允许写未分类」开关；
//! - **每次请求现查设置**（改勾选立即生效，不用重发 token）；
//! - **整批判定**：plan 的每一步都先判一遍，任一步越权 → 整批 403（不写一半）。
//!
//! 这里是纯判定 + 两条查库小函数；HTTP（`ApiError`）在调用方组装。

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension};

use crate::db;

/// 当前生效的写范围（从设置读出来的**已归一**快照）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WriteScope {
    pub categories: HashSet<String>,
    pub allow_new_category: bool,
    pub allow_uncategorized: bool,
}

impl WriteScope {
    /// 从 token 行取（round100：**每条 token 自己的范围**）。
    ///
    /// 坏 JSON 在 `db::row_to_api_token` 读侧已经回落成空 = 只读（失败方向收紧）；
    /// 这里不再二次解析设置 —— 全局 3 键已删（迁移 013）。
    pub fn from_token(token: &db::ApiToken) -> Self {
        Self::from_parts(
            token.scope.write_categories.clone(),
            token.scope.allow_new_category,
            token.scope.allow_uncategorized,
        )
    }

    /// 直接构造（迁移 / 测试 / 调用方已归一好的值）。
    pub fn from_parts(categories: Vec<String>, allow_new_category: bool, allow_uncategorized: bool) -> Self {
        Self {
            categories: categories.into_iter().collect(),
            allow_new_category,
            allow_uncategorized,
        }
    }

    /// 判一个分类：`Ok(())` = 可写；`Err(名字)` = 不可写（调用方把名字写进 403 的 message）。
    ///
    /// `known` 是库里现有的分类集合（`existing_categories`）—— 由调用方一次查好传进来，
    /// 批量里不会每步都扫一遍 tasks 表。
    pub fn check(&self, category: Option<&str>, known: &HashSet<String>) -> Result<(), String> {
        match category.map(str::trim).filter(|c| !c.is_empty()) {
            None => {
                if self.allow_uncategorized {
                    Ok(())
                } else {
                    Err("uncategorized".to_string())
                }
            }
            Some(name) => {
                if self.categories.contains(name) {
                    return Ok(());
                }
                if !known.contains(name) && self.allow_new_category {
                    return Ok(());
                }
                Err(name.to_string())
            }
        }
    }
}

/// 库里现有的分类（**含已归档任务上的分类**；与 `/query/categories` 同一份数据源，
/// 但不排除 `ww-temp-hidden-task`：它没有分类，不影响）。
pub fn existing_categories(conn: &Connection) -> Result<HashSet<String>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT DISTINCT TRIM(category) FROM tasks
              WHERE category IS NOT NULL AND TRIM(category) <> ''",
        )
        .map_err(|e| format!("read categories: {e}"))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| format!("read categories: {e}"))?;
    rows.collect::<rusqlite::Result<HashSet<_>>>()
        .map_err(|e| format!("read categories: {e}"))
}

/// 块所属任务的分类；块不存在 → `None`（调用方回 404）。
///
/// 目前调用方走 `WriteCtx::block`（一次拿块 + 分类）；本函数保留与 `category_of_task` 对称，
/// 并被单测直接覆盖（`api::scope` 的派生测试）。
#[allow(dead_code)]
pub fn category_of_block(conn: &Connection, block_id: &str) -> Result<Option<Option<String>>, String> {
    conn.query_row(
        "SELECT t.category FROM blocks b JOIN tasks t ON t.id = b.task_id WHERE b.id = ?1",
        [block_id],
        |r| r.get::<_, Option<String>>(0),
    )
    .optional()
    .map_err(|e| format!("read block category: {e}"))
}

/// 任务的分类；任务不存在 → `None`（调用方回 404）。
pub fn category_of_task(conn: &Connection, task_id: &str) -> Result<Option<Option<String>>, String> {
    conn.query_row("SELECT category FROM tasks WHERE id = ?1", [task_id], |r| {
        r.get::<_, Option<String>>(0)
    })
    .optional()
    .map_err(|e| format!("read task category: {e}"))
}

/// 序列里所有成员块的分类（去重）。删除 / 改序列时用：涉及哪几个分类就要哪几个授权。
pub fn categories_of_sequence(conn: &Connection, sequence_id: &str) -> Result<Vec<Option<String>>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT DISTINCT t.category
               FROM sequence_members m
               JOIN blocks b ON b.id = m.block_id
               JOIN tasks t ON t.id = b.task_id
              WHERE m.sequence_id = ?1",
        )
        .map_err(|e| format!("read sequence categories: {e}"))?;
    let rows = stmt
        .query_map([sequence_id], |r| r.get::<_, Option<String>>(0))
        .map_err(|e| format!("read sequence categories: {e}"))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| format!("read sequence categories: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(cats: &[&str], allow_new: bool, allow_uncat: bool) -> WriteScope {
        WriteScope::from_parts(
            cats.iter().map(|c| c.to_string()).collect(),
            allow_new,
            allow_uncat,
        )
    }

    /// 三态：默认只读 / 勾一个分类 / 两个开关。—— 去掉任何一条判定，下面的断言都会红。
    #[test]
    fn test_scope_three_states() {
        let known: HashSet<String> = ["学业 OS", "工作"].iter().map(|s| s.to_string()).collect();

        // 默认：一个都不许写（连已有分类也拒）
        let none = scope(&[], false, false);
        assert_eq!(none.check(Some("学业 OS"), &known), Err("学业 OS".to_string()));
        assert_eq!(none.check(None, &known), Err("uncategorized".to_string()));

        // 勾了「学业 OS」：它可写，别的已有分类仍拒，未分类仍拒
        let one = scope(&["学业 OS"], false, false);
        assert!(one.check(Some("学业 OS"), &known).is_ok());
        assert!(one.check(Some(" 学业 OS "), &known).is_ok(), "两头空白不影响");
        assert_eq!(one.check(Some("工作"), &known), Err("工作".to_string()));
        assert_eq!(one.check(Some("健康"), &known), Err("健康".to_string()), "新分类默认拒");
        assert_eq!(one.check(None, &known), Err("uncategorized".to_string()));

        // 打开「允许新建分类」：新分类可写；已有但没勾的分类仍拒（不因为开关打开就放宽）
        let new_ok = scope(&["学业 OS"], true, false);
        assert!(new_ok.check(Some("健康"), &known).is_ok());
        assert_eq!(new_ok.check(Some("工作"), &known), Err("工作".to_string()));

        // 打开「允许写未分类」
        let uncat_ok = scope(&[], false, true);
        assert!(uncat_ok.check(None, &known).is_ok());
        assert!(uncat_ok.check(Some("   "), &known).is_ok(), "空白分类按未分类算");
    }

    /// token 行 → 快照：每条 token 各带各的范围；坏 JSON 由 db 读侧回落成空（只读）。
    #[test]
    fn test_scope_from_token() {
        let conn = db::test_conn();
        let t = db::insert_api_token(
            &conn,
            "t1",
            "学业OS",
            &"a".repeat(32),
            &db::ApiTokenScope {
                write_categories: vec!["学业 OS".into()],
                allow_new_category: true,
                allow_uncategorized: false,
            },
            1_000,
        )
        .unwrap();
        let s = WriteScope::from_token(&t);
        assert!(s.categories.contains("学业 OS"));
        assert!(s.allow_new_category);
        assert!(!s.allow_uncategorized);

        let other = db::insert_api_token(
            &conn,
            "t2",
            "茶话会",
            &"b".repeat(32),
            &db::ApiTokenScope { write_categories: vec![], allow_new_category: false, allow_uncategorized: true },
            1_001,
        )
        .unwrap();
        let o = WriteScope::from_token(&other);
        assert!(o.categories.is_empty());
        assert!(!o.allow_new_category);
        assert!(o.allow_uncategorized);

        // 手改库塞坏 JSON → 读出来是空范围（不能扩权）
        conn.execute("UPDATE api_tokens SET write_categories = '{断' WHERE id = 't2'", [])
            .unwrap();
        let broken = db::load_api_token(&conn, "t2").unwrap().unwrap();
        assert!(WriteScope::from_token(&broken).categories.is_empty(), "坏值不能扩权");
    }

    /// 派生：块 → 任务 → 分类；缺失对象回 None（调用方 404）；序列取全部成员。
    #[test]
    fn test_category_derivation() {
        let conn = db::test_conn();
        let t = db::create_task(&conn, "线代", Some("学业 OS")).unwrap();
        let b = db::create_block(&conn, &t.id, 1_000, 2_800).unwrap();

        assert_eq!(category_of_block(&conn, &b.id).unwrap(), Some(Some("学业 OS".to_string())));
        assert_eq!(category_of_task(&conn, &t.id).unwrap(), Some(Some("学业 OS".to_string())));
        assert_eq!(category_of_block(&conn, "nope").unwrap(), None);
        assert_eq!(category_of_task(&conn, "nope").unwrap(), None);

        let t2 = db::create_task(&conn, "跑步", None).unwrap();
        assert_eq!(category_of_task(&conn, &t2.id).unwrap(), Some(None), "未分类 = Some(None)");

        let known = existing_categories(&conn).unwrap();
        assert!(known.contains("学业 OS"));
        assert!(!known.contains("跑步"), "未分类不该出现在现有分类集合里");
    }

    /// 序列：全部成员的分类都要在结果里（去重）。
    #[test]
    fn test_sequence_categories() {
        let conn = db::test_conn();
        let a = db::create_task(&conn, "A", Some("学业 OS")).unwrap();
        let b = db::create_task(&conn, "B", Some("工作")).unwrap();
        let ba = db::create_block(&conn, &a.id, 1_000, 2_800).unwrap();
        let bb = db::create_block(&conn, &b.id, 4_000, 5_800).unwrap();
        let seq = db::create_sequence(&conn, "一环", &[ba.id.clone(), bb.id.clone()]).unwrap();

        let mut cats = categories_of_sequence(&conn, &seq.id).unwrap();
        cats.sort();
        assert_eq!(cats, vec![Some("学业 OS".to_string()), Some("工作".to_string())]);
        assert!(categories_of_sequence(&conn, "nope").unwrap().is_empty());
    }
}
