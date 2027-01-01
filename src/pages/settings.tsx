import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { For, Show, createSignal, onCleanup, onMount, type JSX } from "solid-js";
import { render } from "solid-js/web";

import { getLocale, LANGUAGES, normalizeLanguage, setLanguage, t, type TranslationKey } from "../i18n";
import { api, type AppSettings, type ThemeMode, type ThemeSummary, type TitlebarStyle, type UpdateCheckResult } from "../lib/api";
import { animatePage, isMotionEnabled, waitForMotion } from "../lib/motion";
import { Icon } from "../components/icons";
import { Select, type SelectOption } from "../components/select";
import { SettingRow, SwitchSetting } from "../components/setting-row";

const THEME_NAME_KEYS: Record<string, TranslationKey> = {
  fluent: "themes.fluent.name",
  "high-contrast": "themes.highContrast.name",
};

const SETTINGS_TABS = ["appearance", "tabs", "pip", "history", "updates", "app"] as const;
type SettingsTab = (typeof SETTINGS_TABS)[number];

let requestedTab: SettingsTab | null = null;

export function setRequestedSettingsTab(tab: string): void {
  requestedTab = SETTINGS_TABS.includes(tab as SettingsTab) ? (tab as SettingsTab) : null;
  document.dispatchEvent(new CustomEvent("settings:tab", { detail: tab }));
}

interface SettingsPageProps {
  initial: AppSettings;
  themes: ThemeSummary[];
  version: string;
  initialTab: SettingsTab;
}

