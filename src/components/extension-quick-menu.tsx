import { createEffect, createSignal, For, Show, untrack } from "solid-js";
import { createStore, reconcile } from "solid-js/store";

import { t } from "../i18n";
import { api, type ExtensionSummary } from "../lib/api";
import { FloatingMenu } from "./floating-menu";
import { Icon } from "./icons";
import "./extension-quick-menu.css";

interface ExtensionQuickMenuProps {
  open: () => boolean;
  anchor: () => HTMLButtonElement | undefined;
  onClose: () => void;
  onManage: () => void;
}

export function ExtensionQuickMenu(props: ExtensionQuickMenuProps) {
  const [items, setItems] = createStore<ExtensionSummary[]>([]);
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal("");
  const run = async (action: () => Promise<void>): Promise<void> => {
    if (busy()) return;
    setBusy(true); setError("");
    try { await action(); } catch (cause) { setError(String(cause)); } finally { setBusy(false); }
  };
  createEffect(() => {
    if (props.open()) untrack(() => void run(async () => setItems(reconcile(await api.extensionsList(), { key: "id" }))));
  });
  return <FloatingMenu id="extension-quick-menu" open={props.open} anchor={props.anchor} align="end" width={300} ariaLabel={t("extensions.quickActions")} onClose={props.onClose}>
    <div class="yt-menu__body" role="group">
      <button type="button" role="menuitem" class="yt-menu__item" onClick={props.onManage}><Icon name="extensions" size={18} /><span>{t("extensions.manage")}</span></button>
      <button type="button" role="menuitem" class="yt-menu__item" disabled={busy()} onClick={() => void run(async () => setItems(reconcile(await api.extensionsRefresh(), { key: "id" })))}><Icon name="reload" size={18} /><span>{t("extensions.refresh")}</span></button>
      <div class="yt-menu__divider" role="separator" />
      <For each={items}>{(extension) => <div class="extension-quick-menu__row" role="group" aria-label={extension.name}>
        <button type="button" role="menuitemcheckbox" class="yt-menu__item" aria-checked={extension.enabled} disabled={busy()} title={extension.name} onClick={() => void run(async () => setItems(reconcile(await api.extensionsSetEnabled(extension.id, !extension.enabled), { key: "id" })))}>
          <span class="extension-quick-menu__name">{extension.name}</span><Show when={extension.enabled}><Icon name="check" size={16} /></Show>
        </button>
        <Show when={extension.hasOptionsPage}><button type="button" role="menuitem" class="yt-menu__item extension-quick-menu__options" title={t("extensions.configure", { name: extension.name })} aria-label={t("extensions.configure", { name: extension.name })} disabled={busy() || !extension.enabled} onClick={() => void run(async () => { await api.extensionsOpenOptions(extension.id); props.onClose(); })}><Icon name="settings" size={16} /></button></Show>
      </div>}</For>
      <Show when={busy()}><p role="status" class="extension-quick-menu__status">{t("extensions.loading")}</p></Show>
      <Show when={error()}><p role="alert" class="extension-quick-menu__status">{t("common.error", { error: error() })}</p></Show>
    </div>
  </FloatingMenu>;
}
