export type RouteId = "home" | "settings" | "history" | "extensions" | "rpc";

export interface RouteDefinition {
  id: RouteId;
  render: (host: HTMLElement) => void | Promise<void>;
  beforeActivate?: (host: HTMLElement) => void | Promise<void>;
  preservePreviousUntilActivated?: boolean;
}

export type RouteListener = (route: RouteDefinition) => void | Promise<void>;

export class Router {
  private readonly routes = new Map<RouteId, RouteDefinition>();
  private readonly containers = new Map<RouteId, HTMLElement>();
  private readonly pendingRenders = new Map<RouteId, Promise<void>>();
  private readonly listeners = new Set<RouteListener>();
  private current: RouteId = "home";
  private navigation = 0;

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

  async navigate(id: RouteId): Promise<void> {
    const route = this.routes.get(id);
    if (!route) return;

    const navigation = ++this.navigation;
    const previousId = this.current;
    const changedRoute = id !== this.current;
    this.current = id;

    let targetContainer = this.containers.get(id);
    if (!changedRoute && targetContainer && !targetContainer.hidden) {
      return;
    }
    if (!targetContainer) {
      targetContainer = document.createElement("div");
      targetContainer.className = `page-container page-container--${id}`;
      targetContainer.dataset.routeId = id;
      targetContainer.hidden = true;
      this.containers.set(id, targetContainer);
      this.host.append(targetContainer);
      const rendering = Promise.resolve().then(() => route.render(targetContainer!)).then(() => undefined);
      this.pendingRenders.set(id, rendering);
      try {
        await rendering;
      } catch (error) {
        if (this.pendingRenders.get(id) === rendering) this.pendingRenders.delete(id);
        if (this.containers.get(id) === targetContainer) this.containers.delete(id);
        targetContainer.remove();
        throw error;
      }
      if (this.pendingRenders.get(id) === rendering) this.pendingRenders.delete(id);
      if (navigation !== this.navigation) {
        return;
      }
    } else {
      const rendering = this.pendingRenders.get(id);
      if (rendering) {
        await rendering;
        if (navigation !== this.navigation) return;
      }
    }

    const activateTarget = (): void => {
      for (const [routeId, container] of this.containers) container.hidden = routeId !== id;
      targetContainer!.hidden = false;
    };

    let entryAnimationTarget: HTMLElement | undefined;

    if (changedRoute && route.beforeActivate) {
      await route.beforeActivate(targetContainer);
      if (navigation !== this.navigation) return;
    }
    if (changedRoute) targetContainer.dispatchEvent(new CustomEvent("page:activated", { bubbles: true }));

    // Keep the current launcher page painted until the destination is ready.
    // Local pages enter only after their webview is in front of YouTube.
    if (!route.preservePreviousUntilActivated) {
      const outgoing = this.containers.get(previousId);
      if (changedRoute && outgoing && !outgoing.hidden && id !== "home") {
        const reduced = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
        if (!reduced) {
          const animation = outgoing.animate(
            [{ opacity: 1, transform: "translateY(0)" }, { opacity: 0, transform: "translateY(-3px)" }],
            { duration: 90, easing: "ease-in", fill: "both" },
          );
          await animation.finished.catch(() => undefined);
          animation.cancel();
          if (navigation !== this.navigation) return;
        }
      }
      activateTarget();
      if (id !== "home" && changedRoute) {
        targetContainer.classList.remove("page-container--enter");
        void targetContainer.offsetWidth;
        targetContainer.classList.add("page-container--enter", "page-container--enter-paused");
        entryAnimationTarget = targetContainer;
      }
    }

    for (const listener of this.listeners) {
      await listener(route);
      if (navigation !== this.navigation) {
        entryAnimationTarget?.classList.remove("page-container--enter-paused");
        return;
      }
    }

    if (route.preservePreviousUntilActivated) activateTarget();
    entryAnimationTarget?.classList.remove("page-container--enter-paused");
  }
}
