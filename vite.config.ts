import { defineConfig } from "vitest/config";
import { svelte } from "@sveltejs/vite-plugin-svelte";

// Vite 配置对齐 Tauri 开发模式：
// 1. 不遮挡 Rust 侧报错；2. 固定端口 1420，被占用就失败；3. 不监听 src-tauri 目录
//
// round98（Step 1 体检发现）：round97 在 `tools/external/` 放了 Node 自带的测试
// （`node --test`），而 vitest 默认会收 `**/*.test.mjs` → `npm run test:unit` 直接红
// （「No test suite found」）。前端单测只在 `src/` 下，这里把范围钉死；
// Node 那套仍用 `node --test tools/external/*.test.mjs` 跑（两套工具互不越界）。
// 用 `vitest/config` 的 defineConfig 只是为了多一个带类型的 `test` 字段（运行时仍走 Vite）。
export default defineConfig({
  plugins: [svelte()],
  clearScreen: false,
  server: {
    port: 1420,
    strictPort: true,
    watch: { ignored: ["**/src-tauri/**"] },
  },
  test: {
    include: ["src/**/*.test.ts"],
  },
});
