import { For, Show, createEffect, createMemo, createSignal, on, onCleanup, onMount } from "solid-js";
import { Icon } from "../components/icons";
import { SettingRow, SwitchSetting } from "../components/setting-row";
import { getLocale, t } from "../i18n";
import { api, type StorageOptimization, type StorageUsage } from "../lib/api";

const categories = [
  ["browser", "#478bea"],
  ["isolated", "#9474de"],
  ["cache", "#e9a33e"],
  ["extensions", "#36b99a"],
  ["history", "#e56f8a"],
  ["thumbnails", "#68bade"],
  ["session", "#ba8c62"],
  ["executable", "#859552"],
  ["other", "#91969e"],
] as const;

type Action = "refresh" | "optimize" | "history" | "profiles";
type Deletion = Extract<Action, "history" | "profiles">;
type Result = { action: "profiles"; count: number } | { action: "history" }
  | ({ action: "optimize" } & Pick<StorageOptimization, "freed" | "partial">);

function size(bytes: number): string {
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let unit = 0;
  while (bytes >= 1024 && unit < units.length - 1) {
    bytes /= 1024;
    unit++;
  }
  return `${bytes.toLocaleString(getLocale(), { maximumFractionDigits: unit ? 2 : 0 })} ${units[unit]}`;
}

