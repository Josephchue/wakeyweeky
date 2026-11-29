/**
 * round98（外部协同 v1）：`data-changed` → 整周重拉 的回归防线。
 *
 * 为什么单独一个文件：预览断言只能证明「界面上真的变了」，证明不了**监听真的注册过**
 * （v1 没有写路径，只能靠假后端 `__emitEvent`）。这里直接对着假 IPC 验：
 * 订阅有没有发生、api / legacy 的提示差异、busy 时顺延、`stopDataWatch` 会不会退订。
 *
 * 「拔掉监听必红」：`startDataWatch` 里不再订阅 → 本文件第 1 条用例立刻失败。
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const bus = vi.hoisted(() => ({
  handler: null as null | ((p: { batchId: string | null; weeks: number[]; tasks: string[]; source: "api" | "legacy" }) => unknown),
  unlisten: vi.fn(),
}));

vi.mock("../ipc/events", () => ({
  onDataChanged: vi.fn(async (fn: typeof bus.handler) => {
    bus.handler = fn;
    return bus.unlisten;
  }),
}));
vi.mock("../ipc/data", () => ({ getDataVersionQuiet: vi.fn(async () => 1) }));
vi.mock("./blocks.svelte", () => ({ reloadWeek: vi.fn(async () => undefined) }));
vi.mock("./tasks.svelte", () => ({ loadTasks: vi.fn(async () => undefined) }));
vi.mock("./sequences.svelte", () => ({ reloadSequences: vi.fn(async () => undefined) }));
vi.mock("./ui.svelte", () => ({ toast: vi.fn(), editing: { blockId: null } }));
vi.mock("./drag.svelte", () => ({ drag: { blockId: null, taskId: null } }));
vi.mock("./selection.svelte", () => ({ selection: { grabbed: false } }));
vi.mock("../i18n/i18n.svelte", () => ({ t: (key: string) => key }));

const events = await import("../ipc/events");
const data = await import("../ipc/data");
const blocks = await import("./blocks.svelte");
const tasks = await import("./tasks.svelte");
const sequences = await import("./sequences.svelte");
const ui = await import("./ui.svelte");
const dragStore = await import("./drag.svelte");
const selectionStore = await import("./selection.svelte");
const { applyDataChanged, pollDataVersion, startDataWatch, stopDataWatch } = await import(
  "./datasync.svelte"
);

function payload(source: "api" | "legacy") {
  return { batchId: null, weeks: [], tasks: [], source };
}

const reloads = () =>
  vi.mocked(tasks.loadTasks).mock.calls.length +
  vi.mocked(blocks.reloadWeek).mock.calls.length +
  vi.mocked(sequences.reloadSequences).mock.calls.length;

beforeEach(() => {
  // `startDataWatch` 在 node 环境里会因为「没有 window」直接返回（产品里的守门）
  vi.stubGlobal("window", {});
  vi.useFakeTimers();
  vi.clearAllMocks();
  bus.handler = null;
  dragStore.drag.blockId = null;
  dragStore.drag.taskId = null;
  selectionStore.selection.grabbed = false;
  ui.editing.blockId = null;
  vi.mocked(data.getDataVersionQuiet).mockResolvedValue(1);
});

afterEach(() => {
  stopDataWatch();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("round98：data-changed 推送", () => {
  it("startDataWatch 会订阅；api 来源静默重拉（任务 + 本周 + 序列），不弹 legacy 提示", async () => {
    startDataWatch();
    expect(events.onDataChanged).toHaveBeenCalledTimes(1);
    expect(bus.handler, "没注册监听 = 真机永远收不到推送").not.toBeNull();

    await bus.handler!(payload("api"));
    expect(tasks.loadTasks).toHaveBeenCalledTimes(1);
    expect(blocks.reloadWeek).toHaveBeenCalledTimes(1);
    expect(sequences.reloadSequences).toHaveBeenCalledTimes(1);
    expect(ui.toast).not.toHaveBeenCalled();
  });

  it("legacy 来源沿用 round94 的提示", async () => {
    startDataWatch();
    await bus.handler!(payload("legacy"));
    expect(reloads()).toBe(3);
    expect(ui.toast).toHaveBeenCalledWith("ui.app.10");
  });

  it("正在拖动时顺延：先不重拉，等不忙了由下一次 tick 补上", async () => {
    dragStore.drag.blockId = "b1";
    await applyDataChanged(payload("api"));
    expect(reloads()).toBe(0);

    dragStore.drag.blockId = null;
    await pollDataVersion();
    expect(reloads(), "顺延的那次要在不忙时补做").toBe(3);
    // 补做走的是推送路径（不读 data_version）
    expect(data.getDataVersionQuiet).not.toHaveBeenCalled();
  });

  it("busy 时连着来 api + legacy：合并来源，legacy 的提示不被吞", async () => {
    dragStore.drag.blockId = "b1";
    await applyDataChanged(payload("api"));
    await applyDataChanged(payload("legacy"));
    dragStore.drag.blockId = null;
    await pollDataVersion();
    expect(reloads()).toBe(3);
    expect(ui.toast).toHaveBeenCalledWith("ui.app.10");
  });

  it("stopDataWatch 退订（不让监听泄漏到下一轮 / 组件卸载后）", async () => {
    startDataWatch();
    // `onDataChanged` 是 async：签名回调要等它的 then 跑完才拿到退订函数
    await Promise.resolve();
    await Promise.resolve();
    stopDataWatch();
    expect(bus.unlisten).toHaveBeenCalledTimes(1);
  });
});
