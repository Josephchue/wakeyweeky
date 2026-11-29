/**
 * round97（外部协同设计）：从 Rust 源码里**机器抽取**命令层事实。
 *
 * 为什么有它：`docs/素材库/外部协同-现状取证.md` 里的「73 条命令 / 谁写库 / 谁走 record」
 * 不能手抄（规矩 19）。契约（`docs/外部协同/api-contract.json`）的每一条也要能机器证明
 * 「这个命令真的存在」，所以同一份解析器给 ` contract-check.mjs` 复用。
 *
 * 只做三件事（不做通用 Rust 解析器）：
 *  1. 读 `src-tauri/src/lib.rs` 的 `generate_handler![…]` = **真实注册表**（不是 grep `#[tauri::command]`）；
 *  2. 按函数体抽参数 / 返回类型 / 是否调用 `record(`；
 *  3. 在 `db.rs` 等后端模块里找**真的会写库**的函数（SQL 写动词），传递闭包后判断命令写不写库。
 *
 * 盲点（诚实写在这里）：
 * - 只认「本文件里定义 + 同文件调用」与 `mod::fn` 全名调用；跨文件用别名导入的漏判 → 表里标 `?`；
 * - SQL 写动词只认 `INSERT` / `UPDATE` / `DELETE` 开头语句（含 `INSERT OR …`）；
 * - 宏/条件编译不展开。
 */

import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

// 只认**真的 SQL 写语句**（否则 `map.insert(...)` / `UPDATE` 字样的注释会把只读函数误判成写库）。
const WRITE_SQL = /(?:\bINSERT\s+(?:OR\s+[A-Z]+\s+)?INTO\b|\bUPDATE\s+[a-zA-Z_"`[]+\s+SET\b|\bDELETE\s+FROM\b)/i;

/** 去掉 Rust 注释与字符串字面量（保留长度，便于按位置回填）。 */
function stripNoise(src) {
  const out = src.split("");
  let i = 0;
  const n = src.length;
  let blockDepth = 0;
  while (i < n) {
    const c = src[i];
    const c2 = src[i + 1];
    if (blockDepth > 0) {
      if (c === "/" && c2 === "*") {
        blockDepth++;
        out[i] = out[i + 1] = " ";
        i += 2;
        continue;
      }
      if (c === "*" && c2 === "/") {
        blockDepth--;
        out[i] = out[i + 1] = " ";
        i += 2;
        continue;
      }
      if (c !== "\n") out[i] = " ";
      i++;
      continue;
    }
    if (c === "/" && c2 === "/") {
      while (i < n && src[i] !== "\n") {
        out[i] = " ";
        i++;
      }
      continue;
    }
    if (c === "/" && c2 === "*") {
      blockDepth = 1;
      out[i] = out[i + 1] = " ";
      i += 2;
      continue;
    }
    // raw string: r"…" / r#"…"#
    if (c === "r" && (c2 === '"' || c2 === "#")) {
      let j = i + 1;
      let hashes = 0;
      while (src[j] === "#") {
        hashes++;
        j++;
      }
      if (src[j] === '"') {
        const close = '"' + "#".repeat(hashes);
        const end = src.indexOf(close, j + 1);
        const stop = end < 0 ? n : end + close.length;
        for (let k = i; k < stop; k++) if (src[k] !== "\n") out[k] = " ";
        i = stop;
        continue;
      }
    }
    if (c === '"') {
      let j = i + 1;
      while (j < n) {
        if (src[j] === "\\") {
          j += 2;
          continue;
        }
        if (src[j] === '"') break;
        j++;
      }
      const stop = Math.min(j + 1, n);
      for (let k = i; k < stop; k++) if (src[k] !== "\n") out[k] = " ";
      i = stop;
      continue;
    }
    if (c === "'") {
      // 字符字面量 vs 生命周期：'a' 后面紧跟一个引号才算字面量
      const m = /^'(\\.|[^\\'])'/.exec(src.slice(i, i + 8));
      if (m) {
        for (let k = i; k < i + m[0].length; k++) out[k] = " ";
        i += m[0].length;
        continue;
      }
    }
    i++;
  }
  return out.join("");
}

