/**
 * round98（外部协同 v1）：把一段文本放进剪贴板 —— **三级兜底**。
 *
 * 为什么不是一行 `navigator.clipboard.writeText`：Tauri 的 WebView2 里这个 API 需要
 * 安全上下文 + 用户手势，权限策略还可能直接拒（`NotAllowedError`）。设置页要把 token 交出去，
 * 复制失败必须**退回到「让用户手动选中」**，不能只弹一句「失败了」。
 *
 * 顺序：Clipboard API → `textarea + execCommand("copy")` → 失败由调用方把明文显示出来。
 * 返回值：true = 已复制（两级任一成功）；false = 都没成。
 */
export async function copyText(text: string): Promise<boolean> {
  if (!text) return false;
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    // 落到下一级
  }
  try {
    const area = document.createElement("textarea");
    area.value = text;
    area.setAttribute("readonly", "");
    area.style.position = "fixed";
    area.style.top = "-1000px";
    area.style.opacity = "0";
    document.body.appendChild(area);
    area.select();
    area.setSelectionRange(0, text.length);
    const ok = document.execCommand("copy");
    area.remove();
    return ok;
  } catch {
    return false;
  }
}
