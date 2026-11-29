/**
 * round97（外部协同设计）：威胁模型完整性检查。
 *
 * 只做一件事：证明 `docs/素材库/外部协同威胁模型.md` **六类威胁齐全、每类都有可测判据与残余风险**。
 * 防止「写了一篇很长的安全散文，但没有一条能验证」。
 *
 * 用法：node tools/external/threat-check.mjs [--self-test]
 * 退出码：0 全 PASS；1 有 FAIL。
 */

import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

const DOC = "docs/素材库/外部协同威胁模型.md";

const REQUIRED = [
  { id: "T1", keyword: "写连接" },
  { id: "T2", keyword: "token" },
  { id: "T3", keyword: "越权" },
  { id: "T4", keyword: "重放" },
  { id: "T5", keyword: "并发" },
  { id: "T6", keyword: "撤销" },
];

export function checkText(text) {
  const results = [];
  const lines = text.split(/\r?\n/);
  const heads = lines
    .map((l, i) => ({ l, i }))
    .filter(({ l }) => /^##\s+T[1-6]\b/.test(l))
    .map(({ l, i }) => ({ title: l, index: i }));
  const seen = new Set();
  for (const r of REQUIRED) {
    const head = heads.find((h) => h.title.startsWith(`## ${r.id}`));
    if (!head) {
      results.push({ id: r.id, ok: false, detail: `缺 ${r.id} 一节` });
      continue;
    }
    seen.add(r.id);
    const end = heads.find((h) => h.index > head.index)?.index ?? lines.length;
    const body = lines.slice(head.index, end).join("\n");
    const hasKeyword = body.toLowerCase().includes(r.keyword.toLowerCase());
    const hasCriterion = /\*\*(可测)?判据\*\*\s*[：:]/.test(body);
    const hasResidual = /\*\*残余风险\*\*\s*[：:]/.test(body);
    const ok = hasKeyword && hasCriterion && hasResidual;
    results.push({
      id: r.id,
      ok,
      detail: ok
        ? "有主题 + 判据 + 残余风险"
        : [hasKeyword ? "" : `标题/正文缺「${r.keyword}」`, hasCriterion ? "" : "缺判据", hasResidual ? "" : "缺残余风险"]
            .filter(Boolean)
            .join(" / "),
    });
  }
  const extra = heads.filter((h) => !seen.has(h.title.slice(3, 5))).map((h) => h.title);
  results.push({
    id: "T7",
    ok: extra.length === 0,
    detail: extra.length ? `多余的 T 节：${extra.join(" / ")}` : "没有多余的 T 节",
  });
  return results;
}

function print(results) {
  for (const r of results) console.log(`${r.ok ? "✓" : "✗"} ${r.id} ${r.detail}`);
  const fails = results.filter((r) => !r.ok).length;
  console.log(`\n小结：${results.length} 项 · FAIL ${fails}`);
  return fails;
}

function mutateSection(text, id, fn) {
  const lines = text.split(/\r?\n/);
  const start = lines.findIndex((l) => l.startsWith(`## ${id}`));
  if (start < 0) return text;
  let end = lines.findIndex((l, i) => i > start && /^## /.test(l));
  if (end < 0) end = lines.length;
  return [...lines.slice(0, start), ...fn(lines.slice(start, end)), ...lines.slice(end)].join("\n");
}

function selfTest(text) {
  const cases = [
    ["T2", (t) => t.replace(/^## T2[^\n]*\n[\s\S]*?(?=^## T3)/m, "")],
    ["T4", (t) => mutateSection(t, "T4", (s) => s.filter((l) => !l.includes("判据")))],
    ["T6", (t) => mutateSection(t, "T6", (s) => s.filter((l) => !l.includes("残余风险")))],
  ];
  let bad = 0;
  for (const [expected, mutate] of cases) {
    const mutated = mutate(text);
    const results = checkText(mutated);
    const target = results.find((r) => r.id === expected);
    const ok = target && !target.ok;
    console.log(`${ok ? "✓" : "✗"} 自检 ${expected} 能被抓红：${target ? target.detail : "（没找到该项）"}`);
    if (!ok) bad++;
  }
  const good = checkText(text);
  const goodFails = good.filter((r) => !r.ok);
  console.log(`${goodFails.length === 0 ? "✓" : "✗"} 合格文档：FAIL ${goodFails.length}`);
  if (goodFails.length) bad++;
  console.log(bad === 0 ? "\n自检通过：坏样本都报错，合格样本不误报" : `\n自检失败：${bad} 条`);
  return bad;
}

const isMain = process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href;
if (isMain) {
  const args = process.argv.slice(2);
  const root = path.resolve(args.find((a) => !a.startsWith("--")) ?? ".");
  const text = fs.readFileSync(path.join(root, DOC), "utf8");
  if (args.includes("--self-test")) process.exit(selfTest(text) === 0 ? 0 : 1);
  process.exit(print(checkText(text)) === 0 ? 0 : 1);
}
