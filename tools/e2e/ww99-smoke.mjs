// round99（外部协同 v2）· **真二进制冒烟**：便携副本 + 真 HTTP + CDP 调命令。
//
// 为什么要有它：Rust 集成测试跑的是「同一个进程里的函数」；这里跑的是**真 exe / 真 WebView2 /
// 真网关线程 / 真 sqlite 文件**。验的正是测试盖不住的那半场：
// 设置页开关 → 网关启停、真实请求体 / 头、撤销按钮、关停后端口真的没了。
//
// 用法（仓库根）：
//   node tools/e2e/ww99-smoke.mjs --exe src-tauri/target/release/wakeyweeky.exe
//   node tools/e2e/ww99-smoke.mjs --exe <path> --cdp 9333
//
// 安全边界（硬规矩）：
// - **绝不碰真库**：便携副本（`%TEMP%\ww99-smoke-*`）里跑；开工 / 收工各比一次真库 sha256；
// - 只删自己这次建的临时文件（**逐个明确路径**，不递归删目录）；
// - 启动前确保没有同名 identifier 的实例在跑（本 smoke 用配置覆盖 identifier，不抢你正在用的 App）。
import { spawn, execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  existsSync,
  mkdirSync,
  readFileSync,
  rmSync,
  readdirSync,
  statSync,
  writeFileSync,
  copyFileSync,
} from "node:fs";
import os from "node:os";
import path from "node:path";

const args = process.argv.slice(2);
const arg = (name, fallback = null) => {
  const i = args.indexOf(name);
  return i >= 0 ? (args[i + 1] ?? fallback) : fallback;
};
const EXE = path.resolve(arg("--exe", "src-tauri/target/release/wakeyweeky.exe"));
const CDP_PORT = Number(arg("--cdp", "9333"));
const REAL_DB = arg(
  "--real-db",
  path.join(os.homedir(), "AppData", "Roaming", "com.wakeyweeky.app", "wakeyweeky.sqlite"),
);

if (!existsSync(EXE)) {
  console.error(`✗ 找不到 exe：${EXE}`);
  process.exit(2);
}

const sha = (file) => (existsSync(file) ? createHash("sha256").update(readFileSync(file)).digest("hex") : "missing");
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const realBefore = {
  db: sha(REAL_DB),
  wal: sha(`${REAL_DB}-wal`),
  shm: sha(`${REAL_DB}-shm`),
};

const tmp = path.join(os.tmpdir(), `ww99-smoke-${Date.now().toString(36)}`);
mkdirSync(tmp, { recursive: true });
const localExe = path.join(tmp, "wakeyweeky.exe");
copyFileSync(EXE, localExe);
writeFileSync(path.join(tmp, "portable.flag"), "");
// 便携模式的数据目录是 `<exe 旁>/data/`（`portable::DB_DIR`）—— 必须在这里预建一个**空库文件**：
// 缺席时 `adopt_if_needed` 会把真库 `VACUUM INTO` 过来（内容不变，但会 checkpoint 真库的 WAL：
// sha256 会变，round100.1 第一次跑就栽在这 —— 误以为写进真库了）。
const dataDir = path.join(tmp, "data");
mkdirSync(dataDir, { recursive: true });
writeFileSync(path.join(dataDir, "wakeyweeky.sqlite"), "");

const results = [];
const check = (name, ok, detail = "") => {
  results.push({ name, ok, detail });
  console.log(`${ok ? "✓" : "✗"} ${name}${detail ? ` —— ${detail}` : ""}`);
};

let child = null;
let cdp = null;