function matchBrace(text, openIndex) {
  let depth = 0;
  for (let i = openIndex; i < text.length; i++) {
    if (text[i] === "{") depth++;
    else if (text[i] === "}") {
      depth--;
      if (depth === 0) return i;
    }
  }
  return -1;
}

/** 抓一个文件里所有 `fn NAME(...)` 及其函数体。 */
export function functionsOf(filePath) {
  const src = fs.readFileSync(filePath, "utf8");
  const clean = stripNoise(src);
  const fns = [];
  const re = /\bfn\s+([a-zA-Z0-9_]+)\s*/g;
  let m;
  while ((m = re.exec(clean))) {
    const name = m[1];
    if (name === "main") {
      // 仍然保留：main 也在注册表之外的核对里出现过
    }
    const paramsOpen = clean.indexOf("(", re.lastIndex);
    if (paramsOpen < 0) continue;
    // 找配对的右括号（参数里的括号/闭包要算层数）
    let depth = 0;
    let paramsClose = -1;
    for (let i = paramsOpen; i < clean.length; i++) {
      if (clean[i] === "(") depth++;
      else if (clean[i] === ")") {
        depth--;
        if (depth === 0) {
          paramsClose = i;
          break;
        }
      }
    }
    if (paramsClose < 0) continue;
    const paramsText = src.slice(paramsOpen + 1, paramsClose).replace(/\s+/g, " ").trim();
    // 返回类型：`)` 之后到函数体 `{`（或 `where`）；可能没有 `->`
    const after = clean.slice(paramsClose + 1);
    const braceRel = after.indexOf("{");
    if (braceRel < 0) continue;
    const headText = src.slice(paramsClose + 1, paramsClose + 1 + braceRel);
    const bodyOpen = paramsClose + 1 + braceRel;
    const bodyClose = matchBrace(clean, bodyOpen);
    if (bodyClose < 0) continue;
    const returnType = (/(->\s*)([^{]+?)(?:\s*where\b|\s*$)/.exec(headText)?.[2] ?? "").trim();
    const isAsync = /\basync\s+fn\s+$/.test(src.slice(Math.max(0, m.index - 24), re.lastIndex));
    const params = splitTopLevel(paramsText);
    fns.push({
      name,
      params,
      returnType,
      body: src.slice(bodyOpen + 1, bodyClose),
      bodyClean: clean.slice(bodyOpen + 1, bodyClose),
      isAsync,
      start: m.index,
    });
  }
  return fns;
}

function splitTopLevel(s) {
  if (!s) return [];
  const out = [];
  let depth = 0;
  let cur = "";
  for (const ch of s) {
    if ("(<[".includes(ch)) depth++;
    if (")>]".includes(ch)) depth--;
    if (ch === "," && depth === 0) {
      out.push(cur.trim());
      cur = "";
    } else cur += ch;
  }
  if (cur.trim()) out.push(cur.trim());
  return out.filter(Boolean);
}

/** `generate_handler![ commands::tasks::list_tasks, … ]` = 真正注册的命令。 */
export function registeredCommands(root) {
  const file = path.join(root, "src-tauri/src/lib.rs");
  const src = fs.readFileSync(file, "utf8");
  const start = src.indexOf("generate_handler!");
  if (start < 0) throw new Error("lib.rs 里找不到 generate_handler!");
  const open = src.indexOf("[", start);
  const close = src.indexOf("]", open);
  const block = src.slice(open + 1, close);
  return [...block.matchAll(/(?:([a-zA-Z0-9_]+)::)?([a-zA-Z0-9_]+)::([a-zA-Z0-9_]+)\s*,/g)].map((m) => ({
    module: m[2],
    fn: m[3],
    entry: `${m[2]}::${m[3]}`,
  }));
}

/** 扫 `src-tauri/src` 下全部 .rs（含 commands/*，因为命令常常只是 `*_impl` 的皮）。 */
function allRustFiles(root) {
  const out = [];
  const walk = (dir) => {
    for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
      const p = path.join(dir, e.name);
      if (e.isDirectory()) walk(p);
      else if (e.name.endsWith(".rs")) out.push(p);
    }
  };
  walk(path.join(root, "src-tauri/src"));
  return out;
}

