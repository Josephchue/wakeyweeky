/**
 * round100 追加：把 `docs/外部协同/SKILL.md` 及其依赖打成一个 **npm 技能包**
 * （`packages/wakeyweeky-skill/`，多 agent 可装：Claude Code / Codex / dsh / Pi）。
 *
 * 单一真相：SKILL 正文仍以 `docs/外部协同/SKILL.md` 为准（契约表由 `skill-check --render` 管）；
 * 本脚本只做「复制 + 把仓库内路径改成包内相对路径」，并提供 `--check` 防漂移。
 *
 * 用法（仓库根）：
 *   node tools/external/make-skill-package.mjs           # 生成 / 更新包内技能目录
 *   node tools/external/make-skill-package.mjs --check   # 交付闸门：包内文件必须与源逐字节一致
 *
 * 退出码：0 = 一致 / 已写入；1 = 漂移或出错。
 */
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../..");
const PKG = "packages/wakeyweeky-skill";
const SKILL_DIR = `${PKG}/skills/wakeyweeky-external-api`;

const CHECK = process.argv.includes("--check");
const abs = (p) => path.join(ROOT, p);
const read = (p) => fs.readFileSync(abs(p), "utf8");
const exists = (p) => fs.existsSync(abs(p));

/** 仓库内路径 → 包内相对路径（顺序：先绝对示例，再目录前缀）。 */
export function rewriteForPackage(text) {
  return text
    .replaceAll(
      "D:/path/to/wakeyweeky/docs/外部协同/mcp/wakeyweeky-mcp.mjs",
      "<skill-dir>/mcp/wakeyweeky-mcp.mjs",
    )
    .replaceAll("docs/外部协同/mcp/", "mcp/")
    // MCP 测试依赖 app 仓库的 tools/external 测试床，不随技能包分发；README 里指回仓库。
    .replaceAll('node --test "mcp/mcp.test.mjs"', '在 app 仓库跑：node --test "docs/外部协同/mcp/mcp.test.mjs"')
    .replaceAll("docs/外部协同/examples/", "examples/")
    .replaceAll("docs/外部协同/api-contract.json", "references/api-contract.json");
}

/** 包内技能目录的「源 → 目标」清单（目标相对 SKILL_DIR）。 */
const FILES = [
  { out: "SKILL.md", src: "docs/外部协同/SKILL.md", rewrite: true },
  { out: "references/api-contract.json", src: "docs/外部协同/api-contract.json" },
  { out: "examples/week_plan.py", src: "docs/外部协同/examples/week_plan.py" },
  { out: "mcp/wakeyweeky-mcp.mjs", src: "docs/外部协同/mcp/wakeyweeky-mcp.mjs" },
  { out: "mcp/README.md", src: "docs/外部协同/mcp/README.md", rewrite: true },
];

function expected(entry) {
  const text = read(entry.src);
  return entry.rewrite ? rewriteForPackage(text) : text;
}

function checkVersion() {
  const app = JSON.parse(read("src-tauri/tauri.conf.json")).version;
  const pkgFile = `${PKG}/package.json`;
  if (!exists(pkgFile)) return [`缺 ${pkgFile}`];
  const pkg = JSON.parse(read(pkgFile));
  const out = [];
  if (pkg.version !== app) {
    out.push(`${pkgFile}: version=${pkg.version}，但 app=${app}（出包时一起改）`);
  }
  if (!Array.isArray(pkg.files) || !pkg.files.includes("skills")) {
    out.push(`${pkgFile}: files 必须包含 "skills"（npm pack 才会带技能）`);
  }
  if (!pkg.keywords?.includes("pi-package")) {
    out.push(`${pkgFile}: keywords 缺 "pi-package"（Pi 包画廊发现用）`);
  }
  return out;
}

function checkSkillFrontmatter() {
  const text = read(`${SKILL_DIR}/SKILL.md`);
  const fm = /^---\n([\s\S]*?)\n---\n/.exec(text)?.[1] ?? "";
  const name = /^name:\s*(.+)$/m.exec(fm)?.[1]?.trim();
  const desc = /^description:\s*(.+)$/m.exec(fm)?.[1]?.trim();
  const out = [];
  if (name !== "wakeyweeky-external-api") {
    out.push(`SKILL.md frontmatter name=${name ?? "缺"}（应为 wakeyweeky-external-api）`);
  }
  if (!desc || desc.length < 20) out.push("SKILL.md description 太短（路由不到）");
  return out;
}

function main() {
  const problems = [];
  if (CHECK) {
    for (const entry of FILES) {
      const target = `${SKILL_DIR}/${entry.out}`;
      if (!exists(target)) {
        problems.push(`缺 ${target}`);
        continue;
      }
      const want = expected(entry);
      const got = read(target);
      if (got !== want) problems.push(`漂移：${target}（跑本脚本不带 --check 重生成）`);
    }
    problems.push(...checkVersion(), ...checkSkillFrontmatter());
    if (problems.length) {
      console.error("✗ 技能包与源不一致：");
      for (const p of problems) console.error(`  - ${p}`);
      process.exit(1);
    }
    console.log(`✓ 技能包一致：${FILES.length} 个文件 · 版本 ${JSON.parse(read("src-tauri/tauri.conf.json")).version}`);
    return;
  }

  for (const entry of FILES) {
    const target = abs(`${SKILL_DIR}/${entry.out}`);
    fs.mkdirSync(path.dirname(target), { recursive: true });
    fs.writeFileSync(target, expected(entry), "utf8");
    console.log(`✓ ${SKILL_DIR}/${entry.out}`);
  }
  const v = checkVersion();
  if (v.length) {
    console.error("✗ 包元数据有问题：");
    for (const p of v) console.error(`  - ${p}`);
    process.exit(1);
  }
  console.log(`✓ 技能包已生成（${SKILL_DIR}）`);
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) main();