/** 起一个最小 CDP 客户端（Node 自带 WebSocket）：发 Runtime.evaluate，按 id 收结果。 */
async function connectCdp() {
  const list = await (await fetch(`http://127.0.0.1:${CDP_PORT}/json/list`)).json();
  const page = list.find((t) => t.type === "page" && t.webSocketDebuggerUrl);
  if (!page) throw new Error("没找到页面 target");
  const ws = new WebSocket(page.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    ws.addEventListener("open", resolve, { once: true });
    ws.addEventListener("error", reject, { once: true });
  });
  let nextId = 1;
  const pending = new Map();
  ws.addEventListener("message", (ev) => {
    const msg = JSON.parse(ev.data);
    if (msg.id && pending.has(msg.id)) {
      pending.get(msg.id)(msg);
      pending.delete(msg.id);
    }
  });
  const send = (method, params) =>
    new Promise((resolve) => {
      const id = nextId++;
      pending.set(id, resolve);
      ws.send(JSON.stringify({ id, method, params }));
    });
  return {
    async evalExpr(expression) {
      const res = await send("Runtime.evaluate", {
        expression,
        awaitPromise: true,
        returnByValue: true,
      });
      if (res.result?.exceptionDetails) {
        throw new Error(JSON.stringify(res.result.exceptionDetails).slice(0, 300));
      }
      return res.result?.result?.value;
    },
    close() {
      try {
        ws.close();
      } catch {
        /* 忽略 */
      }
    },
  };
}

/** 调一个 Tauri 命令（走真前端的 invoke —— 与用户点设置页按钮同一条路）。 */
const invoke = (cmd, payload) =>
  cdp.evalExpr(
    `window.__TAURI_INTERNALS__.invoke(${JSON.stringify(cmd)}, ${JSON.stringify(payload ?? {})})`,
  );

async function http(method, target, { token, body, headers = {}, length } = {}) {
  const url = `${base}${target}`;
  const h = { ...headers };
  if (token) h.authorization = `Bearer ${token}`;
  if (body !== undefined) h["content-type"] = "application/json";
  const res = await fetch(url, {
    method,
    headers: h,
    body: body === undefined ? undefined : JSON.stringify(body),
    // 413 用声明的 Content-Length 判：fetch 不让改，这条单独用裸 TCP 发（见 oversized 测试）
  });
  const text = await res.text();
  let json = null;
  try {
    json = text ? JSON.parse(text) : null;
  } catch {
    json = null;
  }
  return { status: res.status, text, json, headers: res.headers, length };
}

let base = "";

