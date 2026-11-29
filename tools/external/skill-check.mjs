/**
 * round97 Step 9：SKILL 一致性检查（+ 生成契约表）。
 *
 * 为什么：SKILL 是外部 agent 唯一会读的东西；它里面的命令/错误码**必须与契约一致**，
 * 否则 agent 会照着错的表去编端点（比没有 SKILL 更糟）。
 *
 * 用法：
 *   node tools/external/skill-check.mjs --render     # 用契约重写 SKILL 里的表（唯一允许的手改之外）
 *   node tools/external/skill-check.mjs              # 校验：frontmatter / 表一致 / 命令名 / 错误码 / 提示词长度
 *   node tools/external/skill-check.mjs --self-test  # 先证红：坏 SKILL 必被抓
 *
 * 退出码：0 全 PASS；1 有 FAIL。
 */

import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

const SKILL = "docs/外部协同/SKILL.md";
const PROMPT = "docs/外部协同/提示词.md";
const CONTRACT = "docs/外部协同/api-contract.json";
const BEGIN = "<!-- BEGIN:contract-table -->";
const END = "<!-- END:contract-table -->";

const CAP_READ = new Set(["read", "audit", "auth", "refresh"]);

export function renderTable(contract) {
  const lines = ["| 命令 | 路由 | 可用 | 权限 |", "| --- | --- | --- | --- |"];
  for (const c of contract.commands) {
    const scope = CAP_READ.has(c.capability) ? "read" : "write:category";
    lines.push(`| \`${c.id}\` | \`${c.method} ${c.path}\` | ${c.availability} | ${scope} |`);
  }
  return lines.join("\n");
}

function frontmatter(text) {
  const m = /^---\n([\s\S]*?)\n---\n/.exec(text);
  if (!m) return null;
  const fields = {};
  for (const line of m[1].split("\n")) {
    const kv = /^([a-zA-Z_]+):\s*(.+)$/.exec(line);
    if (kv) fields[kv[1]] = kv[2].trim().replace(/^"|"$/g, "");
  }
  return fields;
}

function between(text, a, b) {
  const i = text.indexOf(a);
  const j = text.indexOf(b, i + a.length);
  if (i < 0 || j < 0) return null;
  return text.slice(i + a.length, j).trim();
}

