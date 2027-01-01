import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { runInNewContext } from "node:vm";

const script = readFileSync(new URL("../injected/tab-transition.js", import.meta.url), "utf8");

function surface(reduced = false) {
  const frames = [];
  const reports = [];
  const timers = new Set();
  const animations = [];
  const style = {
    color: "",
    getPropertyValue() { return this.color; },
    getPropertyPriority() { return ""; },
    setProperty(_, value) { this.color = value; },
    removeProperty() { this.color = ""; },
  };
  const page = {
    animate(keyframes) {
      const done = Promise.withResolvers();
      const animation = {
        keyframes,
        finished: done.promise,
        state: "running",
        pause() { this.state = "paused"; },
        play() { this.state = "running"; },
        cancel() { this.state = "cancelled"; },
        finish: done.resolve,
      };
      animations.push(animation);
      return animation;
    },
  };
  const window = {
    matchMedia: () => ({ matches: reduced }),
    __TAURI_INTERNALS__: {
      async invoke(name, { generation, ready }) {
        assert.equal(name, "tab_transition_ready");
        reports.push([generation, ready]);
      },
    },
  };
  const dispatch = runInNewContext(script, {
    window,
    document: { documentElement: { style }, querySelector: () => page },
    requestAnimationFrame: (fn) => frames.push(fn),
    setTimeout(fn) { timers.add(fn); return fn; },
    clearTimeout: (fn) => timers.delete(fn),
  });
  return {
    window, style, reports, timers, animations,
    start: (generation, phase) => dispatch(generation, phase, "#111"),
    paint() { while (frames.length) frames.shift()(); },
  };
}

test("a newer switch cancels a prepared frame and rejects its stale acknowledgment", async () => {
  const tab = surface();
  tab.start(1, "prepare");
  tab.start(2, "prepare");
  tab.start(1, "exit");
  tab.paint();
  assert.deepEqual(tab.reports, [[2, true]]);
  assert.equal(tab.animations[0].state, "cancelled");
  assert.equal(tab.animations[1].state, "paused");
  tab.window.__ytdesktopTabMotion.play();
  assert.equal(tab.animations[1].state, "running");
  tab.animations[1].finish();
  await Promise.resolve();
  assert.equal(tab.window.__ytdesktopTabMotion, undefined);
  assert.equal(tab.style.color, "");
  assert.equal(tab.timers.size, 0);
});

test("interrupted handoff leaves a visible page even if native playback never arrives", () => {
  const tab = surface();
  tab.start(3, "prepare");
  assert.ok(tab.animations[0].keyframes.every(({ opacity }) => opacity > 0));
  for (const cleanup of tab.timers) cleanup();
  tab.paint();
  assert.equal(tab.animations[0].state, "cancelled");
  assert.equal(tab.style.color, "");
  assert.deepEqual(tab.reports, []);
});

test("reduced motion acknowledges immediately without changing the background", () => {
  const tab = surface(true);
  tab.start(4, "exit");
  assert.deepEqual(tab.reports, [[4, false]]);
  assert.equal(tab.animations.length, 0);
  assert.equal(tab.style.color, "");
});
