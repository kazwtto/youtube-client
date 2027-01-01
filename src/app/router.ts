import { isMotionEnabled, animatePage, waitForMotion } from "../lib/motion";

export type RouteId = "home" | "settings" | "history" | "extensions" | "rpc";

export interface RouteDefinition {
  id: RouteId;
  render: (host: HTMLElement) => void | Promise<void>;
  refresh?: (host: HTMLElement) => void | Promise<void>;
}

export type RouteListener = (route: RouteDefinition) => void | Promise<void>;

export class Router {
  private readonly routes = new Map<RouteId, RouteDefinition>();
  private readonly containers = new Map<RouteId, HTMLElement>();
  private readonly pendingRenders = new Map<RouteId, Promise<void>>();
  private readonly listeners = new Set<RouteListener>();
  private current: RouteId = "home";
  private navigation = 0;
  private animations: Animation[] = [];

  constructor(private readonly host: HTMLElement) {}

  register(definition: RouteDefinition): this {
    this.routes.set(definition.id, definition);
    return this;
  }

  get definitions(): RouteDefinition[] {
    return [...this.routes.values()];
  }

  get currentId(): RouteId {
    return this.current;
  }

  onNavigate(listener: RouteListener): void {
    this.listeners.add(listener);
  }

  private mount(route: RouteDefinition): HTMLElement {
    const existing = this.containers.get(route.id);
    if (existing) return existing;

    const page = document.createElement("div");
    page.className = `page-container page-container--${route.id}`;
    page.dataset.routeId = route.id;
    page.hidden = true;
    this.containers.set(route.id, page);
    this.host.append(page);
    // Start the transition in this turn, before rendering or awaiting IPC.
    const rendering = Promise.resolve().then(() => route.render(page)).finally(() => {
      this.pendingRenders.delete(route.id);
    });
    this.pendingRenders.set(route.id, rendering);
    return page;
  }

  async navigate(id: RouteId): Promise<void> {
    const route = this.routes.get(id);
    if (!route) return;
    const previous = this.current;
    const outgoing = this.containers.get(previous);
    if (id === previous && outgoing && !outgoing.hidden && !this.animations.length) return;

    const navigation = ++this.navigation;
    const target = this.mount(route);
    const animate = outgoing && !outgoing.hidden && isMotionEnabled();
    const opacity = (element: HTMLElement) => element.hidden ? 0 : Number(getComputedStyle(element).opacity);
    const hostOpacity = previous === "home" ? 0 : opacity(this.host);
    // Preserve the actual blend on interruption, including a quick reversal.
    const visible = Array.from(this.containers.values()).filter((page) => !page.hidden);
    const weights = new Map(visible.map((page) => [page, opacity(page)]));
    const returning = animate && id === "home" && previous !== "home";
    this.animations = this.animations.filter((animation) => {
      // Cancelling a page fade restores its full opacity. Keep the current
      // blend while the whole launcher fades back into YouTube.
      if (returning && (animation.effect as KeyframeEffect)?.target !== this.host) return true;
      animation.cancel();
      return false;
    });

    if (returning) {
      this.animations.push(animatePage(this.host, "out", hostOpacity));
      await waitForMotion(this.animations);
      if (navigation !== this.navigation) return;
      for (const animation of this.animations) animation.cancel();
      this.animations = [];
    }
    this.current = id;
    target.hidden = false;
    target.inert = false;
    for (const page of visible) {
      if (page === target) continue;
      page.inert = true;
      const weight = weights.get(page) ?? 0;
      if (animate && weight > 0 && page.dataset.routeId !== "home" && id !== "home") {
        this.animations.push(animatePage(page, "out", weight));
      } else page.hidden = true;
    }

    if (animate && id !== "home") {
      if (hostOpacity < 1) this.animations.push(animatePage(this.host, "in", hostOpacity));
      if (previous !== "home") this.animations.push(animatePage(target, "in", weights.get(target) ?? 0));
    }
    const finished = waitForMotion(this.animations).then(() => {
      if (navigation !== this.navigation) return;
      for (const [key, page] of this.containers) page.hidden = key !== id;
      for (const animation of this.animations) animation.cancel();
      this.animations = [];
    });

    target.setAttribute("aria-busy", "true");
    try {
      const updates = [...this.listeners].map((listener) => listener(route));
      const rendering = this.pendingRenders.get(id);
      if (rendering) await rendering;
      if (navigation !== this.navigation) return;
      await Promise.all([finished, ...updates, route.refresh?.(target)]);
    } catch (error) {
      if (navigation === this.navigation && !target.hasChildNodes() && id !== "home") {
        this.containers.delete(id);
        target.remove();
        await this.navigate(previous);
      }
      throw error;
    } finally {
      if (navigation === this.navigation) target.removeAttribute("aria-busy");
    }
  }

}
