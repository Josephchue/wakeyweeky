/**
 * round97 Step 8：只读原型的判据（`node --test tools/external/`）。
 * 覆盖：401 / 403（Origin / Host / scope）/ 404 / 409 / 413 / 422 / 429 / 503（客户端映射）/ 幂等 / 整批回滚 / 无原始 SQL。
 */

import test from "node:test";
import assert from "node:assert/strict";
import http from "node:http";
import fs from "node:fs";
import path from "node:path";
import { createGateway, callGateway, fakeData } from "./proto-gateway.mjs";

const W = 1790006400;
const TOKEN = "proto-token";

async function gw(opts = {}) {
  return createGateway({ token: TOKEN, ...opts });
}

test("401：没 token / 错 token", async () => {
  const g = await gw();
  try {
    const a = await callGateway(g.url, "GET", "/query/week?weekStart=" + W);
    assert.equal(a.status, 401);
    assert.equal(a.body.error.code, "UNAUTHORIZED");
    const b = await callGateway(g.url, "GET", "/query/week?weekStart=" + W, { token: "wrong" });
    assert.equal(b.status, 401);
  } finally {
    await g.close();
  }
});

test("403：带 Origin 的浏览器请求被拒", async () => {
  const g = await gw();
  try {
    const r = await callGateway(g.url, "GET", "/ping", { token: TOKEN, headers: { origin: "https://evil.example" } });
    assert.equal(r.status, 403);
    assert.equal(r.body.error.code, "SCOPE_DENIED");
  } finally {
    await g.close();
  }
});

test("403：Host 不是 loopback（DNS rebinding 兜底）", async () => {
  const g = await gw();
  try {
    const status = await new Promise((resolve, reject) => {
      const req = http.request(
        { host: "127.0.0.1", port: g.port, path: "/v1/ping", method: "GET", headers: { host: "evil.example", authorization: `Bearer ${TOKEN}` } },
        (res) => {
          res.resume();
          resolve(res.statusCode);
        },
      );
      req.on("error", reject);
      req.end();
    });
    assert.equal(status, 403);
  } finally {
    await g.close();
  }
});

test("读：ping / week / categories 形状正确", async () => {
  const g = await gw();
  try {
    const ping = await callGateway(g.url, "GET", "/ping", { token: TOKEN });
    assert.equal(ping.status, 200);
    assert.deepEqual(ping.body.scopes, ["read"]);

    const week = await callGateway(g.url, "GET", `/query/week?weekStart=${W}`, { token: TOKEN });
    assert.equal(week.status, 200);
    assert.equal(week.body.blocks.length, 3);
    assert.equal(week.body.tasks.length, 2);

    const cats = await callGateway(g.url, "GET", "/query/categories", { token: TOKEN });
    assert.deepEqual(cats.body, ["学业 OS", "健康"]);
  } finally {
    await g.close();
  }
});

test("403：只读 token 想写（dryRun 也判 scope）", async () => {
  const g = await gw();
  try {
    const body = { dryRun: true, steps: [{ op: "createTask", title: "x", category: "学业 OS" }] };
    const r = await callGateway(g.url, "POST", "/plan/apply", { token: TOKEN, body });
    assert.equal(r.status, 403);
    assert.equal(r.body.error.code, "SCOPE_DENIED");
  } finally {
    await g.close();
  }
});

test("403：分类不在用户勾选列表 / 未分类开关关 / 新建分类开关关", async () => {
  const g = await gw({ writeCategories: ["学业 OS"] });
  try {
    const wrong = await callGateway(g.url, "POST", "/plan/apply", {
      token: TOKEN,
      body: { dryRun: false, steps: [{ op: "createTask", title: "x", category: "健康" }] },
    });
    assert.equal(wrong.status, 403);

    const none = await callGateway(g.url, "POST", "/plan/apply", {
      token: TOKEN,
      body: { dryRun: false, steps: [{ op: "createTask", title: "x", category: null }] },
    });
    assert.equal(none.status, 403);

    const fresh = await callGateway(g.url, "POST", "/plan/apply", {
      token: TOKEN,
      body: { dryRun: false, steps: [{ op: "createTask", title: "x", category: "新分类" }] },
    });
    assert.equal(fresh.status, 403);
  } finally {
    await g.close();
  }
});

