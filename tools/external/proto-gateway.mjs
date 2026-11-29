/**
 * round97（外部协同设计）：**只读原型网关** —— 用 Node 标准库 + 假数据，把契约跑一遍。
 *
 * 它不是产品（不打包、不连真库），只回答三个问题：
 *  ① 契约里的路由/参数/错误码**自洽吗**（能不能真写出来）；
 *  ② 鉴权/scope/Host/Origin 这些口径**真的挡得住**吗；
 *  ③ 幂等与队列满的行为**符合设计**吗。
 *
 * 设计对齐：`docs/素材库/外部协同API设计.md` §2；契约：`docs/外部协同/api-contract.json`。
 * 刻意**不做**：真写 SQLite、副作用、TLS、端口扫描、重试后台任务。
 */

import fs from "node:fs";
import http from "node:http";
import crypto from "node:crypto";
import path from "node:path";
import { pathToFileURL } from "node:url";

const VERSION = "1.2.0";
const MAX_BODY = 1024 * 1024;

/** 假数据：两周的块 + 任务 + 分类（与 App 的字段同名，只为验证形状）。 */
export function fakeData() {
  const W = 1790006400; // 2026-09-21 00:00 本地（任意周一，固定值便于断言）
  return {
    tasks: [
      { id: "t1", title: "线代 3.2", category: "学业 OS", estimatedMinutes: 75, archivedAt: null },
      { id: "t2", title: "跑步", category: "健康", estimatedMinutes: 30, archivedAt: null },
      { id: "t3", title: "随手记", category: null, estimatedMinutes: null, archivedAt: null },
    ],
    blocks: [
      { id: "b1", taskId: "t1", startAt: W + 9 * 3600, endAt: W + 10 * 3600, layer: "fixed", status: "planned" },
      { id: "b2", taskId: "t2", startAt: W + 18 * 3600, endAt: W + 18 * 3600 + 1800, layer: "elastic", status: "planned" },
      { id: "b3", taskId: "t1", startAt: W + 86400 + 9 * 3600, endAt: W + 86400 + 11 * 3600, layer: "fixed", status: "planned" },
    ],
    sequences: [],
  };
}

class HttpError extends Error {
  constructor(code, httpStatus, message) {
    super(message);
    this.code = code;
    this.httpStatus = httpStatus;
  }
}

function readBody(req) {
  return new Promise((resolve, reject) => {
    let size = 0;
    const chunks = [];
    req.on("data", (c) => {
      size += c.length;
      if (size > MAX_BODY) {
        reject(new HttpError("PAYLOAD_TOO_LARGE", 413, "body too large"));
        req.destroy();
        return;
      }
      chunks.push(c);
    });
    req.on("end", () => resolve(Buffer.concat(chunks).toString("utf8")));
    req.on("error", reject);
  });
}

function json(res, status, body) {
  const text = JSON.stringify(body);
  res.writeHead(status, { "content-type": "application/json; charset=utf-8", "content-length": Buffer.byteLength(text) });
  res.end(text);
}

function fail(res, err) {
  json(res, err.httpStatus, { error: { code: err.code, message: err.message } });
}

const ALLOWED_TOP = new Set(["dryRun", "expectedVersion", "steps", "client"]);

/**
 * 建一个原型网关。`listen(0)` = 随机端口（测试用）。
 * opts: { token, writeCategories, allowNewCategory, allowUncategorized, maxQueue, fakeWrites }
 */
