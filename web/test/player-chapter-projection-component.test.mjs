import assert from "node:assert/strict";
import test from "node:test";
import { mountPlayer } from "./support/player-renderer.mjs";

test("fresh playback chapters replace a delayed projection for the same file", async () => {
  const old = [{ start_ms: 5000, title: "old marker" }];
  const reads = [];
  const ui = await mountPlayer({
    grant: (_body, attempt, baseline) => ({
      ...baseline, file_id: "file-1", chapters: [], chapters_pending: attempt === 1,
    }),
    fetchChapters: sid => { reads.push(sid); return { ready: true, chapters: old }; },
  });
  const renderedChapters = () => ui.renderer.root.findByType("PlayerControls").props.chapters;
  try {
    assert.deepEqual(reads, ["sid-1"]);
    assert.deepEqual(renderedChapters(), old);
    await ui.event("pagehide");
    await ui.event("pageshow");
    assert.equal(ui.calls.at(-1).resume_from_play_session_id, "sid-1");
    assert.equal(ui.engines.at(-1).options.streamUrl, "/stream/sid-2");
    assert.deepEqual(reads, ["sid-1"]);
    assert.deepEqual(renderedChapters(), []);
  } finally { await ui.unmount(); }
});

test("grant chapters stay visible during polling and update only when ready", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const saved = [{ start_ms: 10_000, title: "片头" }];
  const settled = [{ start_ms: 10_000, title: "片头" }, { start_ms: 60_000, title: "Part 2" }];
  const reads = [];
  const ui = await mountPlayer({
    grant: (_body, _attempt, baseline) => ({
      ...baseline, file_id: "file-1", chapters: saved, chapters_pending: true,
    }),
    fetchChapters: sid => {
      reads.push(sid);
      return reads.length === 1
        ? { ready: false, chapters: [] }
        : { ready: true, chapters: settled };
    },
  });
  const renderedChapters = () => ui.renderer.root.findByType("PlayerControls").props.chapters;
  try {
    assert.deepEqual(reads, ["sid-1"]);
    assert.deepEqual(renderedChapters(), saved);
    await ui.flush(() => t.mock.timers.tick(2_000));
    assert.deepEqual(reads, ["sid-1", "sid-1"]);
    assert.deepEqual(renderedChapters(), settled);
  } finally { await ui.unmount(); }
});

test("a poll resolved after grant renewal cannot replace the renewal's chapters", async () => {
  const chapter = [{ start_ms: 10_000, title: "current intro" }];
  let completeOldPoll;
  const oldPoll = new Promise(resolve => { completeOldPoll = resolve; });
  const ui = await mountPlayer({
    grant: (_body, attempt, baseline) => ({
      ...baseline, file_id: "file-1", chapters: chapter, chapters_pending: attempt === 1,
    }),
    fetchChapters: () => oldPoll,
  });
  const renderedChapters = () => ui.renderer.root.findByType("PlayerControls").props.chapters;
  try {
    await ui.event("pagehide");
    await ui.event("pageshow");
    assert.equal(ui.engines.at(-1).options.streamUrl, "/stream/sid-2");
    await ui.flush(() => completeOldPoll({
      ready: true, chapters: [{ start_ms: 1_000, title: "stale intro" }],
    }));
    assert.deepEqual(renderedChapters(), chapter);
  } finally { await ui.unmount(); }
});