export function StoragePanel(props: { active: boolean; keepThumbnails: boolean }) {
  const [usage, setUsage] = createSignal<StorageUsage>();
  const [busy, setBusy] = createSignal<Action>();
  const [error, setError] = createSignal(false);
  const [result, setResult] = createSignal<Result>();
  const [deletion, setDeletion] = createSignal<Deletion>("profiles");
  let dialog!: HTMLDialogElement;
  const items = createMemo(() => categories.map(([key, color]) => ({
    key, color, bytes: usage()?.[key] ?? 0,
  })).sort((a, b) => b.bytes - a.bytes));
  const total = createMemo(() => items().reduce((sum, item) => sum + item.bytes, 0));

  const feedback = () => {
    if (busy() === "refresh") return t("storage.measuring");
    if (busy()) return t("storage.working");
    const last = result();
    if (!last) return "";
    if (last.action === "profiles") return last.count === 1
      ? t("storage.removedOne") : t("storage.removed", { count: last.count });
    if (last.action === "history") return t("history.cleared");
    if (last.freed === null) return t("storage.unknownSavings");
    const text = last.freed ? t("storage.freed", { size: size(last.freed) }) : t("storage.noSavings");
    return last.partial ? `${text} ${t("storage.partial")}` : text;
  };

  const run = async (action: Action) => {
    if (busy()) return;
    setBusy(action);
    setError(false);
    setResult(undefined);
    try {
      if (action === "optimize") {
        const updated = await api.storageOptimize();
        setUsage(updated.usage);
        setResult({ action, freed: updated.freed, partial: updated.partial });
        return;
      }
      if (action === "history") {
        await api.historyClear("all");
        setResult({ action });
      } else if (action === "profiles") {
        const count = await api.tabsClearIsolatedData();
        setResult({ action, count });
      }
      setUsage(await api.storageUsage());
    } catch (reason) {
      console.error(reason);
      setError(true);
      if (action !== "refresh") setUsage(await api.storageUsage().catch(() => undefined));
    } finally {
      setBusy(undefined);
    }
  };

  const ask = (action: Deletion) => {
    setDeletion(action);
    dialog.showModal();
    dialog.querySelector("button")?.focus();
  };
  const closedSize = () => {
    const data = usage();
    return data ? size(data.closedProfiles) : "—";
  };
  const confirmation = () => deletion() === "history" ? t("storage.clearHistory") : t("tabs.clearIsolatedAction");

  createEffect(on(() => props.active, (active) => {
    if (active) void run("refresh");
    else dialog?.close();
  }));
  onMount(() => {
    const page = dialog.closest(".page-container");
    const refresh = () => {
      if (props.active && !page?.hasAttribute("hidden")) void run("refresh");
      else dialog.close();
    };
    const observer = new MutationObserver(refresh);
    if (page) observer.observe(page, { attributes: true, attributeFilter: ["hidden"] });
    document.addEventListener("storage:changed", refresh);
    onCleanup(() => {
      observer.disconnect();
      document.removeEventListener("storage:changed", refresh);
    });
  });

  return (
    <>
      <div class="storage-overview" aria-busy={!!busy()}>
        <div class="storage-header">
          <div>
            <h2 class="yt-section__title">{t("storage.used")}</h2>
            <strong class="storage-total">{usage() ? size(total()) : "—"}</strong>
          </div>
          <button class="yt-icon-button" type="button" aria-label={t("storage.refresh")}
            title={t("storage.refresh")} disabled={!!busy()} onClick={() => void run("refresh")}>
            <Icon name="reload" size={18} />
          </button>
        </div>
        <div class="storage-bar" aria-hidden="true">
          <For each={items()}>{(item) =>
            <span style={{ width: `${100 * item.bytes / (total() || 1)}%`, background: item.color }} />
          }</For>
        </div>
        <dl class="storage-list">
          <For each={items()}>{(item) =>
            <div>
              <dt><span style={{ background: item.color }} />{t(`storage.${item.key}`)}</dt>
              <dd>{usage() ? size(item.bytes) : "—"}</dd>
            </div>
          }</For>
        </dl>
        <Show when={usage()?.incomplete}>
          <p class="yt-section__hint">{t("storage.incomplete")}</p>
        </Show>
        <div class="storage-optimize">
          <button type="button" class="yt-button yt-button--filled" disabled={!!busy() || !usage()}
            onClick={() => void run("optimize")}>
            {busy() === "optimize" ? t("storage.optimizing") : t("storage.optimize")}
          </button>
          <p class="yt-setting__hint">{t("storage.optimizeHint")}</p>
        </div>
        <div class="storage-feedback" role="status" aria-live="polite">
          {feedback()}
          <Show when={error()}><span role="alert">{t("storage.error")}</span></Show>
        </div>
      </div>

      <h2 class="yt-section__title">{t("storage.manage")}</h2>
      <SwitchSetting name="historyThumbnails" checked={props.keepThumbnails}
        label={t("settings.historyThumbnails")} hint={t("storage.thumbnailsHint")} />
      <SettingRow label={t("settings.historyTitle")} hint={t("storage.historyHint")} control={
        <button type="button" class="yt-button yt-button--tonal" disabled={!!busy() || !usage()?.history}
          onClick={() => ask("history")}>{t("storage.clearHistory")}</button>
      } />
      <SettingRow label={t("tabs.clearIsolatedTitle")}
        hint={t("storage.profilesHint", { size: closedSize() })}
        control={
          <button type="button" class="yt-button yt-button--tonal" disabled={!!busy() || !usage()?.closedProfiles}
            onClick={() => ask("profiles")}>{t("tabs.clearIsolatedAction")}</button>
        } />
      <SettingRow label={t("settings.browserDataTitle")} hint={t("settings.browserDataHint")} control={
        <button type="button" class="yt-button yt-button--tonal" disabled={!!busy()}
          onClick={() => document.dispatchEvent(new CustomEvent("app:browser-import"))}>
          {t("settings.importBrowserData")}
        </button>
      } />
      <dialog ref={dialog} class="yt-confirm-dialog" aria-labelledby="storage-confirm-message"
        onContextMenu={(event) => { event.preventDefault(); event.stopPropagation(); }}>
        <div class="yt-confirm-dialog__body">
          <p class="yt-confirm-dialog__message" id="storage-confirm-message">
            {deletion() === "history" ? t("storage.confirmHistory") : t("storage.confirmProfiles")}
          </p>
          <div class="yt-confirm-dialog__actions">
            <button type="button" class="yt-button yt-button--text" onClick={() => dialog.close()}>{t("common.cancel")}</button>
            <button type="button" class="yt-button yt-button--danger" onClick={() => {
              dialog.close();
              void run(deletion());
            }}>{confirmation()}</button>
          </div>
        </div>
      </dialog>
    </>
  );
}