export async function createGateway(opts = {}) {
  const state = {
    token: opts.token ?? "proto-token",
    writeCategories: new Set(opts.writeCategories ?? []),
    allowNewCategory: opts.allowNewCategory ?? false,
    allowUncategorized: opts.allowUncategorized ?? false,
    maxQueue: opts.maxQueue ?? 8,
    audit: [],
    fakeWrites: opts.fakeWrites ?? true,
    // 只在测试里用来证「这道检查真的在工作」（关掉它 → 同一请求会被放行）
    unsafeAllowBrowser: opts.unsafeAllowBrowser ?? false,
    logFile: opts.logFile ?? null,
    data: opts.data ?? fakeData(),
    queue: 0,
    version: 0,
    batches: new Map(), // batchId -> steps
    idempotency: new Map(), // key -> { fingerprint, status, body }
  };

  const scopes = () => [
    "read",
    ...[...state.writeCategories].map((c) => `write:category:${c}`),
    ...(state.allowNewCategory ? ["write:new-category"] : []),
    ...(state.allowUncategorized ? ["write:uncategorized"] : []),
  ];

  const categoryOfTask = (taskId) => {
    const t = state.data.tasks.find((x) => x.id === taskId);
    return t ? (t.category ?? null) : undefined; // undefined = 任务不存在（null = 未分类）
  };
  const categoryOfBlock = (blockId) => {
    const b = state.data.blocks.find((x) => x.id === blockId);
    return b ? categoryOfTask(b.taskId) : undefined; // undefined = 块不存在
  };

  /** scope 判定：返回 null = 通过；否则抛 403。 */
  function assertCategory(category, { creating = false } = {}) {
    if (category === null || category === undefined) {
      if (!state.allowUncategorized) throw new HttpError("SCOPE_DENIED", 403, "writing uncategorized tasks is disabled");
      return;
    }
    if (state.writeCategories.has(category)) return;
    const exists = state.data.tasks.some((t) => t.category === category);
    if (creating && !exists && state.allowNewCategory) return;
    throw new HttpError("SCOPE_DENIED", 403, `category not writable: ${category}`);
  }

  /** round99：写成功时记一条审计（与真网关同形状：只有 id / 命令 / 批次，没有用户文本）。 */
  function auditPush(req, command, affected) {
    const batchId = req.headers["x-proto-batch"] || `proto-${state.audit.length + 1}`;
    state.audit.unshift({
      eventId: `e${state.audit.length + 1}`,
      eventType: "create",
      blockId: affected[0] ?? null,
      createdAt: 1790006400,
      batchId,
      command,
      apiSource: "prototype",
      apiToken: "t-proto",
      affected,
      affectedCount: affected.length,
      week: 1790006400,
    });
    return batchId;
  }

  function applyStep(step, refs = []) {
    if (step.op === "createTask") {
      assertCategory(step.category ?? null, { creating: true });
      const id = `t${state.data.tasks.length + 1}`;
      state.data.tasks.push({ id, title: step.title, category: step.category ?? null, estimatedMinutes: null, archivedAt: null });
      return { ref: step.clientRef ?? null, id };
    }
    if (step.op === "createBlock") {
      let taskId = step.taskId;
      const refMatch = /^\$(\d+)$/.exec(String(step.taskRef ?? ""));
      if (!taskId && refMatch) taskId = refs[Number(refMatch[1])]?.id ?? null;
      const cat = categoryOfTask(taskId);
      if (cat === undefined) throw new HttpError("NOT_FOUND", 404, `task not found: ${taskId}`);
      assertCategory(cat);
      if (!Number.isInteger(step.startAt) || !Number.isInteger(step.endAt) || step.endAt <= step.startAt) {
        throw new HttpError("INVALID", 422, "bad time range");
      }
      const id = `b${state.data.blocks.length + 1}`;
      state.data.blocks.push({ id, taskId, startAt: step.startAt, endAt: step.endAt, layer: step.layer ?? "fixed", status: "planned" });
      return { id };
    }
    if (step.op === "deleteBlock") {
      const cat = categoryOfBlock(step.blockId);
      if (cat === undefined) throw new HttpError("NOT_FOUND", 404, `block not found: ${step.blockId}`);
      assertCategory(cat);
      state.data.blocks = state.data.blocks.filter((b) => b.id !== step.blockId);
      return { deleted: 1 };
    }
    if (step.op === "moveBlock") {
      const cat = categoryOfBlock(step.blockId);
      if (cat === undefined) throw new HttpError("NOT_FOUND", 404, `block not found: ${step.blockId}`);
      assertCategory(cat);
      if (!Number.isInteger(step.startAt)) throw new HttpError("INVALID", 422, "startAt must be integer seconds");
      return { moved: 1 };
    }
    throw new HttpError("INVALID", 422, `unknown op: ${step.op}`);
  }

  const server = http.createServer(async (req, res) => {
    try {
      const url = new URL(req.url, "http://127.0.0.1");
      if (state.logFile) {
        try {
          fs.appendFileSync(state.logFile, `${req.method} ${url.pathname}${url.search}\n`);
        } catch {
          /* 日志失败不影响服务 */
        }
      }
      const host = req.headers.host ?? "";
      const port = server.address().port;
      if (![`127.0.0.1:${port}`, `localhost:${port}`].includes(host) && !state.unsafeAllowBrowser) {
        throw new HttpError("SCOPE_DENIED", 403, `bad host: ${host}`);
      }
      if (req.headers.origin !== undefined && !state.unsafeAllowBrowser) {
        throw new HttpError("SCOPE_DENIED", 403, "browser origin is not allowed");
      }
      const auth = req.headers.authorization ?? "";
      const token = auth.startsWith("Bearer ") ? auth.slice(7) : "";
      if (!token || token !== state.token) {
        throw new HttpError("UNAUTHORIZED", 401, "invalid token");
      }

      // ---- 读 ----
      if (req.method === "GET" && url.pathname === "/v1/ping") {
        return json(res, 200, { app: "WakeyWeeky", version: VERSION, scopes: scopes(), port, stateVersion: state.version });
      }
      if (req.method === "GET" && url.pathname === "/v1/whoami") {
        return json(res, 200, {
          app: "WakeyWeeky",
          version: VERSION,
          stateVersion: state.version,
          scopes: scopes(),
          writeCategories: [...state.writeCategories],
          allowNewCategory: state.allowNewCategory,
          allowUncategorized: state.allowUncategorized,
        });
      }
      if (req.method === "GET" && url.pathname === "/v1/query/tasks") {
        return json(res, 200, state.data.tasks);
      }
      if (req.method === "GET" && url.pathname === "/v1/query/blocks") {
        const from = Number(url.searchParams.get("from"));
        const to = Number(url.searchParams.get("to"));
        if (!Number.isFinite(from) || !Number.isFinite(to) || to <= from) throw new HttpError("INVALID", 422, "bad range");
        if (to - from > 63 * 86400) throw new HttpError("INVALID", 422, "range too large (max 63 days)");
        const blocks = state.data.blocks.filter((b) => b.startAt < to && b.endAt > from);
        return json(res, 200, blocks);
      }
      if (req.method === "GET" && url.pathname === "/v1/query/week") {
        const weekStart = Number(url.searchParams.get("weekStart"));
        if (!Number.isFinite(weekStart)) throw new HttpError("INVALID", 422, "weekStart required");
        const end = weekStart + 7 * 86400;
        const blocks = state.data.blocks.filter((b) => b.startAt < end && b.endAt > weekStart);
        const taskIds = new Set(blocks.map((b) => b.taskId));
        return json(res, 200, {
          weekStart,
          tasks: state.data.tasks.filter((t) => taskIds.has(t.id)),
          blocks,
          sequences: state.data.sequences,
        });
      }
      if (req.method === "GET" && url.pathname === "/v1/audit") {
        const batchId = url.searchParams.get("batchId");
        const from = url.searchParams.get("from");
        const to = url.searchParams.get("to");
        let rows = state.audit;
        if (batchId) rows = rows.filter((r) => r.batchId === batchId);
        if (from) rows = rows.filter((r) => r.createdAt >= Number(from));
        if (to) rows = rows.filter((r) => r.createdAt <= Number(to));
        return json(res, 200, rows.slice(0, 500));
      }
      if (req.method === "GET" && url.pathname === "/v1/query/categories") {
        const seen = new Map();
        for (const t of state.data.tasks) {
          if (!t.category) continue;
          seen.set(t.category, (seen.get(t.category) ?? 0) + 1);
        }
        return json(res, 200, [...seen.entries()].sort((a, b) => b[1] - a[1]).map(([name]) => name));
      }

      // ---- 写（原型只模拟）----
      if (req.method === "POST" && url.pathname === "/v1/blocks/move") {
        const raw = await readBody(req);
        const body = JSON.parse(raw || "{}");
        if (!Array.isArray(body.moves) || body.moves.length === 0) throw new HttpError("INVALID", 422, "moves is required");
        const before = JSON.parse(JSON.stringify(state.data));
        try {
          for (const mv of body.moves) {
            const cat = categoryOfBlock(mv.id);
            if (cat === undefined) throw new HttpError("NOT_FOUND", 404, `block not found: ${mv.id}`);
            assertCategory(cat);
            const b = state.data.blocks.find((x) => x.id === mv.id);
            const dur = b.endAt - b.startAt;
            b.startAt = mv.startAt;
            b.endAt = mv.startAt + dur;
          }
          state.version++;
          auditPush(req, "moveBlocks", body.moves.map((m) => m.id));
          return json(res, 200, { moved: body.moves.length, merged: 0, skipped: 0 });
        } catch (err) {
          state.data = before;
          throw err;
        }
      }
      if (req.method === "POST" && url.pathname === "/v1/blocks") {
        const raw = await readBody(req);
        const body = JSON.parse(raw || "{}");
        const cat = categoryOfTask(body.taskId);
        if (cat === undefined) throw new HttpError("NOT_FOUND", 404, `task not found: ${body.taskId}`);
        assertCategory(cat);
        if (!Number.isInteger(body.startAt) || !Number.isInteger(body.endAt) || body.endAt <= body.startAt) {
          throw new HttpError("INVALID", 422, "bad time range");
        }
        const block = { id: `b${state.data.blocks.length + 1}`, taskId: body.taskId, startAt: body.startAt, endAt: body.endAt, layer: "fixed", status: "planned" };
        state.data.blocks.push(block);
        state.version++;
        auditPush(req, "createBlock", [block.id]);
        return json(res, 200, { block, merged: null });
      }
      // round99：单写端点（MCP 写工具的 e2e 要用；与真网关的 scope / 形状同口径）
      if (req.method === "POST" && url.pathname === "/v1/tasks") {
        const body = JSON.parse((await readBody(req)) || "{}");
        if (typeof body.title !== "string" || !body.title.trim()) {
          throw new HttpError("INVALID", 422, "title is required");
        }
        assertCategory(body.category ?? null);
        const task = {
          id: `t${state.data.tasks.length + 1}`,
          title: body.title.trim(),
          category: body.category ?? null,
        };
        state.data.tasks.push(task);
        state.version++;
        auditPush(req, "createTask", [task.id]);
        return json(res, 200, { task });
      }
      {
        const m = url.pathname.match(/^\/v1\/blocks\/([^/]+)\/update$/);
        if (req.method === "POST" && m) {
          const id = decodeURIComponent(m[1]);
          const body = JSON.parse((await readBody(req)) || "{}");
          const b = state.data.blocks.find((x) => x.id === id);
          if (!b) throw new HttpError("NOT_FOUND", 404, `block not found: ${id}`);
          assertCategory(categoryOfBlock(id));
          if (body.layer !== undefined) {
            if (!["fixed", "elastic", "required"].includes(body.layer)) {
              throw new HttpError("INVALID", 422, "bad layer");
            }
            b.layer = body.layer;
          }
          if (body.startAt !== undefined) {
            if (!Number.isInteger(body.startAt)) throw new HttpError("INVALID", 422, "startAt must be an integer");
            const dur = b.endAt - b.startAt;
            b.startAt = body.startAt;
            b.endAt = body.startAt + dur;
          }
          if (body.endAt !== undefined) {
            if (!Number.isInteger(body.endAt) || body.endAt <= b.startAt) {
              throw new HttpError("INVALID", 422, "bad endAt");
            }
            b.endAt = body.endAt;
          }
          if (body.label !== undefined) b.label = body.label;
          state.version++;
          auditPush(req, "updateBlock", [b.id]);
          return json(res, 200, { block: b, merged: false, mergeHint: null });
        }
      }
      if (req.method === "POST" && url.pathname === "/v1/blocks/delete") {
        const body = JSON.parse((await readBody(req)) || "{}");
        if (!Array.isArray(body.ids) || body.ids.length === 0) {
          throw new HttpError("INVALID", 422, "ids is required");
        }
        for (const id of body.ids) {
          const cat = categoryOfBlock(id);
          if (cat === undefined) throw new HttpError("NOT_FOUND", 404, `block not found: ${id}`);
          assertCategory(cat);
        }
        const before = state.data.blocks.length;
        state.data.blocks = state.data.blocks.filter((b) => !body.ids.includes(b.id));
        state.version++;
        auditPush(req, "deleteBlocks", body.ids);
        return json(res, 200, { deletedBlocks: before - state.data.blocks.length });
      }
      if (req.method === "POST" && url.pathname === "/v1/blocks/mark") {
        const body = JSON.parse((await readBody(req)) || "{}");
        if (!["done", "missed"].includes(body.status)) {
          throw new HttpError("INVALID", 422, "status must be done or missed");
        }
        if (!Array.isArray(body.ids) || body.ids.length === 0) {
          throw new HttpError("INVALID", 422, "ids is required");
        }
        let marked = 0;
        for (const id of body.ids) {
          const cat = categoryOfBlock(id);
          if (cat === undefined) throw new HttpError("NOT_FOUND", 404, `block not found: ${id}`);
          assertCategory(cat);
          const b = state.data.blocks.find((x) => x.id === id);
          b.status = body.status;
          marked++;
        }
        state.version++;
        auditPush(req, "markBlocks", body.ids);
        return json(res, 200, { marked });
      }
      if (req.method === "POST" && url.pathname === "/v1/plan/apply") {
        const raw = await readBody(req);
        let body;
        try {
          body = JSON.parse(raw);
        } catch {
          throw new HttpError("INVALID", 422, "body must be JSON");
        }
        for (const k of Object.keys(body)) {
          if (!ALLOWED_TOP.has(k)) {
            // 明确拒绝 sql / query 之类的字段 —— 契约里没有「原始 SQL」这条路
            throw new HttpError("INVALID", 422, `unknown field: ${k}`);
          }
        }
        if (!Array.isArray(body.steps) || body.steps.length === 0) throw new HttpError("INVALID", 422, "steps is required");
        // 步内也不允许夹带 sql / 文件路径（顶层检查不够，评审 P2）
        for (const [i, s] of body.steps.entries()) {
          for (const k of Object.keys(s ?? {})) {
            if (/^(sql|query|path|file)$/i.test(k)) throw new HttpError("INVALID", 422, `step[${i}] has forbidden field: ${k}`);
          }
        }
        if (typeof body.dryRun !== "boolean") throw new HttpError("INVALID", 422, "dryRun is required");
        if (!Array.isArray(body.steps) || body.steps.length === 0) throw new HttpError("INVALID", 422, "steps is required");
        if (body.steps.length > 200) throw new HttpError("INVALID", 422, "too many steps");
        if (body.expectedVersion !== undefined && body.expectedVersion !== state.version) {
          return json(res, 409, {
            error: { code: "VERSION_CONFLICT", message: "version changed", currentVersion: state.version, changed: [] },
          });
        }

        // dryRun：只校验，不写
        if (body.dryRun) {
          const willChange = { tasks: 0, blocks: 0 };
          for (const s of body.steps) {
            if (s.op === "createTask") willChange.tasks++;
            else willChange.blocks++;
          }
          // 干跑也要判 scope（否则会假装能写）
          const probe = JSON.parse(JSON.stringify(state.data));
          try {
            const probeApplied = [];
            for (const s of body.steps) probeApplied.push(applyStep(s, probeApplied));
          } finally {
            state.data = probe; // 回滚假数据
          }
          return json(res, 200, { dryRun: true, willChange, conflicts: [] });
        }

        // 幂等
        const key = req.headers["idempotency-key"];
        const fingerprint = crypto.createHash("sha256").update(`POST:/v1/plan/apply:${JSON.stringify(body)}`).digest("hex");
        if (key) {
          const hit = state.idempotency.get(key);
          if (hit) {
            if (hit.fingerprint !== fingerprint) throw new HttpError("INVALID", 422, "idempotency key reused with a different body");
            return json(res, hit.status, hit.body);
          }
        }

        if (state.queue >= state.maxQueue) {
          res.setHeader("retry-after", "1");
          throw new HttpError("BUSY", 429, "write queue is full");
        }
        state.queue++;
        try {
          if (!state.fakeWrites) throw new HttpError("SCOPE_DENIED", 403, "prototype is read-only");
          const snapshot = JSON.parse(JSON.stringify(state.data));
          const beforeCounts = { tasks: state.data.tasks.length, blocks: state.data.blocks.length };
          const applied = [];
          try {
            for (const s of body.steps) applied.push(applyStep(s, applied));
          } catch (err) {
            state.data = snapshot; // 整批回滚
            throw err;
          }
          state.version++;
          const batchId = `ba${state.batches.size + 1}`;
          state.batches.set(batchId, applied);
          const changed = { tasks: state.data.tasks.length - beforeCounts.tasks, blocks: state.data.blocks.length - beforeCounts.blocks };
          const resp = { batchId, changed, undo: { steps: 1 } };
          if (key) state.idempotency.set(key, { fingerprint, status: 200, body: resp });
          return json(res, 200, resp);
        } finally {
          state.queue--;
        }
      }

      throw new HttpError("NOT_FOUND", 404, `no route: ${req.method} ${url.pathname}`);
    } catch (err) {
      if (err instanceof HttpError) return fail(res, err);
      return fail(res, new HttpError("INTERNAL", 500, String(err?.message ?? err)));
    }
  });

  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const port = server.address().port;
  return {
    url: `http://127.0.0.1:${port}/v1`,
    port,
    state,
    close: () => new Promise((resolve) => server.close(resolve)),
  };
}