try {
  // ① 起真 exe（便携 + CDP）
  child = spawn(localExe, [], {
    env: {
      ...process.env,
      WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${CDP_PORT}`,
    },
    stdio: "ignore",
  });

  // ② 等 CDP → 连上
  let ready = false;
  for (let i = 0; i < 100 && !ready; i++) {
    await sleep(300);
    try {
      await (await fetch(`http://127.0.0.1:${CDP_PORT}/json/version`)).json();
      ready = true;
    } catch {
      /* 还没起 */
    }
  }
  check("CDP 就绪（真 WebView2）", ready, ready ? "" : "等不到调试端口");
  if (!ready) throw new Error("CDP 没起来");
  cdp = await connectCdp();

  // ②b 等前端真的挂起来（`__TAURI_INTERNALS__` 是 Tauri v2 注入的；页面还在加载时没有）
  let tauriReady = false;
  for (let i = 0; i < 60 && !tauriReady; i++) {
    tauriReady = await cdp
      .evalExpr("!!(window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke)")
      .catch(() => false);
    if (!tauriReady) await sleep(250);
  }
  check("前端已挂载（__TAURI_INTERNALS__ 可用）", tauriReady);
  if (!tauriReady) throw new Error("Tauri 前端没挂起来");

  // ③ 先确认这次用的是**临时便携库**（不是真库，也没触发 adopt）——
  // 不过这关就不写任何东西（避免「以为在測临时库，其实动了真库」）。
  const dataInfo = await invoke("get_data_info");
  const tempOk =
    dataInfo?.portable === true &&
    dataInfo?.adopted === false &&
    String(dataInfo?.current?.dir ?? "")
      .toLowerCase()
      .startsWith(tmp.toLowerCase());
  check(
    "数据目录 = 临时便携目录（portable / 没 adopt 真库）",
    tempOk,
    `portable=${dataInfo?.portable} adopted=${dataInfo?.adopted} dir=${dataInfo?.current?.dir}`,
  );
  if (!tempOk) throw new Error("没落在临时库上 —— 立即停，不写任何东西");

  // ③ 用设置页同款命令开网关（CDP 调真命令）→ 自动一条 token（默认标签 + 只勾未分类）
  await invoke("set_setting", { key: "external_api_enabled", value: "1" });
  await sleep(600);
  const status = await invoke("external_api_status");
  const tokens = await invoke("external_api_tokens");
  const auto = tokens[0];
  check(
    "开开关 → 网关在监听 + 自动生成一条 token（默认标签 / 默认范围）",
    status.running === true &&
      tokens.length === 1 &&
      typeof auto?.label === "string" &&
      (auto.label.startsWith("新建 token") || auto.label.startsWith("New token")) &&
      Array.isArray(auto.writeCategories) &&
      auto.writeCategories.length === 0 &&
      auto.allowUncategorized === true,
    `port=${status.port} label=${auto?.label} scope=${JSON.stringify(auto?.writeCategories)} uncat=${auto?.allowUncategorized}`,
  );
  base = `http://127.0.0.1:${status.port}/v1`;

  // ④ 鉴权 + 默认范围（未分类可写；命名分类不可写）+ 新建一条带「学业 OS」范围的 token
  const noAuth = await http("GET", "/ping");
  check("无 token → 401", noAuth.status === 401, String(noAuth.status));
  const autoPing = await http("GET", "/ping", { token: auto?.token });
  check(
    "默认 token 的 scopes = read + uncategorized（不含命名分类）",
    autoPing.status === 200 &&
      (autoPing.json?.scopes ?? []).includes("write:uncategorized") &&
      !(autoPing.json?.scopes ?? []).some((sc) => sc.startsWith("write:category:")),
    JSON.stringify(autoPing.json?.scopes),
  );
  const scoped = await invoke("external_api_create_token", {
    label: "学业OS",
    writeCategories: ["学业 OS"],
    allowNewCategory: false,
    allowUncategorized: false,
  });
  check(
    "新建带范围的 token（分类 = 学业 OS）",
    scoped?.id &&
      JSON.stringify(scoped.writeCategories) === JSON.stringify(["学业 OS"]) &&
      scoped.allowUncategorized === false,
    `label=${scoped?.label} scope=${JSON.stringify(scoped?.writeCategories)}`,
  );
  const token = scoped?.token;
  const ping = await http("GET", "/ping", { token });
  check(
    "ping → 200 且 scopes 含写分类",
    ping.status === 200 && (ping.json?.scopes ?? []).includes("write:category:学业 OS"),
    JSON.stringify(ping.json?.scopes),
  );

  // ⑤ 单写：建任务 + 建块
  const t = await http("POST", "/tasks", { token, body: { title: "线代 3.2", category: "学业 OS" } });
  const taskId = t.json?.task?.id;
  check("POST /tasks → 200", t.status === 200 && !!taskId, t.text.slice(0, 120));
  const b = await http("POST", "/blocks", {
    token,
    body: { taskId, startAt: 1790006400 + 9 * 3600, endAt: 1790006400 + 10 * 3600 },
  });
  check("POST /blocks → 200", b.status === 200 && !!b.json?.block?.id, b.text.slice(0, 120));

  // weekStart 必须是**本机周一 00:00** —— 由块时间反算（不写死 UTC 值）
  const baseTs = 1790006400;
  const dayOf = (ts) => {
    const d = new Date(ts * 1000);
    return new Date(d.getFullYear(), d.getMonth(), d.getDate());
  };
  const mondayOf = (ts) => {
    const day = dayOf(ts);
    const back = (day.getDay() + 6) % 7; // 周一 = 0
    return Math.floor((day.getTime() - back * 86400_000) / 1000);
  };

  // ⑤b 写后 ≤3 秒界面自己刷新（`data-changed` → 前端整周重拉）：造一个**本周**的块，看 DOM 里出现它
  const nowWeek = mondayOf(Math.floor(Date.now() / 1000));
  const liveStart = nowWeek + 9 * 3600;
  const liveTask = await http("POST", "/tasks", { token, body: { title: "刷新探针", category: "学业 OS" } });
  const liveBlock = await http("POST", "/blocks", {
    token,
    body: { taskId: liveTask.json?.task?.id, startAt: liveStart, endAt: liveStart + 1800 },
  });
  const liveId = liveBlock.json?.block?.id;
  let appeared = false;
  for (let i = 0; i < 15 && !appeared; i++) {
    await sleep(200);
    appeared = await cdp
      .evalExpr(`!!document.querySelector('[data-block-id="${liveId}"]')`)
      .catch(() => false);
  }
  check("写后 ≤3 秒界面自己出现新块（data-changed）", appeared, liveId ?? "没建成");

  // ⑥ 批量：dryRun 不写 / 真写 / 409
  const steps = [
    { op: "createTask", title: "计划任务", category: "学业 OS" },
    { op: "createBlock", taskRef: "$0", startAt: 1790006400 + 12 * 3600, endAt: 1790006400 + 13 * 3600 },
  ];
  const dry = await http("POST", "/plan/apply", { token, body: { dryRun: true, steps } });
  check(
    "plan/apply dryRun → 200 + willChange",
    dry.status === 200 && dry.json?.willChange?.tasks === 1,
    JSON.stringify(dry.json?.willChange),
  );
  const real = await http("POST", "/plan/apply", {
    token,
    body: { dryRun: false, steps },
    headers: { "idempotency-key": "smoke-1" },
  });
  check("plan/apply 真写 → 200 + batchId", real.status === 200 && !!real.json?.batchId, real.text.slice(0, 120));
  const replay = await http("POST", "/plan/apply", {
    token,
    body: { dryRun: false, steps },
    headers: { "idempotency-key": "smoke-1" },
  });
  check("同幂等键重放 → 同一 batchId", replay.json?.batchId === real.json?.batchId, replay.text.slice(0, 80));
  const stale = await http("POST", "/plan/apply", {
    token,
    body: { dryRun: false, expectedVersion: 999, steps: [steps[0]] },
  });
  check("过期 expectedVersion → 409", stale.status === 409, stale.text.slice(0, 120));

  // ⑥b 读回逐项核对（合成计划落库后与提交的分毫不差；重放没有多建）
  const WEEK = mondayOf(baseTs + 9 * 3600);
  const week = await http("GET", `/query/week?weekStart=${WEEK}`, { token });
  const blocks = week.json?.blocks ?? [];
  const planBlock = blocks.find((x) => x.startAt === baseTs + 12 * 3600);
  const seedBlock = blocks.find((x) => x.startAt === baseTs + 9 * 3600);
  const planTask = (week.json?.tasks ?? []).find((x) => x.id === planBlock?.taskId);
  check(
    "读回逐项：种子块 + 计划块都在、时间/分类对",
    week.status === 200 &&
      blocks.length === 2 &&
      !!seedBlock &&
      !!planBlock &&
      planBlock.endAt === baseTs + 13 * 3600 &&
      planTask?.title === "计划任务" &&
      planTask?.category === "学业 OS",
    `${blocks.length} 块 · 计划任务=${planTask?.title}/${planTask?.category}`,
  );
  check("幂等重放没有多建", blocks.length === 2, String(blocks.length));

  // ⑦ 403（没勾的分类）
  const denied = await http("POST", "/tasks", { token, body: { title: "开会", category: "工作" } });
  check("越权分类 → 403 + 分类名", denied.status === 403 && denied.text.includes("工作"), denied.text.slice(0, 120));

  // ⑧ 413（裸 TCP：显式声明超 1 MiB 的 Content-Length）
  const port = status.port;
  const net = await import("node:net");
  const oversized = await new Promise((resolve) => {
    const sock = net.connect(port, "127.0.0.1", () => {
      sock.write(
        `POST /v1/tasks HTTP/1.1\r\nHost: 127.0.0.1:${port}\r\nAuthorization: Bearer ${token}\r\n` +
          "Content-Type: application/json\r\nContent-Length: 1048577\r\nConnection: close\r\n\r\n{}",
      );
    });
    let raw = "";
    sock.on("data", (d) => (raw += d.toString()));
    sock.on("end", () => resolve(raw));
    sock.on("error", (e) => resolve(`ERR ${e.code}`));
    setTimeout(() => {
      sock.destroy();
      resolve(raw);
    }, 3000);
  });
  check("请求体 >1 MiB → 413", /^HTTP\/1\.1 413/.test(oversized), oversized.split("\r\n")[0]);

  // ⑨ 审计
  const audit = await http("GET", "/audit", { token });
  const entries = Array.isArray(audit.json) ? audit.json : [];
  const auditHasBatch = entries.some((e) => e.batchId === real.json?.batchId);
  const auditHasTitle = JSON.stringify(entries).includes("线代");
  check("GET /audit 有这批外部写、且不含标题", audit.status === 200 && auditHasBatch && !auditHasTitle, `${entries.length} 条`);

  // ⑩ 撤销（CDP 调真 undo：整批一步）
  const before = await http("GET", `/query/tasks?includeArchived=1`, { token });
  const undo = await invoke("undo");
  const after = await http("GET", `/query/tasks?includeArchived=1`, { token });
  check(
    "Ctrl+Z 一步撤掉最近一批（真命令）",
    !!undo?.label && after.json.length === before.json.length - 1,
    `label=${undo?.label} ${before.json?.length}→${after.json?.length}`,
  );

  // ⑩c EX-8 / EX-9（1.3.1）：新分类自动归属 + 一批带估值/块名 + 回 id
  const newcat = await invoke("external_api_create_token", {
    label: "项目E2E",
    writeCategories: ["学业 OS"],
    allowNewCategory: true,
    allowUncategorized: false,
  });
  const nc = await http("POST", "/tasks", {
    token: newcat?.token,
    body: { title: "重构", category: "项目E2E" },
  });
  const ncTaskId = nc.json?.task?.id;
  check(
    "EX-8：开了「允许新建分类」→ 建新分类 200",
    nc.status === 200 && !!ncTaskId,
    nc.text.slice(0, 120),
  );
  const ncBlock = await http("POST", "/blocks", {
    token: newcat?.token,
    body: { taskId: ncTaskId, startAt: baseTs + 15 * 3600, endAt: baseTs + 16 * 3600 },
  });
  const whoNew = await http("GET", "/whoami", { token: newcat?.token });
  check(
    "EX-8：同一 token 下一次就能写这个新分类（不再是 403）",
    ncBlock.status === 200 &&
      (whoNew.json?.writeCategories ?? []).includes("项目E2E"),
    `block=${ncBlock.status} whoami=${JSON.stringify(whoNew.json?.writeCategories)}`,
  );
  const deniedNew = await http("POST", "/tasks", {
    token,
    body: { title: "越权新分类", category: "另一个新分类" },
  });
  const whoDenied = await http("GET", "/whoami", { token });
  check(
    "EX-8 反向：没开开关的 token 建新分类仍 403、也不偷加范围",
    deniedNew.status === 403 &&
      !(whoDenied.json?.writeCategories ?? []).includes("另一个新分类"),
    `${deniedNew.status} · ${JSON.stringify(whoDenied.json?.writeCategories)}`,
  );

  const ex9Steps = [
    { op: "createTask", title: "计划带估值", category: "项目E2E", estimatedMinutes: 45 },
    {
      op: "createBlock",
      taskRef: "$0",
      startAt: baseTs + 17 * 3600,
      endAt: baseTs + 18 * 3600,
      label: "E2E作业",
    },
  ];
  const ex9 = await http("POST", "/plan/apply", {
    token: newcat?.token,
    body: { dryRun: false, steps: ex9Steps },
    headers: { "idempotency-key": "smoke-ex9" },
  });
  const ex9TaskId = ex9.json?.taskIds?.[0];
  const ex9BlockId = ex9.json?.blockIds?.[0];
  check(
    "EX-9：一批带 estimatedMinutes/label → 200 且回 taskIds/blockIds",
    ex9.status === 200 && !!ex9TaskId && !!ex9BlockId,
    ex9.text.slice(0, 140),
  );
  const week2 = await http("GET", `/query/week?weekStart=${WEEK}`, { token: newcat?.token });
  const ex9Task = (week2.json?.tasks ?? []).find((x) => x.id === ex9TaskId);
  const ex9Block = (week2.json?.blocks ?? []).find((x) => x.id === ex9BlockId);
  check(
    "EX-9：读回有估值 45 / 块名 E2E作业（同一批落库）",
    ex9Task?.estimatedMinutes === 45 && ex9Block?.label === "E2E作业",
    `estimate=${ex9Task?.estimatedMinutes} label=${ex9Block?.label}`,
  );
  const undoEx9 = await invoke("undo");
  const week3 = await http("GET", `/query/week?weekStart=${WEEK}`, { token: newcat?.token });
  check(
    "EX-9：一次 Ctrl+Z 整批回（估值/块名那批不留半截）",
    !!undoEx9?.label &&
      !(week3.json?.tasks ?? []).some((x) => x.id === ex9TaskId) &&
      !(week3.json?.blocks ?? []).some((x) => x.id === ex9BlockId),
    `label=${undoEx9?.label}`,
  );

  // ⑩b 删除式吊销：删了这条 → 下一个请求 401；列表里不再有它（不留已吊销行）
  const deleted = await invoke("external_api_revoke_token", { id: scoped.id });
  const afterDelete = await http("GET", "/ping", { token });
  const tokensAfter = await invoke("external_api_tokens");
  check(
    "删除 token → 401 + 列表里消失（不留已吊销）",
    deleted === true &&
      afterDelete.status === 401 &&
      tokensAfter.every((t) => t.id !== scoped.id) &&
      tokensAfter.every((t) => t.revokedAt == null),
    `deleted=${deleted} status=${afterDelete.status} 剩 ${tokensAfter.length} 条`,
  );
  check(
    "默认 token 仍可用（删一条不影响别的）",
    (await http("GET", "/ping", { token: auto.token })).status === 200,
  );

  // ⑪ 关开关 → 端口真的没了（裸 TCP：fetch 的 keep-alive 池会骗出「还活着」）
  await invoke("set_setting", { key: "external_api_enabled", value: "0" });
  const probeClose = async () => {
    const net2 = await import("node:net");
    return new Promise((resolve) => {
      const sock = net2.connect(port, "127.0.0.1", () => {
        sock.destroy();
        resolve("connected");
      });
      sock.on("error", (e) => resolve(e.code ?? "ERR"));
      setTimeout(() => {
        sock.destroy();
        resolve("timeout");
      }, 600);
    });
  };
  let closed = "connected";
  for (let i = 0; i < 10 && closed !== "ECONNREFUSED"; i++) {
    await sleep(300);
    closed = await probeClose();
  }
  check("关开关 → 端口释放（新连接被拒）", closed === "ECONNREFUSED", closed);
} catch (err) {
  check("冒烟脚本自身跑通", false, String(err?.message ?? err));
} finally {
  if (cdp) cdp.close();
  if (child && child.pid) {
    try {
      execFileSync("taskkill", ["/PID", String(child.pid), "/T", "/F"], { stdio: "ignore" });
    } catch {
      /* 已经退了 */
    }
  }
  await sleep(800);
  // 真库零接触
  const realAfter = {
    db: sha(REAL_DB),
    wal: sha(`${REAL_DB}-wal`),
    shm: sha(`${REAL_DB}-shm`),
  };
  check(
    "真库（主库 / WAL / SHM）前后完全一致",
    JSON.stringify(realBefore) === JSON.stringify(realAfter),
    `${realBefore.db.slice(0, 8)}… / ${realAfter.db.slice(0, 8)}…`,
  );
  // 只删自己这次建的文件（逐个明确路径；便携模式的库在 `<tmp>/data/` 里）
  for (const dir of [dataDir, tmp]) {
    if (!existsSync(dir)) continue;
    try {
      for (const name of readdirSync(dir)) {
        const p = path.join(dir, name);
        if (statSync(p).isFile()) rmSync(p);
      }
    } catch {
      /* 文件被占用就留着（下一轮清理） */
    }
  }
  for (const dir of [dataDir, tmp]) {
    try {
      execFileSync("cmd", ["/c", "rmdir", dir], { stdio: "ignore" });
    } catch {
      /* 留一个空目录不是问题 */
    }
  }
}

const fails = results.filter((r) => !r.ok).length;
console.log(`\n小结：${results.length} 项 · FAIL ${fails}`);
process.exit(fails === 0 ? 0 : 1);
