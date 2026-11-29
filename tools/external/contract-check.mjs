/**
 * round97（外部协同设计）：契约校验器。
 *
 * 契约 = `docs/外部协同/api-contract.json`。它必须**能被机器证明**三件事：
 *  ① 说「复用现有命令」的条目，那个命令真在 `invoke_handler` 里（不是拍脑袋写的名字）；
 *  ② 说「只读」的条目，映射到的命令**真的不写库**（用 rust-commands.mjs 的可达集判）；
 *  ③ 九类能力齐全、没有把系统命令（换库/设置/撤销）偷偷放进契约。
 *
 * 用法：
 *   node tools/external/contract-check.mjs            # 校验仓库里的契约
 *   node tools/external/contract-check.mjs --self-test # 先证明「坏契约会红」（规矩 29）
 *   node tools/external/contract-check.mjs --json
 *
 * 退出码：0 = 全 PASS；1 = 有 FAIL。
 */

import fs from "node:fs";
import { execFileSync } from "node:child_process";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { extract, registeredCommands } from "./rust-commands.mjs";

const CONTRACT = "docs/外部协同/api-contract.json";
const CAPABILITIES = ["read", "create", "update", "delete", "batch", "status", "refresh", "audit", "auth"];

const REQUIRED_TOP = [
  "contractVersion",
  "basePath",
  "transport",
  "auth",
  "errors",
  "capabilities",
  "commands",
  "limits",
];

/** 双向一致检查的说明文字（抽出来是为了不写嵌套三元 —— 读起来也清楚）。 */
function describeDiff(missing, extra, okText) {
  if (missing.length) return `契约有、实现没有：${missing.join(", ")}`;
  if (extra.length) return `实现有、契约没有：${extra.join(", ")}`;
  return okText;
}

