<script lang="ts">
  /**
   * round98（外部协同 v1）→ round99（v2）→ round100（验收修正）：设置页的「外部协同」区。
   *
   * round100 的三块：
   * 1. 网关开关 + 状态（沿用）；
   * 2. **token 列表**：一 agent 一条 —— 新建（初始化面板：名称 + 写范围）/ 显示 / 复制 / **删除** / 行内改写范围；
   *    删除 = 真删行（不留「已吊销」），且网关在跑时不会当场补一条。
   * 3. **写范围在每条 token 上**：分类 chips（第一项是「未分类」，新建默认勾）+「允许新建分类」开关。
   *    没有全局写范围，也没有「新建 token 的默认范围」。
   *
   * 边界：
   * - token 默认遮罩；复制三级兜底（Clipboard API → execCommand → 明文显示让用户手选）。
   * - 删除走应用内危险确认（`confirmDanger`），旧 token 下一个请求就 401。
   * - 端口不在 UI 里改：固定 39123 优先，被占时后端落实际端口回来（这里只显示真实值）。
   */
  import { onMount } from "svelte";
  import { t } from "../i18n/i18n.svelte";
  import {
    createExternalApiToken,
    deleteExternalApiToken,
    externalApiStatus,
    externalApiTokens,
    rotateExternalApiToken,
    updateExternalApiTokenScope,
    type ApiTokenRow,
    type ExternalApiStatus,
  } from "../ipc/settings";
  import {
    adoptExternalApiToken,
    loadPrefs,
    prefs,
    saveExternalApiEnabled,
  } from "../stores/settings.svelte";
  import { tasks } from "../stores/tasks.svelte";
  import { toast } from "../stores/ui.svelte";
  import { confirmDanger } from "../utils/modal";
  import { copyText } from "../utils/clipboard";
  import { usedCategories } from "../utils/category";
  import { formatDateFull } from "../utils/datetime.svelte";

  let status = $state<ExternalApiStatus | null>(null);
  let statusError = $state<string | null>(null);
  let tokens = $state<ApiTokenRow[]>([]);
  let revealed = $state<Record<string, boolean>>({});
  let expanded = $state<Record<string, boolean>>({});
  let busy = $state(false);
  let savingId = $state<string | null>(null);

  /** 新建面板：名称 + 写范围一次填（你 2026-11-29 拍）。 */
  let newOpen = $state(false);
  let newLabel = $state("");
  let newCats = $state<string[]>([]);
  let newAllowNew = $state(false);
  /** 「未分类」是 chips 的一项，新建默认勾上。 */
  let newAllowUncat = $state(true);

  /** 你真用过的分类（含已归档任务、排除隐藏任务）—— 与 Backlog 的「分类管理」同一份口径。 */
  const categories = $derived(usedCategories(tasks));

  /** 一个分类都没勾（连「未分类」也没勾）= 只读：行首徽标 + 新建后的 Toast 都用这个口径。 */
  function isReadonly(tk: ApiTokenRow): boolean {
    return tk.writeCategories.length === 0 && !tk.allowUncategorized;
  }

  const tokenShown = (tk: ApiTokenRow): string =>
    revealed[tk.id] ? tk.token : "••••••••••••••••"; // privacy-scan:allow —— 这是遮罩符号，不是密钥

  // 日期格式只有一份实现（`utils/datetime.svelte.ts` 跟随用户的「日期格式」设置）
  const dateText = (ts: number): string => formatDateFull(ts);

  async function refresh(): Promise<void> {
    try {
      status = await externalApiStatus();
      statusError = null;
    } catch (err) {
      status = null;
      statusError = String(err);
    }
    try {
      tokens = await externalApiTokens();
    } catch {
      tokens = [];
    }
  }

  onMount(() => {
    void refresh();
  });

  async function toggle(on: boolean): Promise<void> {
    busy = true;
    const ok = await saveExternalApiEnabled(on);
    if (ok) {
      // 后端可能在开启时生成 token / 端口回落时改写端口 → 重读一次设置再刷新状态
      await loadPrefs();
      await refresh();
    }
    busy = false;
  }

  function openNew(): void {
    newOpen = true;
    newLabel = "";
    newCats = [];
    newAllowNew = false;
    newAllowUncat = true;
  }

  /** 名称框回车 = 创建；IME 选词时的 Enter 不算（`isComposing`，旧浏览器再来一个 229 兜底）。 */
  function onNewLabelKeydown(e: KeyboardEvent): void {
    if (e.key !== "Enter" || e.isComposing || e.keyCode === 229) return;
    e.preventDefault();
    if (!newOpen || busy) return;
    void create();
  }

  function closeNew(): void {
    newOpen = false;
  }

  function toggleNewCat(name: string, on: boolean): void {
    newCats = on ? [...newCats, name] : newCats.filter((c) => c !== name);
  }

  async function create(): Promise<void> {
    busy = true;
    try {
      const row = await createExternalApiToken(
        newLabel.trim(),
        newCats,
        newAllowNew,
        newAllowUncat,
      );
      newOpen = false;
      await refresh();
      await loadPrefs();
      adoptedToken = row.token;
      // 新建出来就是只读（四框全空）时不假装「配好了」—— 直接说清为什么
      toast(t(isReadonly(row) ? "ui.external_api.42" : "ui.external_api.23"));
    } catch {
      // `call()` 已经弹过 Toast；这里只收尾
    }
    busy = false;
  }

  /** 新建后把明文摆出来（用户马上要复制到 agent 里） */
  let adoptedToken = $state<string | null>(null);

  async function removeToken(tk: ApiTokenRow): Promise<void> {
    const ok = await confirmDanger({
      title: t("ui.external_api.26"),
      body: t("ui.external_api.27", { label: tk.label }),
      ok: t("ui.external_api.26"),
      cancel: t("ui.external_api.17"),
    });
    if (!ok) return;
    busy = true;
    try {
      await deleteExternalApiToken(tk.id);
      await refresh();
      toast(t("ui.external_api.28"));
    } catch {
      // `call()` 已经弹过 Toast；这里只收尾
    }
    busy = false;
  }

  async function rotateAll(): Promise<void> {
    const ok = await confirmDanger({
      title: t("ui.external_api.13"),
      body: t("ui.external_api.14"),
      ok: t("ui.external_api.13"),
      cancel: t("ui.external_api.17"),
    });
    if (!ok) return;
    busy = true;
    try {
      const token = await rotateExternalApiToken();
      adoptExternalApiToken(token);
      adoptedToken = token;
      await refresh();
      toast(t("ui.external_api.15"));
    } catch {
      // `call()` 已经弹过 Toast；这里只收尾
    }
    busy = false;
  }

  async function copy(tk: ApiTokenRow): Promise<void> {
    const ok = await copyText(tk.token);
    if (ok) {
      toast(t("ui.external_api.11"));
    } else {
      // 最后一级兜底：把明文摆出来，用户自己选中
      revealed = { ...revealed, [tk.id]: true };
      toast(t("ui.external_api.12"));
    }
  }

  /** 改一条 token 的范围（其余 token 不动；失败保留旧值）。 */
  async function saveScope(
    tk: ApiTokenRow,
    next: { cats?: string[]; allowNew?: boolean; allowUncat?: boolean },
  ): Promise<void> {
    const cats = next.cats ?? tk.writeCategories;
    const allowNew = next.allowNew ?? tk.allowNewCategory;
    const allowUncat = next.allowUncat ?? tk.allowUncategorized;
    savingId = tk.id;
    try {
      const row = await updateExternalApiTokenScope(tk.id, cats, allowNew, allowUncat);
      tokens = tokens.map((x) => (x.id === row.id ? row : x));
    } catch {
      // `call()` 已经弹过 Toast；界面保留旧值
    } finally {
      savingId = null;
    }
  }

  function toggleCat(tk: ApiTokenRow, name: string, on: boolean): void {
    const cats = on
      ? [...tk.writeCategories, name]
      : tk.writeCategories.filter((c) => c !== name);
    void saveScope(tk, { cats });
  }

  /** 收起状态也要看得出谁能写什么。 */
  function scopeSummary(tk: ApiTokenRow): string {
    const names = [
      ...(tk.allowUncategorized ? [t("ui.external_api.33")] : []),
      ...tk.writeCategories,
    ];
    return names.length > 0
      ? t("ui.external_api.39", { names: names.join(" · ") })
      : t("ui.external_api.38");
  }

  function stateName(): string {
    if (!prefs.externalApiEnabled) return "off";
    if (status?.running) return "running";
    if (status?.error || statusError) return "error";
    return "pending";
  }

  function statusText(): string {
    if (!prefs.externalApiEnabled) return t("ui.external_api.04");
    if (status?.running) return t("ui.external_api.05", { port: status.port });
    const err = status?.error ?? statusError;
    if (err) return t("ui.external_api.06", { e: err });
    return t("ui.external_api.04");
  }