function SettingsPage(props: SettingsPageProps) {
  const [current, setCurrent] = createSignal(props.initial);
  const [activeTab, setActiveTab] = createSignal(props.initialTab);
  const [radius, setRadius] = createSignal(props.initial.theme.radius);
  const [horizontalTabs, setHorizontalTabs] = createSignal(window.matchMedia("(max-width: 900px)").matches);
  const [clearingIsolated, setClearingIsolated] = createSignal(false);
  const [checkingUpdates, setCheckingUpdates] = createSignal(false);
  const [updateResult, setUpdateResult] = createSignal<UpdateCheckResult | null>(null);
  const [updateError, setUpdateError] = createSignal("");
  let form!: HTMLFormElement;
  let timer: number | undefined;
  let finishPanelTransition: (() => void) | undefined;
  let saving = false;
  let pending = false;
  let editVersion = 0;

  const themeOptions = (): readonly SelectOption[] => props.themes.map((theme) => ({
    value: theme.id,
    label: THEME_NAME_KEYS[theme.id] ? t(THEME_NAME_KEYS[theme.id]) : theme.name,
  }));
  const languageOptions = (): readonly SelectOption[] => LANGUAGES.map(({ id, label }) => ({
    value: id,
    label,
  }));
  const field = (name: string): HTMLInputElement =>
    form.elements.namedItem(name) as HTMLInputElement;
  const value = (name: string): string => field(name).value;
  const checked = (name: string): boolean => field(name).checked;

  const collect = (): AppSettings => {
    const base = current();
    return {
      ...base,
      theme: {
        ...base.theme,
        themeId: value("themeId"),
        mode: value("mode") as ThemeMode,
        backdrop: value("backdrop") as AppSettings["theme"]["backdrop"],
        radius: Math.min(24, Math.max(2, Number(value("radius")) || 8)),
        motion: checked("motion"),
        hideScrollbars: checked("hideScrollbars"),
      },
      history: {
        ...base.history,
        enabled: checked("historyEnabled"),
        minimumWatchSecs: Math.min(600, Math.max(0, Number(value("historyMinWatch")) || 0)),
        keepThumbnails: checked("historyThumbnails"),
      },
      pip: {
        ...base.pip,
        enabled: checked("pipEnabled"),
        mode: value("pipMode") as AppSettings["pip"]["mode"],
      },
      general: {
        ...base.general,
        language: normalizeLanguage(value("language")),
        hardwareAcceleration: checked("hardwareAcceleration"),
        titlebarStyle: value("titlebarStyle") as TitlebarStyle,
        integrateMasthead: checked("integrateMasthead"),
        openLastPage: checked("openLastPage"),
        minimizeToTray: checked("minimizeToTray"),
        pipOnMinimize: checked("pipOnMinimize"),
        pipOnBlur: checked("pipOnBlur"),
      },
      tabs: {
        ...base.tabs,
        enabled: checked("tabsEnabled"),
        layout: (value("tabLayout") || base.tabs.layout) as AppSettings["tabs"]["layout"],
        autoSleepMinutes: Math.max(0, Number(value("tabAutoSleep")) || 0),
        defaultIsolated: checked("tabDefaultIsolated"),
        independentHistory: checked("tabIndependentHistory"),
      },
      updates: {
        ...base.updates,
        autoCheck: checked("updatesAutoCheck"),
        includePrerelease: checked("updatesIncludePrerelease"),
      },
    };
  };

  const queueSave = (delay: number): void => {
    editVersion += 1;
    if (timer !== undefined) window.clearTimeout(timer);
    timer = window.setTimeout(() => {
      timer = undefined;
      void save();
    }, delay);
  };

  const save = async (): Promise<void> => {
    if (saving) {
      pending = true;
      return;
    }

    const collected = collect();
    // `input` and `change` can both fire for the same edit; skip a save that
    // would not change anything so the theme is not re-applied twice.
    if (JSON.stringify(collected) === JSON.stringify(current())) return;

    const savedVersion = editVersion;
    saving = true;
    try {
      // Merge only the sections owned by this page onto the latest persisted
      // settings so edits from other pages (e.g. RPC, Extensions) are never rolled back.
      const latest = await api.settingsGet().catch(() => current());
      const next: AppSettings = {
        ...latest,
        theme: collected.theme,
        history: collected.history,
        pip: collected.pip,
        general: collected.general,
        tabs: collected.tabs,
        updates: collected.updates,
      };
      const saved = await api.settingsUpdate(next);
      if (editVersion === savedVersion) {
        setCurrent(saved);
        setRadius(saved.theme.radius);
        setLanguage(saved.general.language);
      }
    } catch (error) {
      console.error(error);
    } finally {
      saving = false;
      if (pending) {
        pending = false;
        queueSave(0);
      }
    }
  };

  const activateTab = (tab: SettingsTab, focus = false): void => {
    if (activeTab() === tab) {
      if (focus) document.getElementById(`settings-tab-${tab}`)?.focus();
      return;
    }
    finishPanelTransition?.();
    const previous = document.getElementById(`settings-panel-${activeTab()}`);
    const panel = document.getElementById(`settings-panel-${tab}`);
    const animate = previous && panel && isMotionEnabled() && previous.getClientRects().length > 0;
    setActiveTab(tab);
    if (animate) {
      previous.hidden = false;
      previous.inert = true;
      const animations = [animatePage(previous, "out"), animatePage(panel, "in")];
      const finish = (): void => {
        if (finishPanelTransition !== finish) return;
        finishPanelTransition = undefined;
        previous.hidden = true;
        previous.inert = false;
        for (const animation of animations) animation.cancel();
      };
      finishPanelTransition = finish;
      void waitForMotion(animations).then(finish);
    }
    if (focus) document.getElementById(`settings-tab-${tab}`)?.focus();
  };

  const requestBrowserImport = (): void => {
    document.dispatchEvent(new CustomEvent("app:browser-import"));
  };

  const clearIsolatedData = async (): Promise<void> => {
    if (clearingIsolated()) return;
    setClearingIsolated(true);
    try {
      await api.tabsClearIsolatedData();
    } catch (error) {
      console.error(error);
    } finally {
      setClearingIsolated(false);
    }
  };

  const handleTabKeyDown: JSX.EventHandlerUnion<HTMLElement, KeyboardEvent> = (event) => {
    const tab = (event.target as HTMLElement).dataset.tab as SettingsTab | undefined;
    if (!tab) return;
    const index = SETTINGS_TABS.indexOf(tab);
    const next = event.key === (horizontalTabs() ? "ArrowRight" : "ArrowDown")
      ? (index + 1) % SETTINGS_TABS.length
      : event.key === (horizontalTabs() ? "ArrowLeft" : "ArrowUp")
        ? (index + SETTINGS_TABS.length - 1) % SETTINGS_TABS.length
        : event.key === "Home"
          ? 0
          : event.key === "End"
            ? SETTINGS_TABS.length - 1
            : -1;
    if (next < 0) return;
    event.preventDefault();
    activateTab(SETTINGS_TABS[next], true);
  };

  const delayFor = (target: EventTarget | null): number => {
    if (target instanceof HTMLInputElement) {
      if (target.type === "range" || target.type === "color") return 120;
      if (target.type === "text" || target.type === "number") return 500;
    }
    return 0;
  };

  let disposed = false;
  const checkUpdatesNow = async (): Promise<void> => {
    if (checkingUpdates()) return;
    setCheckingUpdates(true);
    setUpdateError("");
    try {
      const include = current().updates?.includePrerelease ?? true;
      const result = await api.updatesCheck(include);
      setUpdateResult(result);
    } catch (error) {
      setUpdateError(t("updates.checkFailed", { error: String(error) }));
    } finally {
      setCheckingUpdates(false);
    }
  };

  let unlistenUpdates: UnlistenFn | undefined;
  let unlistenSettings: UnlistenFn | undefined;

  const onRequestedTabEvent = (event: Event): void => {
    if (event instanceof CustomEvent && typeof event.detail === "string") {
      if (SETTINGS_TABS.includes(event.detail as SettingsTab)) {
        requestedTab = null;
        activateTab(event.detail as SettingsTab);
      }
    }
  };

  onCleanup(() => {
    disposed = true;
    unlistenSettings?.();
    unlistenUpdates?.();
    document.removeEventListener("settings:tab", onRequestedTabEvent);
    if (timer !== undefined) window.clearTimeout(timer);
    finishPanelTransition?.();
  });

  onMount(() => {
    const media = window.matchMedia("(max-width: 900px)");
    const updateOrientation = (): void => {
      setHorizontalTabs(media.matches);
    };
    media.addEventListener("change", updateOrientation);
    document.addEventListener("settings:tab", onRequestedTabEvent);
    void listen<AppSettings>("settings://changed", (event) => {
      if (saving || timer !== undefined) return;
      setCurrent(event.payload);
      setRadius(event.payload.theme.radius);
    })
      .then((stop) => {
        if (disposed) stop();
        else unlistenSettings = stop;
      })
      .catch(() => undefined);
    void api
      .updatesLastStatus()
      .then((cached) => {
        if (!disposed && cached) setUpdateResult(cached);
      })
      .catch(() => undefined);
    void listen<UpdateCheckResult>("updates://status", (event) => {
      if (event.payload) setUpdateResult(event.payload);
    })
      .then((stop) => {
        if (disposed) stop();
        else unlistenUpdates = stop;
      })
      .catch(() => undefined);
    onCleanup(() => media.removeEventListener("change", updateOrientation));
  });

  return (
    <section class="page page--settings">
      <header class="page__header">
        <div>
          <h1>{t("settings.title")}</h1>
          <p class="page__lead">{t("settings.lead")}</p>
        </div>
      </header>

      <div class="settings-layout">
        <aside class="settings-sidebar">
          <nav class="settings-nav" role="tablist" aria-orientation={horizontalTabs() ? "horizontal" : "vertical"} aria-label={t("settings.title")} onKeyDown={handleTabKeyDown}>
            <For each={SETTINGS_TABS}>
              {(tab) => {
                const key: TranslationKey = tab === "tabs"
                  ? "settings.tabsTitle"
                  : tab === "pip"
                    ? "settings.pipTitle"
                    : tab === "updates"
                      ? "settings.updatesTitle"
                      : tab === "app"
                        ? "settings.application"
                        : tab === "history"
                          ? "settings.historyTitle"
                          : "settings.appearance";
                return (
                  <button
                    type="button"
                    id={`settings-tab-${tab}`}
                    class="settings-nav__item"
                    classList={{ "is-active": activeTab() === tab }}
                    role="tab"
                    data-tab={tab}
                    aria-controls={`settings-panel-${tab}`}
                    aria-selected={activeTab() === tab}
                    tabIndex={activeTab() === tab ? 0 : -1}
                    onClick={() => activateTab(tab)}
                  >
                    {t(key)}
                  </button>
                );
              }}
            </For>
          </nav>
          <div class="settings-sidebar__meta">
            <span class="settings-sidebar__version" style={{ display: 'none' }}>YouTube Client {props.version}</span>
            <button type="button" class="settings-sidebar__repository" title={t("settings.githubRepository")} aria-label={t("settings.githubRepository")} onClick={() => void api.openRepository().catch((error) => console.error(error))}>
              <Icon name="github" size={16} />
              <span>YTClient {props.version}</span>
            </button>
          </div>
        </aside>

        <form
          class="settings"
          id="settings-form"
          novalidate
          ref={form}
          onInput={(event) => {
            const target = event.target;
            // Selects and checkboxes are handled by `change`; saving on `input` too
            // would apply the theme twice for a single choice.
            if (target instanceof HTMLInputElement) {
              if (target.type === "checkbox") return;
              if (target.name === "radius") setRadius(Number(target.value));
            }
            queueSave(delayFor(target));
          }}
          onChange={() => queueSave(0)}
          onSubmit={(event) => {
            event.preventDefault();
            queueSave(0);
          }}
        >
          <section id="settings-panel-appearance" class="yt-section" role="tabpanel" aria-labelledby="settings-tab-appearance" tabIndex={0} hidden={activeTab() !== "appearance"}>
            <p class="yt-section__hint">{t("settings.appearanceHint")}</p>
            <SettingRow label={t("settings.theme")} control={
              <Select name="themeId" label={() => t("settings.theme")} value={() => current().theme.themeId} options={themeOptions} onChange={() => queueSave(0)} />
            } />
            <SettingRow label={t("settings.mode")} control={
              <Select name="mode" label={() => t("settings.mode")} value={() => current().theme.mode} options={() => [
                { value: "system", label: t("settings.modeSystem") },
                { value: "light", label: t("settings.modeLight") },
                { value: "dark", label: t("settings.modeDark") },
              ]} onChange={() => queueSave(0)} />
            } />
            <SettingRow label={t("settings.language")} hint={t("settings.languageHint")} control={
              <Select name="language" label={() => t("settings.language")} value={() => normalizeLanguage(current().general.language)} options={languageOptions} onChange={() => queueSave(0)} />
            } />
            <SettingRow label={t("settings.backdrop")} control={
              <Select name="backdrop" label={() => t("settings.backdrop")} value={() => current().theme.backdrop} options={() => [
                { value: "mica", label: t("settings.backdropMica") },
                { value: "acrylic", label: t("settings.backdropAcrylic") },
                { value: "solid", label: t("settings.backdropSolid") },
              ]} onChange={() => queueSave(0)} />
            } />

            <label class="yt-setting">
              <span class="yt-setting__text"><span class="yt-setting__label">{t("settings.radius")}</span></span>
              <span class="yt-setting__control yt-setting__control--range">
                <input class="yt-range" type="range" name="radius" min="2" max="24" step="1" value={radius()} />
                <output class="yt-range-value" name="radiusValue">{radius()}</output>
              </span>
            </label>
            <SwitchSetting name="motion" checked={current().theme.motion} label={t("settings.motion")} />
            <SwitchSetting
              name="hideScrollbars"
              checked={current().theme.hideScrollbars}
              label={t("settings.hideScrollbars")}
              hint={t("settings.hideScrollbarsHint")}
            />
            <SettingRow label={t("settings.titlebarStyle")} control={
              <Select name="titlebarStyle" label={() => t("settings.titlebarStyle")} value={() => current().general.titlebarStyle} options={() => [
                { value: "tabs", label: t("settings.titlebarTabs") },
                { value: "icons", label: t("settings.titlebarIcons") },
                { value: "compact", label: t("settings.titlebarCompact") },
              ]} onChange={() => queueSave(0)} />
            } />
            <SwitchSetting name="integrateMasthead" checked={current().general.integrateMasthead} label={t("settings.integrateMasthead")} hint={t("settings.integrateMastheadHint")} experimental={t("settings.experimental")} />
          </section>

          <section id="settings-panel-tabs" class="yt-section" role="tabpanel" aria-labelledby="settings-tab-tabs" tabIndex={0} hidden={activeTab() !== "tabs"}>
            <p class="yt-section__hint">{t("settings.tabsHint")}</p>
            <SwitchSetting
              name="tabsEnabled"
              checked={current().tabs.enabled ?? true}
              label={t("tabs.enabledTitle")}
              hint={t("tabs.enabledHint")}
            />
            <div class="yt-settings-group" classList={{ "is-disabled": !(current().tabs.enabled ?? true) }}>
              <SettingRow label={t("tabs.layoutTitle")} hint={t("tabs.layoutHint")} control={
                <Select name="tabLayout" label={() => t("tabs.layoutTitle")} value={() => current().tabs.layout} options={() => [
                  { value: "command", label: t("tabs.layoutCommand") },
                  { value: "bottom", label: t("tabs.layoutBottom") },
                  { value: "floating", label: t("tabs.layoutFloating") },
                  { value: "sidebar", label: t("tabs.layoutSidebar") },
                  { value: "sidebarHover", label: t("tabs.layoutSidebarHover") },
                ]} onChange={() => queueSave(0)} />
              } />
              <SwitchSetting
                name="tabDefaultIsolated"
                checked={current().tabs.defaultIsolated}
                label={t("tabs.defaultIsolated")}
                hint={t("tabs.defaultIsolatedHint")}
              />
              <SwitchSetting
                name="tabIndependentHistory"
                checked={current().tabs.independentHistory}
                label={t("tabs.independentHistory")}
                hint={t("tabs.independentHistoryHint")}
              />
              <SettingRow label={t("tabs.autoSleep")} hint={t("tabs.autoSleepHint")} control={
                <Select name="tabAutoSleep" label={() => t("tabs.autoSleep")} value={() => String(current().tabs.autoSleepMinutes)} options={() => [
                  { value: "0", label: t("tabs.autoSleepOff") },
                  { value: "15", label: t("tabs.autoSleepMinutes", { minutes: 15 }) },
                  { value: "30", label: t("tabs.autoSleepMinutes", { minutes: 30 }) },
                  { value: "60", label: t("tabs.autoSleepMinutes", { minutes: 60 }) },
                ]} onChange={() => queueSave(0)} />
              } />
              <SettingRow label={t("tabs.clearIsolatedTitle")} hint={t("tabs.clearIsolatedHint")} control={
                <button
                  type="button"
                  class="yt-button yt-button--tonal"
                  disabled={clearingIsolated()}
                  onClick={() => void clearIsolatedData()}
                >
                  {t("tabs.clearIsolatedAction")}
                </button>
              } />
            </div>
          </section>

          <section id="settings-panel-pip" class="yt-section" role="tabpanel" aria-labelledby="settings-tab-pip" tabIndex={0} hidden={activeTab() !== "pip"}>
            <p class="yt-section__hint">{t("settings.pipHint")}</p>
            <SwitchSetting name="pipEnabled" checked={current().pip.enabled} label={t("settings.pipEnabled")} hint={t("settings.pipEnabledHint")} />
            <SettingRow label={t("settings.pipMode")} hint={t("settings.pipModeHint")} control={
              <Select name="pipMode" label={() => t("settings.pipMode")} value={() => current().pip.mode} options={() => [
                { value: "custom", label: t("settings.pipModeCustom"), experimental: t("settings.experimental") },
                { value: "native", label: t("settings.pipModeNative") },
              ]} onChange={() => queueSave(0)} />
            } />
            <SwitchSetting name="pipOnMinimize" checked={current().general.pipOnMinimize} label={t("settings.pipMinimize")} hint={t("settings.pipMinimizeHint")} />
            <SwitchSetting name="pipOnBlur" checked={current().general.pipOnBlur} label={t("settings.pipBlur")} hint={t("settings.pipBlurHint")} />
          </section>

          <section id="settings-panel-history" class="yt-section" role="tabpanel" aria-labelledby="settings-tab-history" tabIndex={0} hidden={activeTab() !== "history"}>
            <p class="yt-section__hint">{t("settings.historyHint")}</p>
            <SwitchSetting name="historyEnabled" checked={current().history.enabled} label={t("settings.historyEnabled")} />
            <label class="yt-setting">
              <span class="yt-setting__text"><span class="yt-setting__label">{t("settings.historyMinWatch")}</span></span>
              <span class="yt-setting__control">
                <input class="yt-input yt-input--short" type="number" name="historyMinWatch" min="0" max="600" step="1" value={current().history.minimumWatchSecs} />
              </span>
            </label>
            <SwitchSetting name="historyThumbnails" checked={current().history.keepThumbnails} label={t("settings.historyThumbnails")} />
          </section>

          <section id="settings-panel-updates" class="yt-section" role="tabpanel" aria-labelledby="settings-tab-updates" tabIndex={0} hidden={activeTab() !== "updates"}>
            <p class="yt-section__hint">{t("settings.updatesHint")}</p>

            <div class="updates-card" classList={{ "is-available": Boolean(updateResult()?.updateAvailable) }}>
              <div class="updates-card__top">
                <div class="updates-card__info">
                  <div class="updates-card__heading">
                    <span class="updates-card__version">{t("updates.currentVersion", { version: props.version })}</span>
                    <Show when={updateResult()?.isPrerelease && updateResult()?.updateAvailable}>
                      <span class="updates-badge">{t("updates.prereleaseBadge")}</span>
                    </Show>
                  </div>
                  <p class="updates-card__status" role="status" aria-live="polite">
                    {updateError()
                      ? updateError()
                      : checkingUpdates()
                        ? t("updates.checking")
                        : updateResult()?.updateAvailable && updateResult()?.latestVersion
                          ? t("updates.available", { version: updateResult()!.latestVersion! })
                          : updateResult() && !updateResult()!.latestVersion
                            ? t("updates.nonePublished")
                            : updateResult()
                              ? t("updates.upToDate")
                              : t("settings.updatesHint")}
                  </p>
                  <Show when={updateResult()?.checkedAt}>
                    {(ts) => (
                      <span class="updates-card__meta">
                        {t("updates.lastChecked", {
                          time: new Date(ts()).toLocaleTimeString(getLocale(), { hour: "2-digit", minute: "2-digit" }),
                        })}
                      </span>
                    )}
                  </Show>
                </div>
                <button
                  type="button"
                  class="yt-button yt-button--filled"
                  disabled={checkingUpdates()}
                  onClick={() => void checkUpdatesNow()}
                >
                  {checkingUpdates() ? t("updates.checking") : t("updates.checkNow")}
                </button>
              </div>

              <Show when={updateResult()?.updateAvailable}>
                {(available) => {
                  const res = () => updateResult()!;
                  return (
                    <div class="updates-release" data-available={String(available())}>
                      <Show when={res().releaseName}>
                        <strong class="updates-release__title">{res().releaseName}</strong>
                      </Show>
                      <Show when={res().releaseNotes}>
                        <pre class="updates-release__notes">{res().releaseNotes}</pre>
                      </Show>
                      <div class="updates-release__actions">
                        <Show when={res().downloadUrl}>
                          <button
                            type="button"
                            class="yt-button yt-button--filled"
                            onClick={() => void api.updatesOpenUrl(res().downloadUrl!).catch(() => undefined)}
                          >
                            {t("updates.download")}
                          </button>
                        </Show>
                        <button
                          type="button"
                          class="yt-button yt-button--tonal"
                          onClick={() => void api.updatesOpenUrl(res().releaseUrl).catch(() => undefined)}
                        >
                          {t("updates.viewOnGithub")}
                        </button>
                      </div>
                    </div>
                  );
                }}
              </Show>
            </div>

            <SwitchSetting
              name="updatesAutoCheck"
              checked={current().updates?.autoCheck ?? true}
              label={t("updates.autoCheck")}
              hint={t("updates.autoCheckHint")}
            />
            <SwitchSetting
              name="updatesIncludePrerelease"
              checked={current().updates?.includePrerelease ?? true}
              label={t("updates.includePrerelease")}
              hint={t("updates.includePrereleaseHint")}
            />
          </section>

          <section id="settings-panel-app" class="yt-section" role="tabpanel" aria-labelledby="settings-tab-app" tabIndex={0} hidden={activeTab() !== "app"}>
            <p class="yt-section__hint">{t("settings.hardwareAccelerationHint")}</p>
            <SwitchSetting name="hardwareAcceleration" checked={current().general.hardwareAcceleration} label={t("settings.hardwareAcceleration")} />
            <SwitchSetting
              name="openLastPage"
              checked={current().general.openLastPage}
              label={t("settings.openLastPage")}
              hint={t("settings.openLastPageHint")}
            />
            <SwitchSetting name="minimizeToTray" checked={current().general.minimizeToTray} label={t("settings.minimizeToTray")} hint={t("settings.minimizeToTrayHint")} />
            <SettingRow label={t("settings.browserDataTitle")} hint={t("settings.browserDataHint")} control={
              <button type="button" class="yt-button yt-button--filled" onClick={requestBrowserImport}>
                {t("settings.importBrowserData")}
              </button>
            } />
          </section>

        </form>
      </div>
    </section>
  );
}

export async function renderSettings(host: HTMLElement, initialTab: string = "appearance"): Promise<void> {
  const [initial, themes, version] = await Promise.all([
    api.settingsGet(),
    api.themeList(),
    api.appVersion(),
  ]);
  const preferredTab = requestedTab ?? initialTab;
  requestedTab = null;
  const tab = SETTINGS_TABS.includes(preferredTab as SettingsTab)
    ? preferredTab as SettingsTab
    : "appearance";
  render(() => <SettingsPage initial={initial} themes={themes} version={version} initialTab={tab} />, host);
}