function check(contract, ctx) {
  const out = [];
  const add = (id, name, ok, detail) => out.push({ id, name, ok, detail });
  const commands = Array.isArray(contract.commands) ? contract.commands : [];
  const ids = new Set(commands.map((c) => c.id));
  const errorCodes = new Set((contract.errors ?? []).map((e) => e.code));
  const excluded = new Set((contract.excluded ?? []).map((e) => e.mapTo));
  const byId = new Map(ctx.rows.map((r) => [r.entry, r]));

  // C2 顶层必备键 + 只绑 loopback
  const missingTop = REQUIRED_TOP.filter((k) => !(k in contract));
  const bindOk = contract.transport?.bind === "127.0.0.1";
  add(
    "C2",
    "顶层必备键 + 只绑 loopback",
    missingTop.length === 0 && bindOk,
    missingTop.length ? `缺 ${missingTop.join(", ")}` : bindOk ? "8 个键齐全 · bind=127.0.0.1" : `bind=${contract.transport?.bind}（必须是 127.0.0.1）`,
  );

  // C3 九类能力（**双向**：列出的存在，每条命令也必须恰好归到一个能力下）
  const caps = Object.keys(contract.capabilities ?? {});
  const missingCaps = CAPABILITIES.filter((c) => !caps.includes(c));
  const badCapRefs = [];
  const capSeen = new Map();
  for (const [cap, list] of Object.entries(contract.capabilities ?? {})) {
    for (const id of list) {
      capSeen.set(id, (capSeen.get(id) ?? 0) + 1);
      const cmd = commands.find((c) => c.id === id);
      if (!cmd) badCapRefs.push(`${cap} → ${id}（命令不存在）`);
      else if (cmd.capability !== cap) badCapRefs.push(`${cap} → ${id}（命令自述是 ${cmd.capability}）`);
    }
  }
  const unlisted = commands.filter((c) => !capSeen.has(c.id)).map((c) => c.id);
  const listedTwice = [...capSeen.entries()].filter(([, n]) => n > 1).map(([id]) => id);
  add(
    "C3",
    "九类能力覆盖（双向）",
    missingCaps.length === 0 && badCapRefs.length === 0 && unlisted.length === 0 && listedTwice.length === 0,
    missingCaps.length
      ? `缺能力 ${missingCaps.join(", ")}`
      : badCapRefs.length
        ? badCapRefs.slice(0, 3).join(" / ")
        : unlisted.length
          ? `命令不在任何能力下：${unlisted.slice(0, 4).join(", ")}`
          : listedTwice.length
            ? `命令被列了多次：${listedTwice.join(", ")}`
            : `9/9 · 每条命令恰好归一个能力（${[...capSeen.values()].reduce((a, b) => a + b, 0)} 条）`,
  );

  // C4 id 唯一 + method+path 唯一（只允许 plan 的 dryRun 对）
  const dupIds = [...ids].filter((id) => commands.filter((c) => c.id === id).length > 1);
  const routeSeen = new Map();
  const dupRoutes = [];
  for (const c of commands) {
    const key = `${c.method} ${c.path}`;
    if (routeSeen.has(key)) {
      const prev = routeSeen.get(key);
      const allowed = new Set(["plan.validate", "plan.apply"]);
      if (!(allowed.has(prev) && allowed.has(c.id))) dupRoutes.push(key);
    }
    routeSeen.set(key, c.id);
  }
  add(
    "C4",
    "id / 路由唯一",
    dupIds.length === 0 && dupRoutes.length === 0,
    dupIds.length ? `重复 id：${dupIds.join(", ")}` : dupRoutes.length ? `重复路由：${dupRoutes.join(", ")}` : `${commands.length} 条，id 与路由均唯一（plan 的 dryRun 对除外）`,
  );

  // C5 existing ⇒ mapTo 可解析
  const badMap = [];
  for (const c of commands.filter((c) => c.implementation === "existing")) {
    if (!Array.isArray(c.mapTo) || c.mapTo.length === 0) {
      badMap.push(`${c.id} 没有 mapTo`);
      continue;
    }
    for (const m of c.mapTo) if (!byId.has(m)) badMap.push(`${c.id} → ${m}`);
  }
  add(
    "C5",
    "existing 命令真实存在",
    badMap.length === 0,
    badMap.length ? badMap.slice(0, 4).join(" / ") : `${commands.filter((c) => c.implementation === "existing").length} 条全部命中注册表`,
  );

  // C6 new ⇒ plannedIn + (composedOf 可解析 或 note)
  const badNew = [];
  for (const c of commands.filter((c) => c.implementation === "new")) {
    if (!["round98", "round99"].includes(c.plannedIn)) badNew.push(`${c.id} plannedIn=${c.plannedIn}`);
    if (!c.note && !(Array.isArray(c.composedOf) && c.composedOf.length)) badNew.push(`${c.id} 没有 note / composedOf`);
    for (const m of c.composedOf ?? []) if (!byId.has(m)) badNew.push(`${c.id} composedOf → ${m}`);
  }
  add(
    "C6",
    "new 有排期与依据",
    badNew.length === 0,
    badNew.length ? badNew.slice(0, 4).join(" / ") : `${commands.filter((c) => c.implementation === "new").length} 条都有 plannedIn + 依据`,
  );

  // C7 不许把排除项塞进契约
  const leaked = [];
  for (const c of commands) {
    for (const m of [...(c.mapTo ?? []), ...(c.composedOf ?? [])]) {
      if (excluded.has(m)) leaked.push(`${c.id} → ${m}`);
    }
  }
  add("C7", "排除项零泄漏", leaked.length === 0, leaked.length ? leaked.join(" / ") : `${excluded.size} 条系统命令全部在契约外`);

  // C8 写标记与源码一致
  const writeMismatch = [];
  for (const c of commands.filter((c) => c.implementation === "existing")) {
    const reachesWrite = c.mapTo.some((m) => (byId.get(m)?.writes ?? []).length > 0);
    if (c.write && !reachesWrite) writeMismatch.push(`${c.id} 自称写，但命令只读`);
    if (!c.write && reachesWrite) writeMismatch.push(`${c.id} 自称只读，但命令会写库`);
  }
  add(
    "C8",
    "只读写标记与源码一致",
    writeMismatch.length === 0,
    writeMismatch.length ? writeMismatch.slice(0, 4).join(" / ") : "existing 条目的 write 与可达 SQL 写一致",
  );

  // C9 撤销语义
  const badUndo = [];
  for (const c of commands) {
    if (c.write && !["one", "batch"].includes(c.undoStep)) badUndo.push(`${c.id} undoStep=${c.undoStep}`);
    if (!c.write && c.undoStep !== "none") badUndo.push(`${c.id} 只读却有 undoStep`);
    if (c.undoStep === "batch" && c.id !== "plan.apply") badUndo.push(`${c.id} 不该是 batch`);
  }
  add("C9", "撤销语义", badUndo.length === 0, badUndo.length ? badUndo.slice(0, 4).join(" / ") : "写=one/batch，读=none；batch 只在 plan.apply");

  // C10 错误码闭包
  const PRIVATE = new Set(["INTERNAL"]);
  const unknown = [];
  for (const c of commands) for (const e of c.errors ?? []) if (!errorCodes.has(e)) unknown.push(`${c.id} → ${e}`);
  const publicCodes = [...errorCodes].filter((c) => !PRIVATE.has(c));
  const expectedCodes = ["UNAUTHORIZED", "SCOPE_DENIED", "NOT_FOUND", "VERSION_CONFLICT", "INVALID", "BUSY", "APP_NOT_RUNNING"];
  const missingCodes = expectedCodes.filter((c) => !errorCodes.has(c));
  add(
    "C10",
    "错误码闭包",
    unknown.length === 0 && missingCodes.length === 0,
    unknown.length ? `未定义：${unknown.slice(0, 4).join(" / ")}` : missingCodes.length ? `缺公开码：${missingCodes.join(", ")}` : `${publicCodes.length} 公开码 + INTERNAL，全部命令引用都在表内`,
  );

  // C11 v1 只读
  const v1Writes = commands.filter((c) => c.availability === "v1" && c.write).map((c) => c.id);
  add("C11", "v1 只读", v1Writes.length === 0, v1Writes.length ? `v1 出现写命令：${v1Writes.join(", ")}` : "v1 全部只读（写从 v2 开始）");

  // C12 字段齐全
  const FIELDS = ["id", "capability", "method", "path", "availability", "implementation", "write", "undoStep", "params", "returns", "errors"];
  const incomplete = [];
  for (const c of commands) {
    const miss = FIELDS.filter((f) => !(f in c));
    if (miss.length) incomplete.push(`${c.id || "?"} 缺 ${miss.join(", ")}`);
    if (!CAPABILITIES.includes(c.capability)) incomplete.push(`${c.id} capability=${c.capability}`);
    if (!["v1", "v2"].includes(c.availability)) incomplete.push(`${c.id} availability=${c.availability}`);
  }
  add("C12", "条目字段齐全", incomplete.length === 0, incomplete.length ? incomplete.slice(0, 4).join(" / ") : `${commands.length} 条字段齐全`);

  // C13 分类完整性：每条注册命令要么被契约引用（mapTo / composedOf），要么被 excluded 明确排除；
  // 且 excluded 不能同时被引用（自相矛盾）。composedOf 是「内部复用」，与直接暴露重叠是正常的。
  const referenced = new Set();
  for (const c of commands) for (const m of c.mapTo ?? []) referenced.add(m);
  for (const c of commands) for (const m of c.composedOf ?? []) referenced.add(m);
  const excludedSet = new Set((contract.excluded ?? []).map((e) => e.mapTo));
  const known = new Set(ctx.rows.map((r) => r.entry));
  const unclassified = [...known].filter((m) => !referenced.has(m) && !excludedSet.has(m));
  const contradicted = [...excludedSet].filter((m) => referenced.has(m));
  const bogus = [...referenced, ...excludedSet].filter((m) => !known.has(m));
  add(
    "C13",
    "每命令已归类（引用或排除）",
    unclassified.length === 0 && contradicted.length === 0 && bogus.length === 0,
    unclassified.length
      ? `未归类：${unclassified.slice(0, 5).join(", ")}`
      : contradicted.length
        ? `既引用又排除：${contradicted.slice(0, 5).join(", ")}`
        : bogus.length
          ? `写了不存在的命令：${[...new Set(bogus)].slice(0, 5).join(", ")}`
          : `${known.size} 条注册命令 = 引用 ${referenced.size} + 排除 ${excludedSet.size}，无漏无矛盾`,
  );

  // C14 写命令必须声明 SCOPE_DENIED（否则 403 不可预期）
  const noScopeErr = commands.filter((c) => c.write && !(c.errors ?? []).includes("SCOPE_DENIED")).map((c) => c.id);
  add("C14", "写命令声明 SCOPE_DENIED", noScopeErr.length === 0, noScopeErr.length ? noScopeErr.join(", ") : "全部写命令都声明了");

  // C15 round98：契约的 v1 GET 路由 ↔ Rust 路由表（`api/router.rs`）**双向一致**
  // —— 防「契约改了、路由没跟」或「偷偷多一条路由」。
  const routerPath = path.join(ctx.root, "src-tauri/src/api/router.rs");
  let rustRoutes = [];
  let routerErr = null;
  try {
    const src = fs.readFileSync(routerPath, "utf8");
    const found = [...src.matchAll(/"(\/(?:ping|whoami|query\/[a-z-]+))"/g)].map((m) => m[1]);
    rustRoutes = [...new Set(found)].sort();
  } catch (err) {
    routerErr = String(err.message ?? err);
  }
  const contractRoutes = [...new Set(
    commands.filter((c) => c.availability === "v1" && c.method === "GET").map((c) => c.path),
  )].sort();
  const missingInRust = contractRoutes.filter((r) => !rustRoutes.includes(r));
  const extraInRust = rustRoutes.filter((r) => !contractRoutes.includes(r));
  add(
    "C15",
    "v1 路由 ↔ Rust 路由表",
    !routerErr && missingInRust.length === 0 && extraInRust.length === 0,
    routerErr
      ? `读不了 ${routerPath}：${routerErr}`
      : missingInRust.length
        ? `契约有、Rust 没有：${missingInRust.join(", ")}`
        : extraInRust.length
          ? `Rust 有、契约没有：${extraInRust.join(", ")}`
          : `${contractRoutes.length} 条 v1 GET 双向一致`,
  );

  // C16 round98：PUSH 事件名**三方一致**（契约 events.dataChanged.name ↔ 前端 listen 字面量 ↔ Rust EVENT 常量）
  const eventName = contract.events?.dataChanged?.name ?? "";
  const pushEntry = commands.find((c) => c.method === "PUSH");
  let feEvents = [];
  let rustEvent = null;
  try {
    const fe = fs.readFileSync(path.join(ctx.root, "src/lib/ipc/events.ts"), "utf8");
    // 文件里有多个 listen（block-updated / achievement-unlocked / data-changed）→ 收全再判「在不在」
    feEvents = [...fe.matchAll(/listen(?:<[^>]*>)?\("([a-z-]+)"/g)].map((m) => m[1]);
  } catch {
    feEvents = [];
  }
  try {
    const rs = fs.readFileSync(path.join(ctx.root, "src-tauri/src/api/push.rs"), "utf8");
    rustEvent = (/pub const EVENT: &str = "([a-z-]+)"/.exec(rs) ?? [])[1] ?? null;
  } catch {
    rustEvent = null;
  }
  const pushPath = (pushEntry?.path ?? "").replace(/^\//, "");
  add(
    "C16",
    "PUSH 事件名三方一致",
    Boolean(eventName) && feEvents.includes(eventName) && eventName === rustEvent && eventName === pushPath,
    !eventName
      ? "契约没有 events.dataChanged.name"
      : `契约=${eventName || "—"} 前端=[${feEvents.join(",")}] Rust=${rustEvent || "—"} 路径=${pushPath || "—"}`,
  );

  // C17 round98：MCP 包装器的**读工具** path ↔ 契约 v1 GET 路由（双向一致 —— 防手抄漂移）
  // round99：MCP 多了写工具 → 先拿 `--check` 的真实工具表（含方法），读写分开判。
  const mcpPath = path.join(ctx.root, "docs/外部协同/mcp/wakeyweeky-mcp.mjs");
  let mcpTools = [];
  let mcpErr = null;
  try {
    const out = execFileSync(process.execPath, [mcpPath, "--check"], {
      encoding: "utf8",
      timeout: 5000,
    });
    mcpTools = out
      .split(String.fromCharCode(10))
      .map((line) => /^(\S+)\s+(GET|POST)\s+(\/v1\S+)$/.exec(line.trim()))
      .filter(Boolean)
      .map((m) => ({ name: m[1], method: m[2], path: m[3].replace(/^\/v1/, "") }));
  } catch (err) {
    mcpErr = String(err.message ?? err);
  }
  const contractGets = [...new Set(
    commands.filter((c) => c.method === "GET").map((c) => c.path),
  )].sort();
  const mcpReads = mcpTools.filter((t) => t.method === "GET").map((t) => t.path).sort();
  const missingInMcp = contractGets.filter((r) => !mcpReads.includes(r));
  const extraInMcp = mcpReads.filter((r) => !contractGets.includes(r));
  add(
    "C17",
    "MCP 读工具 path ↔ 契约 v1 读路由",
    !mcpErr && missingInMcp.length === 0 && extraInMcp.length === 0,
    mcpErr ? `读不了 ${mcpPath}：${mcpErr}` : describeDiff(missingInMcp, extraInMcp, `${mcpReads.length} 条读工具 path 与契约 GET 一致`),
  );

  // C18 round99：**写路由三方一致** —— 契约（v2 写）↔ Rust `WRITE_PATHS` ↔ 实际可路由。
  let rustWrites = [];
  let writePathsErr = null;
  try {
    const src = fs.readFileSync(routerPath, "utf8");
    const block = /pub const WRITE_PATHS: &\[&str\] = &\[([\s\S]*?)\];/.exec(src);
    if (!block) throw new Error("router.rs 里没有 WRITE_PATHS");
    rustWrites = [...new Set([...block[1].matchAll(/"([^"]+)"/g)].map((m) => m[1]))].sort();
  } catch (err) {
    writePathsErr = String(err.message ?? err);
  }
  const contractWrites = [...new Set(
    commands.filter((c) => c.write && c.availability === "v2").map((c) => c.path),
  )].sort();
  const missingWriteInRust = contractWrites.filter((p2) => !rustWrites.includes(p2));
  const extraWriteInRust = rustWrites.filter((p2) => !contractWrites.includes(p2));
  add(
    "C18",
    "写路由 ↔ 契约写条目（双向）",
    !writePathsErr && missingWriteInRust.length === 0 && extraWriteInRust.length === 0,
    writePathsErr
      ? writePathsErr
      : describeDiff(missingWriteInRust, extraWriteInRust, `${contractWrites.length} 条写路由双向一致`),
  );

  // C19 round99：MCP 工具**不越界** —— 每个工具 path 都在契约里；写工具必须 POST 且是契约写条目；
  // 审计工具指向 `/audit`。MCP 刻意只包了 7 条写（P4），所以这里**不是双向**。
  // 路径参数名不必逐字一致（MCP 用 blockId、契约用 id）—— 归一成 `{id}` 再比
  const normPath = (p2) => p2.replace(/\{[^}]+\}/g, "{id}");
  const contractAll = new Set(commands.map((c) => normPath(c.path)));
  const contractWriteNorm = new Set(contractWrites.map(normPath));
  const outside = mcpTools
    .filter((t) => !contractAll.has(normPath(t.path)))
    .map((t) => `${t.name} → ${t.path}`);
  const badWrites = mcpTools
    .filter((t) => t.method === "POST" && !contractWriteNorm.has(normPath(t.path)))
    .map((t) => `${t.name} → ${t.path}`);
  const writeToolCount = mcpTools.filter((t) => t.method === "POST").length;
  const hasAudit = mcpTools.some((t) => t.path === "/audit" && t.method === "GET");
  add(
    "C19",
    "MCP 工具不越界（写工具 ⊆ 契约写 + 审计在位）",
    !mcpErr && outside.length === 0 && badWrites.length === 0 && writeToolCount > 0 && hasAudit,
    mcpErr
      ? mcpErr
      : describeDiff(outside, badWrites, !writeToolCount
          ? "MCP 一个写工具都没有"
          : !hasAudit
            ? "MCP 没有 audit 工具"
            : `${mcpTools.length} 个工具（写 ${writeToolCount}）全部在契约内，audit 在位`),
  );

  return out;
}

function loadContract(file) {
  const raw = fs.readFileSync(file, "utf8");
  return JSON.parse(raw);
}

function run(root, contract) {
  const rows = extract(root);
  const registered = registeredCommands(root);
  const ctx = { rows, registered, root };
  const results = [];
  results.push({ id: "C1", name: "JSON 可解析", ok: true, detail: `${CONTRACT}` });
  results.push(...check(contract, ctx));
  return results;
}

function print(results) {
  for (const r of results) console.log(`${r.ok ? "✓" : "✗"} ${r.id} ${r.name}：${r.detail}`);
  const fails = results.filter((r) => !r.ok).length;
  console.log(`\n小结：${results.length} 项 · FAIL ${fails}`);
  return fails;
}

function selfTest(root) {
  const good = loadContract(path.join(root, CONTRACT));
  const clone = () => JSON.parse(JSON.stringify(good));
  const cases = [
    ["C2", (c) => delete c.basePath],
    ["C2", (c) => (c.transport.bind = "0.0.0.0")],
    ["C3", (c) => delete c.capabilities.audit],
    ["C3", (c) => c.capabilities.create.pop()], // 从能力表里删一条（命令还在）
    ["C4", (c) => (c.commands[1].id = c.commands[0].id)],
    ["C4", (c) => (c.commands[2].path = c.commands[1].path)], // 重复路由（不是 plan 对）
    ["C5", (c) => (c.commands.find((x) => x.implementation === "existing").mapTo = ["tasks::no_such_command"])],
    ["C6", (c) => delete c.commands.find((x) => x.implementation === "new").plannedIn],
    ["C7", (c) => c.commands.find((x) => x.implementation === "existing").mapTo.push("settings::set_setting")],
    ["C8", (c) => {
      const read = c.commands.find((x) => x.implementation === "existing" && !x.write);
      read.write = true;
      read.undoStep = "one";
    }],
    ["C9", (c) => (c.commands.find((x) => x.write).undoStep = "none")],
    ["C10", (c) => c.commands[0].errors.push("NOPE")],
    ["C11", (c) => {
      const v1 = c.commands.find((x) => x.availability === "v1" && !x.write);
      v1.write = true;
      v1.undoStep = "one";
    }],
    ["C12", (c) => delete c.commands[0].params],
    ["C13", (c) => c.excluded.pop()], // 少归一类
    ["C13", (c) => c.excluded.push({ mapTo: "tasks::list_tasks", reason: "重复归类" })], // 一条命令归两次
    ["C13", (c) => (c.excluded[0].mapTo = "tasks::list_taskz")], // 写错名字
    ["C14", (c) => (c.commands.find((x) => x.write).errors = ["UNAUTHORIZED"])], // 写命令不声明 SCOPE_DENIED
    ["C15", (c) => (c.commands.find((x) => x.path === "/query/week").path = "/query/weeks")], // 契约改了路由
    ["C15", (c) => c.commands.find((x) => x.path === "/whoami").availability = "v2"], // 契约漏一条 v1
    ["C16", (c) => (c.events.dataChanged.name = "data_changed")], // 事件名漂移
    ["C17", (c) => (c.commands.find((x) => x.path === "/query/templates").path = "/query/templatez")], // 契约 GET 路由漂移
    ["C18", (c) => (c.commands.find((x) => x.path === "/tasks" && x.write).path = "/task")], // 契约写路由漂移
    ["C18", (c) => c.commands.find((x) => x.path === "/blocks/mark" && x.write).availability = "v3"], // 少一条写条目
    ["C19", (c) => c.commands.find((x) => x.path === "/tasks" && x.write).path = "/taskz"], // 契约缺失 → MCP 越界
  ];
  let bad = 0;
  for (const [expected, mutate] of cases) {
    const c = clone();
    mutate(c);
    const results = run(root, c);
    const target = results.find((r) => r.id === expected);
    const ok = target && !target.ok;
    console.log(`${ok ? "✓" : "✗"} 自检 ${expected} 能被抓红：${target ? target.detail : "（没找到该项）"}`);
    if (!ok) bad++;
  }
  // 好契约必须绿
  const goodResults = run(root, good);
  const goodFails = goodResults.filter((r) => !r.ok);
  console.log(`${goodFails.length === 0 ? "✓" : "✗"} 合格契约：FAIL ${goodFails.length}`);
  if (goodFails.length) bad++;
  console.log(bad === 0 ? "\n自检通过：每个坏样本都报错，合格样本不误报" : `\n自检失败：${bad} 条`);
  return bad;
}

const isMain = process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href;
if (isMain) {
  const args = process.argv.slice(2);
  const root = path.resolve(args.find((a) => !a.startsWith("--")) ?? ".");
  if (args.includes("--self-test")) {
    process.exit(selfTest(root) === 0 ? 0 : 1);
  }
  const contract = loadContract(path.join(root, CONTRACT));
  const results = run(root, contract);
  if (args.includes("--json")) console.log(JSON.stringify(results, null, 1));
  else process.exit(print(results) === 0 ? 0 : 1);
}