export function checkSkill(text, contract, promptText) {
  const out = [];
  const add = (id, ok, detail) => out.push({ id, ok, detail });

  const fm = frontmatter(text);
  add("S1", Boolean(fm && fm.name && fm.description && fm.license), fm ? `name=${fm.name} · license=${fm.license}` : "缺 frontmatter");

  const table = between(text, BEGIN, END);
  const expected = renderTable(contract);
  add("S2", table === expected, table == null ? "缺 contract-table 标记" : table === expected ? `${contract.commands.length} 行与契约一致` : "表与契约不一致（跑 --render）");

  const ids = new Set(contract.commands.map((c) => c.id));
  const mentioned = new Set(
    [...text.matchAll(/`([a-zA-Z]+\.[a-zA-Z]+)`/g)]
      .map((m) => m[1])
      // 只看「像命令 id」的：query./plan./auth./event. 前缀，或契约里点名的写命令
      .filter((t) => /^(query|plan|auth|event)\./.test(t) || ids.has(t)),
  );
  const unknownIds = [...mentioned].filter((id) => !ids.has(id));
  add("S3", unknownIds.length === 0, unknownIds.length ? `不存在的命令 id：${unknownIds.join(", ")}` : `${mentioned.size} 个引用的 id 全在契约里`);

  // 错误码：只查「错误码」一节的表格单元格里的全大写 code
  const errSection = (/##\s*5\.[^\n]*\n([\s\S]*?)(?=\n##\s)/.exec(text) ?? [])[1] ?? "";
  const errRows = errSection
    .split(/\r?\n/)
    .filter((l) => l.startsWith("|") && !/^\|\s*-/.test(l) && !/^\|\s*HTTP\s*\|/.test(l));
  const codesInSkill = new Set([...errRows.join("\n").matchAll(/\|\s*`?([A-Z][A-Z_]{3,})`?\s*\|/g)].map((m) => m[1]));
  const codes = new Set(contract.errors.map((e) => e.code));
  const unknownCodes = [...codesInSkill].filter((c) => !codes.has(c));
  const missingCodes = [...codes].filter((c) => !codesInSkill.has(c));
  add(
    "S4",
    unknownCodes.length === 0 && missingCodes.length === 0,
    unknownCodes.length ? `错误码不在契约：${unknownCodes.join(", ")}` : missingCodes.length ? `错误码缺：${missingCodes.join(", ")}` : `${codesInSkill.size} 个错误码与契约一致`,
  );

  const promptLines = promptText.split(/\r?\n/).length;
  add("S5", promptLines <= 40 && promptText.includes("SKILL.md"), `${promptLines} 行 · 指向 SKILL.md=${promptText.includes("SKILL.md")}`);

  add("S6", text.includes("不要直接打开") || text.includes("唯一写者"), "有「不要直连 SQLite」的边界句");
  return out;
}

function print(results) {
  for (const r of results) console.log(`${r.ok ? "✓" : "✗"} ${r.id} ${r.detail}`);
  const fails = results.filter((r) => !r.ok).length;
  console.log(`\n小结：${results.length} 项 · FAIL ${fails}`);
  return fails;
}

function selfTest(text, contract, prompt) {
  const cases = [
    ["S1", (t) => t.replace(/^license:.*$/m, "")],
    ["S2", (t) => t.replace("| `query.tasks` |", "| `query.tasksXXX` |")],
    ["S3", (t) => t.replace("`query.week`", "`query.nope`")],
    ["S4", (t) => t.replace("`VERSION_CONFLICT`", "`VERSION_NOPE`")],
    ["S6", (t) => t.replace("不要直接打开", "可以打开").replace("唯一写者", "任意写者")],
  ];
  let bad = 0;
  for (const [expected, mutate] of cases) {
    const results = checkSkill(mutate(text), contract, prompt);
    const target = results.find((r) => r.id === expected);
    const ok = target && !target.ok;
    console.log(`${ok ? "✓" : "✗"} 自检 ${expected} 能被抓红：${target ? target.detail : "（没找到该项）"}`);
    if (!ok) bad++;
  }
  const good = checkSkill(text, contract, prompt);
  const goodFails = good.filter((r) => !r.ok);
  console.log(`${goodFails.length === 0 ? "✓" : "✗"} 合格 SKILL：FAIL ${goodFails.length}`);
  if (goodFails.length) bad++;
  console.log(bad === 0 ? "\n自检通过：坏样本都报错，合格样本不误报" : `\n自检失败：${bad} 条`);
  return bad;
}

const isMain = process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href;
if (isMain) {
  const args = process.argv.slice(2);
  const root = path.resolve(args.find((a) => !a.startsWith("--")) ?? ".");
  const contract = JSON.parse(fs.readFileSync(path.join(root, CONTRACT), "utf8"));
  const skillPath = path.join(root, SKILL);
  const skill = fs.readFileSync(skillPath, "utf8");
  const prompt = fs.readFileSync(path.join(root, PROMPT), "utf8");

  if (args.includes("--render")) {
    const table = renderTable(contract);
    const block = `${BEGIN}\n${table}\n${END}`;
    const re = new RegExp(`${BEGIN}[\\s\\S]*?${END}`);
    fs.writeFileSync(skillPath, skill.replace(re, block), "utf8");
    console.log(`已用契约重写 ${SKILL} 的表（${contract.commands.length} 行）`);
    process.exit(0);
  }
  if (args.includes("--self-test")) process.exit(selfTest(skill, contract, prompt) === 0 ? 0 : 1);
  process.exit(print(checkSkill(skill, contract, prompt)) === 0 ? 0 : 1);
}