/** 客户端：把 ECONNREFUSED 映射成 APP_NOT_RUNNING（契约写明这是客户端侧映射）。 */
export async function callGateway(base, method, pathname, { token, body, headers = {} } = {}) {
  try {
    const res = await fetch(`${base}${pathname}`, {
      method,
      headers: {
        ...(token ? { authorization: `Bearer ${token}` } : {}),
        ...(body ? { "content-type": "application/json" } : {}),
        ...headers,
      },
      body: body ? JSON.stringify(body) : undefined,
    });
    const text = await res.text();
    let jsonBody = null;
    try {
      jsonBody = text ? JSON.parse(text) : null;
    } catch {
      jsonBody = { raw: text };
    }
    return { status: res.status, body: jsonBody, headers: Object.fromEntries(res.headers) };
  } catch (err) {
    if (err?.cause?.code === "ECONNREFUSED" || err?.code === "ECONNREFUSED") {
      return { status: 503, body: { error: { code: "APP_NOT_RUNNING", message: "WakeyWeeky 没在运行 —— 先启动它，再重试。" } } };
    }
    throw err;
  }
}

// ---- CLI：只给手工冒烟用（`--serve` 起一个假数据网关，打印 URL 后保持运行）----
const isMain = process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href;
if (isMain) {
  const args = process.argv.slice(2);
  if (args.includes("--serve")) {
    const val = (f) => {
      const i = args.indexOf(f);
      return i >= 0 ? args[i + 1] : undefined;
    };
    const g = await createGateway({
      token: val("--token") ?? "proto-token",
      writeCategories: (val("--write-categories") ?? "").split(",").filter(Boolean),
      allowNewCategory: args.includes("--allow-new-category"),
      allowUncategorized: args.includes("--allow-uncategorized"),
      logFile: val("--log"),
    });
    console.log(JSON.stringify({ url: g.url, port: g.port, token: g.state.token }));
    const stop = () => g.close().then(() => process.exit(0));
    process.on("SIGTERM", stop);
    process.on("SIGINT", stop);
  } else {
    console.log("用法：node tools/external/proto-gateway.mjs --serve [--token T] [--write-categories \"A,B\"]");
    process.exit(1);
  }
}
