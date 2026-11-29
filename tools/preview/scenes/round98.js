// round98（外部协同 v1）· **设置页「外部协同」** 的实机截图场景（真前端 + 假数据）。
//
// 用法（仓库根跑；先 `npm run build`）：
//   node tools/preview/preview.mjs --width 1500 --shots docs/visual/round98 --shots-file scenes/round98.js
//
// 只走产品真入口：⚙ 打开设置 → 点开关 / 显示 token；不碰任何真实数据（fixture 假后端）。
document.documentElement.dataset.checks = "shots";

const flush = () => new Promise((r) => queueMicrotask(() => queueMicrotask(r)));
const settle = async (rounds = 30) => {
  for (let i = 0; i < rounds; i++) await flush();
};
const click = (sel) => {
  const n = document.querySelector(sel);
  if (!n) return false;
  n.dispatchEvent(new MouseEvent("click", { bubbles: true }));
  return true;
};

async function closeAll() {
  for (let i = 0; i < 4; i++) {
    document.body.dispatchEvent(
      new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }),
    );
    await settle(15);
  }
  document.querySelector(".confirm-panel .confirm-cancel")?.dispatchEvent(new MouseEvent("click", { bubbles: true }));
  document.querySelector(".sanity-pop .close")?.dispatchEvent(new MouseEvent("click", { bubbles: true }));
  await settle(20);
}

async function openApiGroup() {
  await closeAll();
  click(".sanity-gear");
  await settle(40);
  document.querySelector(".sanity-pop .nav-btn[data-group='api']")?.dispatchEvent(new MouseEvent("click", { bubbles: true }));
  await settle(30);
}

window.__SHOTS = [
  {
    name: "01-默认关闭",
    run: async () => {
      // 假库回到默认（同一页面里前面的命令可能开过）
      window.__SANITY_STATE.externalApiEnabled = false;
      window.__SANITY_STATE.externalApiToken = "";
      await openApiGroup();
      window.__DIAG.push(
        "r98shots 01 组=" +
          !!document.querySelector("#settings-group-api") +
          " 状态=" +
          document.querySelector("#settings-group-api .api-status")?.getAttribute("data-api-state"),
      );
    },
  },
  {
    name: "02-开启并显示token",
    run: async () => {
      await openApiGroup();
      click("#settings-group-api .api-enabled");
      await settle(80);
      click("#settings-group-api .api-reveal");
      await settle(20);
      window.__DIAG.push(
        "r98shots 02 状态=" +
          document.querySelector("#settings-group-api .api-status")?.getAttribute("data-api-state") +
          " 明文=" +
          (document.querySelector("#settings-group-api .api-token")?.getAttribute("data-revealed") ?? "-"),
      );
    },
  },
  {
    name: "03-轮换确认",
    run: async () => {
      await openApiGroup();
      if (document.querySelector("#settings-group-api .api-token")?.getAttribute("data-empty") === "1") {
        click("#settings-group-api .api-enabled");
        await settle(80);
      }
      click("#settings-group-api .api-rotate");
      await settle(60);
      window.__DIAG.push(
        "r98shots 03 确认框=" + !!document.querySelector(".confirm-panel"),
      );
    },
  },
];