const CALL_RE = /\b(?:(?:([a-zA-Z0-9_]+)::)+)?([a-z_][a-z0-9_]*)\s*\(/g;

/** `alias::fn` 解析成「文件 + 函数名」；`use crate::x as y;` 决定 alias。 */
function buildIndex(root, extraFiles = []) {
  const files = [...new Set([...allRustFiles(root), ...extraFiles.map((p) => path.join(root, p))])];
  const byFile = new Map(); // file → Map(name → fn)
  const aliases = new Map(); // file → Map(alias → 模块键 "a/b")
  const byName = new Map(); // name → [file, …]（同名可能不止一处）
  for (const f of files) {
    const fns = functionsOf(f);
    byFile.set(f, new Map(fns.map((fn) => [fn.name, fn])));
    for (const fn of fns) {
      if (!byName.has(fn.name)) byName.set(fn.name, []);
      byName.get(fn.name).push(f);
    }
    const src = fs.readFileSync(f, "utf8");
    const m = new Map();
    const srcRoot = path.join(root, "src-tauri/src");
    const moduleExists = (segs) => {
      const joined = segs.join("/");
      return (
        fs.existsSync(path.join(srcRoot, `${joined}.rs`)) ||
        fs.existsSync(path.join(srcRoot, joined, "mod.rs"))
      );
    };
    for (const mm of src.matchAll(/use\s+crate::([^;]+);/g)) {
      let spec = mm[1].trim();
      const asMatch = /\s+as\s+([a-zA-Z0-9_]+)$/.exec(spec);
      const rename = asMatch ? asMatch[1] : null;
      if (asMatch) spec = spec.slice(0, asMatch.index).trim();
      const brace = /^(?:([a-zA-Z0-9_:]+)::)?\{([^}]*)\}$/.exec(spec);
      if (brace) {
        const base = brace[1] ? brace[1].split("::") : [];
        for (const item of brace[2].split(",")) {
          const it = item.trim();
          if (!it) continue;
          const itRename = /^([a-zA-Z0-9_]+)\s+as\s+([a-zA-Z0-9_]+)$/.exec(it);
          const name = itRename ? itRename[1] : it;
          const alias = itRename ? itRename[2] : name;
          if (name === "self") {
            m.set(alias === "self" ? base[base.length - 1] : alias, base.join("/"));
            continue;
          }
          const full = [...base, name];
          // 导入的是模块还是模块里的条目：按文件是否存在判
          m.set(alias, moduleExists(full) ? full.join("/") : base.join("/"));
        }
        continue;
      }
      const segs = spec.split("::").filter(Boolean);
      if (!segs.length) continue;
      const alias = rename ?? segs[segs.length - 1];
      if (moduleExists(segs)) m.set(alias, segs.join("/"));
      else m.set(alias, segs.slice(0, -1).join("/"));
    }
    aliases.set(f, m);
  }
  const modFile = (key) => {
    const direct = path.join(root, "src-tauri/src", `${key}.rs`);
    if (fs.existsSync(direct)) return direct;
    const mod = path.join(root, "src-tauri/src", key, "mod.rs");
    return fs.existsSync(mod) ? mod : null;
  };
  return { byFile, aliases, byName, modFile };
}