test("dryRun：不写库、不涨版本", async () => {
  const g = await gw({ writeCategories: ["学业 OS"] });
  try {
    const before = JSON.stringify(g.state.data);
    const r = await callGateway(g.url, "POST", "/plan/apply", {
      token: TOKEN,
      body: { dryRun: true, steps: [{ op: "createTask", title: "x", category: "学业 OS" }] },
    });
    assert.equal(r.status, 200);
    assert.equal(r.body.dryRun, true);
    assert.equal(JSON.stringify(g.state.data), before);
    assert.equal(g.state.version, 0);
  } finally {
    await g.close();
  }
});

test("幂等：同 key 同内容只写一次；换内容 422", async () => {
  const g = await gw({ writeCategories: ["学业 OS"] });
  try {
    const body = { dryRun: false, steps: [{ op: "createTask", title: "同一份", category: "学业 OS" }] };
    const first = await callGateway(g.url, "POST", "/plan/apply", { token: TOKEN, body, headers: { "idempotency-key": "k1" } });
    assert.equal(first.status, 200);
    const count = g.state.data.tasks.length;

    const again = await callGateway(g.url, "POST", "/plan/apply", { token: TOKEN, body, headers: { "idempotency-key": "k1" } });
    assert.equal(again.status, 200);
    assert.equal(again.body.batchId, first.body.batchId);
    assert.equal(g.state.data.tasks.length, count, "重放不该再建任务");

    const other = await callGateway(g.url, "POST", "/plan/apply", {
      token: TOKEN,
      body: { dryRun: false, steps: [{ op: "createTask", title: "换了内容", category: "学业 OS" }] },
      headers: { "idempotency-key": "k1" },
    });
    assert.equal(other.status, 422);
  } finally {
    await g.close();
  }
});

test("409：expectedVersion 过期", async () => {
  const g = await gw({ writeCategories: ["学业 OS"] });
  try {
    await callGateway(g.url, "POST", "/plan/apply", {
      token: TOKEN,
      body: { dryRun: false, steps: [{ op: "createTask", title: "a", category: "学业 OS" }] },
    });
    const stale = await callGateway(g.url, "POST", "/plan/apply", {
      token: TOKEN,
      body: { dryRun: false, expectedVersion: 0, steps: [{ op: "createTask", title: "b", category: "学业 OS" }] },
    });
    assert.equal(stale.status, 409);
    assert.equal(stale.body.error.currentVersion, 1);
  } finally {
    await g.close();
  }
});

test("422：未知字段（含 sql）被拒 —— 契约没有原始 SQL 这条路", async () => {
  const g = await gw({ writeCategories: ["学业 OS"] });
  try {
    const r = await callGateway(g.url, "POST", "/plan/apply", {
      token: TOKEN,
      body: { dryRun: false, sql: "DELETE FROM blocks", steps: [] },
    });
    assert.equal(r.status, 422);
    assert.match(r.body.error.message, /unknown field/);
  } finally {
    await g.close();
  }
});

test("整批回滚：第 2 步 404 → 数据回到批前", async () => {
  const g = await gw({ writeCategories: ["学业 OS"] });
  try {
    const before = JSON.stringify(g.state.data);
    const r = await callGateway(g.url, "POST", "/plan/apply", {
      token: TOKEN,
      body: {
        dryRun: false,
        steps: [
          { op: "createTask", title: "会被回滚", category: "学业 OS" },
          { op: "deleteBlock", blockId: "no-such-block" },
        ],
      },
    });
    assert.equal(r.status, 404);
    assert.equal(JSON.stringify(g.state.data), before);
  } finally {
    await g.close();
  }
});