</script>

<div class="api-box">
  <label class="api-row api-switch">
    <input
      class="api-enabled"
      type="checkbox"
      checked={prefs.externalApiEnabled}
      disabled={busy}
      onchange={(e) => void toggle(e.currentTarget.checked)}
    />
    <span>{t("ui.external_api.02")}</span>
  </label>

  <p class="api-hint api-status" data-api-state={stateName()}>{statusText()}</p>

  <!-- token 列表（D7=A）：一 agent 一条 -->
  <section class="api-section api-tokens" data-token-count={tokens.length}>
    <span class="api-label">{t("ui.external_api.18")}</span>

    {#if tokens.length === 0}
      <p class="api-hint api-tokens-empty">{t("ui.external_api.22")}</p>
    {/if}

    {#each tokens as tk (tk.id)}
      <div
        class="api-token-row"
        data-token-id={tk.id}
        data-readonly={isReadonly(tk) ? "1" : "0"}
      >
        {#if isReadonly(tk)}
          <span class="api-readonly-badge" data-readonly="1"
            >{t("ui.external_api.41")}</span
          >
        {/if}
        <span class="api-token-name">{tk.label}</span>
        <code
          class="api-token"
          data-revealed={revealed[tk.id] ? "1" : "0"}
          data-empty={tk.token ? "0" : "1"}>{tokenShown(tk)}</code
        >
        <span class="api-token-meta">
          {dateText(tk.createdAt)} ·
          {tk.lastUsedAt ? t("ui.external_api.31", { date: dateText(tk.lastUsedAt) }) : t("ui.external_api.32")}
        </span>
        <!-- 动作放第二行（round100.1 EX-12）：token 太长时不再把四个按钮挤成酱油 -->
        <div class="api-token-actions">
          <button
            type="button"
            class="api-btn api-reveal"
            onclick={() => (revealed = { ...revealed, [tk.id]: !revealed[tk.id] })}
            >{revealed[tk.id] ? t("ui.external_api.09") : t("ui.external_api.08")}</button
          >
          <button
            type="button"
            class="api-btn api-copy"
            onclick={() => void copy(tk)}>{t("ui.external_api.10")}</button
          >
          <button
            type="button"
            class="api-btn api-delete"
            disabled={busy}
            onclick={() => void removeToken(tk)}>{t("ui.external_api.26")}</button
          >
          <button
            type="button"
            class="api-btn api-scope-toggle"
            data-open={expanded[tk.id] ? "1" : "0"}
            onclick={() => (expanded = { ...expanded, [tk.id]: !expanded[tk.id] })}
            >{t("ui.external_api.20")} {expanded[tk.id] ? "▾" : "▸"}</button
          >
        </div>

        <p
          class="api-hint api-scope-summary"
          data-scope-readonly={tk.allowUncategorized || tk.writeCategories.length > 0 ? "0" : "1"}
          data-scope-cats={tk.writeCategories.join(",")}
          data-scope-uncat={tk.allowUncategorized ? "1" : "0"}
          data-scope-new={tk.allowNewCategory ? "1" : "0"}>{scopeSummary(tk)}</p
        >

        {#if expanded[tk.id]}
          <div class="api-scope-panel" data-scope-for={tk.id}>
            <div class="api-chips">
              <label class="api-chip" data-category="__uncategorized__">
                <input
                  class="api-scope-chip"
                  type="checkbox"
                  checked={tk.allowUncategorized}
                  disabled={savingId === tk.id}
                  onchange={(e) =>
                    void saveScope(tk, { allowUncat: e.currentTarget.checked })}
                />
                <span>{t("ui.external_api.33")}</span>
              </label>
              {#each categories as c (c.name)}
                <label class="api-chip" data-category={c.name}>
                  <input
                    class="api-scope-chip"
                    type="checkbox"
                    checked={tk.writeCategories.includes(c.name)}
                    disabled={savingId === tk.id}
                    onchange={(e) => toggleCat(tk, c.name, e.currentTarget.checked)}
                  />
                  <span>{c.name}</span>
                </label>
              {/each}
            </div>
            {#if categories.length === 0}
              <p class="api-hint">{t("ui.external_api.30")}</p>
            {/if}
            <label class="api-row api-switch">
              <input
                class="api-allow-new"
                type="checkbox"
                checked={tk.allowNewCategory}
                disabled={savingId === tk.id}
                onchange={(e) =>
                  void saveScope(tk, { allowNew: e.currentTarget.checked })}
              />
              <span>{t("ui.external_api.21")}</span>
            </label>
            <p class="api-hint api-scope-hint" data-scope-count={tk.writeCategories.length}>
              {#if tk.writeCategories.length === 0 && !tk.allowUncategorized}
                {t("ui.external_api.34")}
              {:else if tk.writeCategories.length === 0}
                {t("ui.external_api.33")}
              {:else}
                {t("ui.external_api.35", { n: tk.writeCategories.length })}
              {/if}
            </p>
          </div>
        {/if}
      </div>
    {/each}

    <div class="api-row api-token-add-row">
      <button
        type="button"
        class="api-btn api-create-token"
        disabled={busy}
        onclick={openNew}>{t("ui.external_api.19")}</button
      >
      {#if tokens.length > 0}
        <button
          type="button"
          class="api-btn api-rotate"
          disabled={busy}
          onclick={() => void rotateAll()}>{t("ui.external_api.29")}</button
        >
      {/if}
    </div>

    {#if newOpen}
      <div class="api-new-panel" data-new-panel="1">
        <input
          class="api-token-label api-new-label"
          type="text"
          maxlength="40"
          placeholder={t("ui.external_api.24")}
          value={newLabel}
          oninput={(e) => (newLabel = e.currentTarget.value)}
          onkeydown={onNewLabelKeydown}
        />
        <div class="api-chips">
          <label class="api-chip" data-category="__uncategorized__">
            <input
              class="api-new-chip"
              type="checkbox"
              checked={newAllowUncat}
              onchange={(e) => (newAllowUncat = e.currentTarget.checked)}
            />
            <span>{t("ui.external_api.33")}</span>
          </label>
          {#each categories as c (c.name)}
            <label class="api-chip" data-category={c.name}>
              <input
                class="api-new-chip"
                type="checkbox"
                checked={newCats.includes(c.name)}
                onchange={(e) => toggleNewCat(c.name, e.currentTarget.checked)}
              />
              <span>{c.name}</span>
            </label>
          {/each}
        </div>
        {#if categories.length === 0}
          <p class="api-hint">{t("ui.external_api.30")}</p>
        {/if}
        <label class="api-row api-switch">
          <input
            class="api-allow-new"
            type="checkbox"
            checked={newAllowNew}
            onchange={(e) => (newAllowNew = e.currentTarget.checked)}
          />
          <span>{t("ui.external_api.21")}</span>
        </label>
        <p class="api-hint">
          {#if !newAllowUncat && newCats.length === 0}
            {t("ui.external_api.34")}
          {:else}
            {t("ui.external_api.35", { n: newCats.length })}
          {/if}
        </p>
        <div class="api-row">
          <button
            type="button"
            class="api-btn api-new-submit"
            disabled={busy}
            onclick={() => void create()}>{t("ui.external_api.40")}</button
          >
          <button type="button" class="api-btn api-new-cancel" onclick={closeNew}
            >{t("ui.external_api.17")}</button
          >
        </div>
      </div>
    {/if}
  </section>

  <p class="api-hint">
    {#if adoptedToken || tokens.length > 0}
      {t("ui.external_api.16")}
    {:else}
      {t("ui.external_api.03")}
    {/if}
  </p>
</div>

<style>
  .api-box {
    display: flex;
    flex-direction: column;
    gap: var(--space-2);
  }
  .api-row {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    flex-wrap: wrap;
  }
  .api-section {
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
    border-top: 1px solid var(--grid-line);
    padding-top: var(--space-2);
  }
  .api-label {
    color: var(--text-primary);
    font-size: var(--text-meta);
  }
  .api-hint {
    margin: 0;
    color: var(--text-secondary);
    font-size: var(--text-meta);
  }
  .api-token-row {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    flex-wrap: wrap;
    padding: var(--space-1) 0;
  }
  .api-token-row + .api-token-row {
    border-top: 1px dashed var(--grid-line);
  }
  .api-token-name {
    font-size: var(--text-meta);
    color: var(--text-primary);
    max-width: 10ch;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .api-token {
    font-family: ui-monospace, Consolas, monospace;
    font-size: var(--text-meta);
    letter-spacing: var(--label-tracking);
    padding: var(--space-1) var(--space-2);
    border: 1px solid var(--grid-line);
    border-radius: var(--radius);
    color: var(--text-primary);
    word-break: break-all;
  }
  .api-token-meta {
    color: var(--text-secondary);
    font-size: var(--text-meta);
  }
  /* 动作第二行：四个按钮自己占一整行，token 再长也不会把它们挤变形 */
  .api-token-actions {
    display: flex;
    align-items: center;
    gap: var(--space-1);
    flex-wrap: wrap;
    flex-basis: 100%;
  }
  .api-readonly-badge {
    padding: 0 var(--space-1);
    border: 1px solid var(--grid-line);
    border-radius: var(--radius);
    color: var(--text-secondary);
    font-size: var(--text-meta);
  }
  .api-token-label {
    font: inherit;
    font-size: var(--text-meta);
    padding: var(--space-1) var(--space-2);
    border: 1px solid var(--grid-line);
    border-radius: var(--radius);
    background: none;
    color: var(--text-primary);
    width: 12ch;
  }
  .api-new-label {
    width: 100%;
    box-sizing: border-box;
  }
  .api-new-panel {
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
    border: 1px dashed var(--grid-line);
    border-radius: var(--radius);
    padding: var(--space-2);
  }
  .api-scope-panel {
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
    flex-basis: 100%;
    border-left: 1px solid var(--grid-line);
    padding-left: var(--space-2);
  }
  .api-scope-summary {
    flex-basis: 100%;
  }
  .api-chips {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-1);
  }
  .api-chip {
    display: inline-flex;
    align-items: center;
    gap: var(--space-1);
    padding: var(--space-1) var(--space-2);
    border: 1px solid var(--grid-line);
    border-radius: var(--radius);
    font-size: var(--text-meta);
    color: var(--text-primary);
    cursor: pointer;
  }
  .api-btn {
    padding: var(--space-1) var(--space-2);
    font: inherit;
    font-size: var(--text-meta);
    border: 1px solid var(--text-secondary);
    border-radius: var(--radius);
    background: none;
    color: var(--text-primary);
    cursor: pointer;
  }
  .api-btn:disabled {
    opacity: 0.5;
    cursor: default;
  }
</style>
