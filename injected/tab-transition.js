(function (generation, phase, direction, vertical, background) {
  const current = window.__ytdesktopTabMotion;
  if (current && current.generation > generation) return;
  current?.cleanup();
  const report = (ready) => window.__TAURI_INTERNALS__?.invoke("tab_transition_ready", { generation, ready }).catch(() => {});
  const page = document.querySelector("ytd-app") || document.body;
  const root = document.documentElement;
  if (!page || !root || window.__ytdesktopLastTheme?.motion === false || window.matchMedia("(prefers-reduced-motion: reduce)").matches) {
    report(false);
    return;
  }
  const fillColor = root.style.getPropertyValue("background-color");
  const fillPriority = root.style.getPropertyPriority("background-color");
  root.style.setProperty("background-color", background, "important");
  const appliedColor = root.style.getPropertyValue("background-color");
  const offset = (pixels) => `translate${vertical ? "Y" : "X"}(${pixels * direction}px)`;
  const incoming = phase === "prepare";
  const animation = page.animate(incoming
    ? [{ opacity: 0, transform: offset(9) }, { opacity: 1, transform: "none" }]
    : [{ opacity: 1, transform: "none" }, { opacity: 0, transform: offset(-5) }],
    { duration: incoming ? 170 : 110, easing: incoming ? "cubic-bezier(.16,1,.3,1)" : "ease-in", fill: "both" });
  const cleanup = () => {
    if (window.__ytdesktopTabMotion?.generation !== generation) return;
    delete window.__ytdesktopTabMotion;
    animation.cancel();
    if (root.style.getPropertyValue("background-color") === appliedColor) {
      if (fillColor) root.style.setProperty("background-color", fillColor, fillPriority);
      else root.style.removeProperty("background-color");
    }
  };
  const play = () => { animation.play(); animation.finished.then(cleanup, cleanup); };
  window.__ytdesktopTabMotion = { generation, cleanup, play };
  if (incoming) {
    animation.pause(); animation.currentTime = 0;
    requestAnimationFrame(() => requestAnimationFrame(() => {
      if (window.__ytdesktopTabMotion?.generation === generation) report(true);
    }));
  } else animation.finished.then(() => report(true), () => report(false));
})