function resolveTarget(index, file, qualifier, name) {
  if (qualifier) {
    const key = index.aliases.get(file)?.get(qualifier);
    const tf = key ? index.modFile(key) : null;
    if (tf && index.byFile.get(tf)?.has(name)) return { file: tf, name };
    return null;
  }
  if (index.byFile.get(file)?.has(name)) return { file, name };
  const hits = index.byName.get(name) ?? [];
  return hits.length === 1 ? { file: hits[0], name } : null;
}

function edgesOf(index, file, fn) {
  const out = [];
  for (const m of fn.bodyClean.matchAll(CALL_RE)) {
    const target = resolveTarget(index, file, m[1], m[2]);
    if (target) out.push(target);
  }
  // 函数当值传（`record(…, db::merge_all_pending)` 没有括号）—— 也算一条边。
  for (const m of fn.bodyClean.matchAll(/\b([a-zA-Z0-9_]+)::([a-z_][a-z0-9_]*)\b(?!\s*\()/g)) {
    const target = resolveTarget(index, file, m[1], m[2]);
    if (target) out.push(target);
  }
  return out;
}

/** 从一棵函数出发的可达集 + 属性（写 SQL / 调 record）。 */
function closure(index, start) {
  const seen = new Set();
  const queue = [start];
  const props = { writes: new Set(), record: false };
  while (queue.length) {
    const node = queue.shift();
    const key = `${node.file}::${node.name}`;
    if (seen.has(key)) continue;
    seen.add(key);
    const fn = index.byFile.get(node.file)?.get(node.name);
    if (!fn) continue;
    if (process.env.RC_DEBUG) {
      console.error(`[dbg] ${path.basename(node.file)}::${node.name} write=${WRITE_SQL.test(fn.body)}`);
    }
    if (WRITE_SQL.test(fn.body)) props.writes.add(node.name);
    if (/\brecord\s*\(/.test(fn.bodyClean)) props.record = true;
    for (const next of edgesOf(index, node.file, fn)) queue.push(next);
  }
  return { ...props, visited: seen };
}

/** 命令层事实（导出给 contract-check / 取证文档用）。 */
export function extract(root) {
  const index = buildIndex(root);
  const registered = registeredCommands(root);
  const rows = [];
  for (const entry of registered) {
    const file = path.join(root, "src-tauri/src/commands", `${entry.module}.rs`);
    const fn = index.byFile.get(file)?.get(entry.fn);
    if (!fn) {
      rows.push({ ...entry, missing: true, file: path.relative(root, file) });
      continue;
    }
    const props = closure(index, { file, name: entry.fn });
    rows.push({
      ...entry,
      file: path.relative(root, file),
      params: fn.params,
      returnType: fn.returnType,
      writes: [...props.writes].sort(),
      usesRecord: props.record,
      usesApp: /\bAppHandle\b/.test(fn.params.join(",")),
      isAsync: fn.isAsync === true,
      missing: false,
    });
  }
  return rows;
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  const args = process.argv.slice(2);
  const root = path.resolve(args.find((a) => !a.startsWith("--")) ?? ".");
  const rows = extract(root);
  const md = args.includes("--md");
  if (!md) {
    console.log(JSON.stringify(rows, null, 1));
  } else {
    console.log("| # | 命令 | 参数 | 返回 | 写库（db 写函数） | record | 备注 |");
    console.log("| --- | --- | --- | --- | --- | --- | --- |");
    rows.forEach((r, i) => {
      if (r.missing) {
        console.log(`| ${i + 1} | \`${r.entry}\` | — | — | ? | ? | **找不到函数定义** |`);
        return;
      }
      const params = r.params.map((p) => p.replace(/\s+/g, " ")).join(" · ") || "—";
      const writes = r.writes.length ? r.writes.join(", ") : "只读";
      const notes = [r.usesApp ? "有 AppHandle" : "", r.isAsync ? "async" : ""].filter(Boolean).join(" · ");
      console.log(
        `| ${i + 1} | \`${r.entry}\` | ${params} | ${r.returnType || "—"} | ${writes} | ${r.usesRecord ? "是" : "否"} | ${notes} |`,
      );
    });
  }
}
