import { call } from "./call";
import type { Settings } from "./types";

/**
 * v2 ④ 的设置命令（round44 才补做）。**白名单以 `src-tauri/src/commands/settings.rs` 的
 * `KNOWN_KEYS` 为准**（round69 起 **36 键**：理智值 / 提醒 / 免打扰 / 计划任务 / Backlog 栏宽与视图记忆 /
 * 16 个功能开关 + 模板建议 / 全局快捷键 / 外观布局三个 / 成就两键 / 每周重复）——
 * 非白名单键后端直接拒；值也由后端校验（非法值报中文错误、不落库）。
 */
export function getSettings(): Promise<Settings> {
  return call<Settings>("get_settings");
}

/** 写一个已知键；值也由后端校验（非法值报中文错误、不落库） */
export function setSetting(key: string, value: string): Promise<void> {
  return call<void>("set_setting", { key, value });
}

/**
 * round81（3.1c₁ · 深-03）：`ui_locale=system` 时问后端要**系统语言标签**（BCP-47，如 `zh-CN` / `en-GB`）。
 * 前端先用 `navigator.language` 同步渲染；启动后用这个标签后台校准**界面语言与时间格式**（同一来源）。
 */
export function systemLocale(): Promise<string> {
  return call<string>("system_locale");
}

/**
 * round82（3.1c₂ · 淡-05）：夜间档跨界 —— 让后端按**库里**的档位 + 时段 + 当前时刻重解析窗口主题。
 * **不写任何设置**（与 `set_setting` 不同）；`ui_theme != night` 时等于重放当前档（幂等）。
 */
export function refreshWindowTheme(): Promise<void> {
  return call<void>("refresh_window_theme");
}

/**
 * round79（78-01）：**恢复默认设置** —— 后端把白名单键删掉（= 下次读取落回默认值）；
 * **保留界面语言**、**不碰数据**；后端同时把副作用（托盘 / 快捷键 / 主题…）回放一遍。
 */
export function resetSettings(): Promise<void> {
  return call<void>("reset_settings");
}

/** round98（外部协同 v1）：网关的监听状态（实际端口 / 错误）。 */
export interface ExternalApiStatus {
  running: boolean;
  port: number;
  error: string | null;
}

/** round98：设置页打开时 / 改完开关后问一次（不读设置原文）。 */
export function externalApiStatus(): Promise<ExternalApiStatus> {
  return call<ExternalApiStatus>("external_api_status");
}

/** round98：一键轮换 token（返回新值；旧 token 下一个请求就 401）。 */
export function rotateExternalApiToken(): Promise<string> {
  return call<string>("external_api_rotate_token");
}

/** round100：一条 token（`token` 是明文，设置页可复制；写范围跟着这一条走）。 */
export interface ApiTokenRow {
  id: string;
  label: string;
  token: string;
  createdAt: number;
  lastUsedAt: number | null;
  /** 1.2.0 降级期间可能留下的旧字段；新代码不写，界面上不再显示「已吊销」。 */
  revokedAt: number | null;
  writeCategories: string[];
  allowNewCategory: boolean;
  /** UI 上就是分类 chips 里的「未分类」（新建默认勾）。 */
  allowUncategorized: boolean;
}

/** round100：全部**有效** token（新的在后；删了就没了）。 */
export function externalApiTokens(): Promise<ApiTokenRow[]> {
  return call<ApiTokenRow[]>("external_api_tokens");
}

/** round100：新建一条（标签 1–40 字；空 = `新建 token N`；写范围一次带上）。 */
export function createExternalApiToken(
  label: string,
  writeCategories: string[],
  allowNewCategory: boolean,
  allowUncategorized: boolean,
): Promise<ApiTokenRow> {
  return call<ApiTokenRow>("external_api_create_token", {
    label,
    writeCategories,
    allowNewCategory,
    allowUncategorized,
  });
}

/** round100：改某条 token 的写范围（其余 token 不受影响）。 */
export function updateExternalApiTokenScope(
  id: string,
  writeCategories: string[],
  allowNewCategory: boolean,
  allowUncategorized: boolean,
): Promise<ApiTokenRow> {
  return call<ApiTokenRow>("external_api_update_token_scope", {
    id,
    writeCategories,
    allowNewCategory,
    allowUncategorized,
  });
}

/** round100：删除一条（幂等：不存在返回 false；不现场补一条）。 */
export function deleteExternalApiToken(id: string): Promise<boolean> {
  return call<boolean>("external_api_revoke_token", { id });
}
