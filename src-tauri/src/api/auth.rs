//! round98（外部协同 v1）：鉴权三件 —— **纯函数**，不碰 HTTP / DB，单测直接喂字符串。
//!
//! 口径（契约 `transport` / `auth` + 威胁模型 T1/T2）：
//! - 只认 loopback：`Host` 必须是 `127.0.0.1:<port>` 或 `localhost:<port>`（防 DNS rebinding）；
//! - 带 `Origin` 的请求直接拒（浏览器跨站请求一定带 Origin；curl / Python 脚本不带）；
//! - `Authorization: Bearer <token>`，缺失 / 错误**一律 401**（不区分，防枚举），比较走常量时间。

/// Host 白名单：只认当前监听端口上的两个 loopback 写法。
///
/// 注意端口必须**精确匹配**：`127.0.0.1` 不带端口、或写成别的端口都算失败
/// （否则一串 host 就能绕进来看别的本机服务）。
pub fn host_ok(host: &str, port: u16) -> bool {
    // Host 头按 RFC 大小写不敏感；逐字比较（不做子串 / 后缚匹配）
    host.eq_ignore_ascii_case(&format!("127.0.0.1:{port}"))
        || host.eq_ignore_ascii_case(&format!("localhost:{port}"))
}

/// 只要请求带了非空 `Origin` 就拒（浏览器一定带；我们没有任何跨站用途）。
pub fn origin_ok(origin: Option<&str>) -> bool {
    match origin {
        None => true,
        Some(o) => o.trim().is_empty(),
    }
}

/// 从「当前有效 token 行」里认出请求带的是哪一条（**常量时间**比较）。
///
/// round99（D7=A）：token 不再是一个值，而是表里的多行 —— 这里返回命中的那一行
/// （携带 `id` / `label`，审计归属与 `/whoami` 都靠它）。
///
/// 常量时间的两条口径：
/// - 逐字节 XOR 累计后一次性判断，不提前 return 泄露前缀；
/// - **遍历全部行**，命中也继续比（否则「第几条命中」的耗时能暴露是哪条 token）。
pub fn identify<'a>(
    rows: &'a [crate::db::ApiToken],
    authorization: Option<&str>,
) -> Option<&'a crate::db::ApiToken> {
    let got = authorization?.strip_prefix("Bearer ")?;
    if got.is_empty() {
        return None; // 空凭据谁都进不来（不会出现「空 token 放行」）
    }
    let mut hit: Option<&crate::db::ApiToken> = None;
    for row in rows {
        if row.token.is_empty() {
            continue; // 防御：表里不该有空 token；有也不算匹配
        }
        let expected = row.token.as_bytes();
        let presented = got.as_bytes();
        let mut diff: u8 = u8::from(expected.len() != presented.len());
        for (a, b) in expected.iter().zip(presented.iter()) {
            diff |= a ^ b;
        }
        if diff == 0 {
            hit = Some(row);
        }
    }
    hit
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Host：精确匹配当前端口；大小写不敏感（Host 头按 RFC 不分大小写）。
    #[test]
    fn test_host_whitelist() {
        assert!(host_ok("127.0.0.1:39123", 39123));
        assert!(host_ok("localhost:39123", 39123));
        assert!(host_ok("LOCALHOST:39123", 39123), "Host 大小写不敏感");
        // 去掉这条检查就会放行的那些：
        assert!(!host_ok("evil.example:39123", 39123), "外部域名必须拒");
        assert!(!host_ok("127.0.0.1:39124", 39123), "端口不对必须拒");
        assert!(!host_ok("127.0.0.1", 39123), "不带端口必须拒");
        assert!(!host_ok("127.0.0.1:39123.evil", 39123), "后缀拼贴必须拒");
        assert!(!host_ok("", 39123));
    }

    /// Origin：没有可以；空串可以；任何非空值都拒。
    #[test]
    fn test_origin_rejected() {
        assert!(origin_ok(None));
        assert!(origin_ok(Some("")));
        assert!(origin_ok(Some("   ")));
        assert!(!origin_ok(Some("http://127.0.0.1:39123")), "本机网页也算浏览器");
        assert!(!origin_ok(Some("null")), "file:// 的 Origin 是 null");
        assert!(!origin_ok(Some("https://evil.example")));
    }

    fn row(id: &str, label: &str, token: &str, revoked: bool) -> crate::db::ApiToken {
        crate::db::ApiToken {
            id: id.into(),
            label: label.into(),
            token: token.into(),
            created_at: 1_000,
            last_used_at: None,
            revoked_at: if revoked { Some(2_000) } else { None },
            scope: Default::default(),
        }
    }

    /// 多 token：只有 `Bearer <某条有效 token>` 能过；缺失 / 错 scheme / 错值 / 空表都拒。
    ///
    /// 调用方只把**有效**行喂进来（`db::active_api_tokens`），所以这里不需要再判吊销。
    #[test]
    fn test_identify_among_multiple_tokens() {
        let a = "0123456789abcdef0123456789abcdef"; // privacy-scan:allow —— 测试用假 token
        let b = "fedcba9876543210fedcba9876543210"; // privacy-scan:allow —— 测试用假 token
        let rows = vec![row("t1", "学业OS", a, false), row("t2", "cursor", b, false)];

        let hit_a = identify(&rows, Some(&format!("Bearer {a}"))).expect("第一条该命中");
        assert_eq!((hit_a.id.as_str(), hit_a.label.as_str()), ("t1", "学业OS"));
        let hit_b = identify(&rows, Some(&format!("Bearer {b}"))).expect("第二条该命中");
        assert_eq!(hit_b.id, "t2");

        assert!(identify(&rows, None).is_none(), "没头必须拒");
        assert!(identify(&rows, Some(a)).is_none(), "少了 Bearer 前缀必须拒");
        assert!(identify(&rows, Some(&format!("bearer {a}"))).is_none(), "scheme 大小写敏感");
        assert!(identify(&rows, Some("Bearer ")).is_none(), "空值必须拒");
        assert!(
            identify(&rows, Some("Bearer 0123456789abcdef0123456789abcdee")).is_none(),
            "只差最后一位也必须拒"
        );
        assert!(identify(&[], Some(&format!("Bearer {a}"))).is_none(), "没有 token 时谁都不能进");
        assert!(
            identify(&[row("t3", "空", "", false)], Some("Bearer ")).is_none(),
            "表里混进空 token 也不能放行"
        );
    }

    /// 去掉 Host 检查 / Origin 检查 / token 检查，对应上面的断言就会失败 —— 这就是本文件的「先证红」。
    #[test]
    fn test_checks_are_not_decorative() {
        // 三个判据各取一个反例：任何一条被删掉，这里都会红。
        assert!(!host_ok("evil.example:39123", 39123));
        assert!(!origin_ok(Some("http://evil.example")));
        let rows = vec![row("t1", "a", "0123456789abcdef0123456789abcdef", false)];
        assert!(identify(&rows, Some("Bearer nope")).is_none());
    }
}