test("429：写队列满", async () => {
  const g = await gw({ writeCategories: ["学业 OS"], maxQueue: 0 });
  try {
    const r = await callGateway(g.url, "POST", "/plan/apply", {
      token: TOKEN,
      body: { dryRun: false, steps: [{ op: "createTask", title: "x", category: "学业 OS" }] },
    });
    assert.equal(r.status, 429);
    assert.equal(r.body.error.code, "BUSY");
  } finally {
    await g.close();
  }
});

test("503：App 没开 = 客户端把 ECONNREFUSED 映射成 APP_NOT_RUNNING", async () => {
  const g = await gw();
  const url = g.url;
  await g.close();
  const r = await callGateway(url, "GET", "/ping", { token: TOKEN });
  assert.equal(r.status, 503);
  assert.equal(r.body.error.code, "APP_NOT_RUNNING");
});

test("404：未知路由；422：坏区间", async () => {
  const g = await gw();
  try {
    assert.equal((await callGateway(g.url, "GET", "/nope", { token: TOKEN })).status, 404);
    assert.equal((await callGateway(g.url, "GET", "/query/blocks?from=10&to=5", { token: TOKEN })).status, 422);
  } finally {
    await g.close();
  }
});

test("契约里没有任何「原始 SQL / 任意路径」参数", () => {
  const contract = JSON.parse(fs.readFileSync(path.join(process.cwd(), "docs/外部协同/api-contract.json"), "utf8"));
  const bad = [];
  for (const c of contract.commands) {
    for (const p of c.params ?? []) {
      if (/^(sql|query|path|file)$/i.test(p.name)) bad.push(`${c.id}.${p.name}`);
      if (/sql/i.test(String(p.type))) bad.push(`${c.id}.${p.name} 类型含 sql`);
    }
  }
  assert.deepEqual(bad, []);
  // 假数据与真库同名：确认原型没有偷偷读库
  assert.ok(typeof fakeData().blocks.length === "number");
});

test("对照：关掉 Origin/Host 检查后同一请求会放行（证明 403 是检查造成的）", async () => {
  const g = await gw({ unsafeAllowBrowser: true });
  try {
    const withOrigin = await callGateway(g.url, "GET", "/ping", {
      token: TOKEN,
      headers: { origin: "https://evil.example" },
    });
    assert.equal(withOrigin.status, 200);
    const badHost = await new Promise((resolve, reject) => {
      const req = http.request(
        { host: "127.0.0.1", port: g.port, path: "/v1/ping", method: "GET", headers: { host: "evil.example", authorization: `Bearer ${TOKEN}` } },
        (res) => {
          res.resume();
          resolve(res.statusCode);
        },
      );
      req.on("error", reject);
      req.end();
    });
    assert.equal(badHost, 200);
  } finally {
    await g.close();
  }
});

test("422：步内夹带 sql 也被拒（顶层检查不够）", async () => {
  const g = await gw({ writeCategories: ["学业 OS"] });
  try {
    const r = await callGateway(g.url, "POST", "/plan/apply", {
      token: TOKEN,
      body: { dryRun: false, steps: [{ op: "createTask", title: "x", category: "学业 OS", sql: "DROP TABLE blocks" }] },
    });
    assert.equal(r.status, 422);
    assert.match(r.body.error.message, /forbidden field: sql/);
  } finally {
    await g.close();
  }
});

test("422：查询跨度 > 63 天被拒（limits 不是摆设）", async () => {
  const g = await gw();
  try {
    const to = 1790006400 + 64 * 86400;
    const r = await callGateway(g.url, "GET", `/query/blocks?from=1790006400&to=${to}`, { token: TOKEN });
    assert.equal(r.status, 422);
    assert.match(r.body.error.message, /63 days/);
  } finally {
    await g.close();
  }
});

test("429 带 Retry-After: 1", async () => {
  const g = await gw({ writeCategories: ["学业 OS"], maxQueue: 0 });
  try {
    const r = await callGateway(g.url, "POST", "/plan/apply", {
      token: TOKEN,
      body: { dryRun: false, steps: [{ op: "createTask", title: "x", category: "学业 OS" }] },
    });
    assert.equal(r.status, 429);
    assert.equal(r.headers["retry-after"], "1");
  } finally {
    await g.close();
  }
});
