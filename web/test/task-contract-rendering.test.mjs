import assert from "node:assert/strict";
import { existsSync, readFileSync, statSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import ts from "typescript";
import * as downloadActions from "../lib/download-task-actions.ts";

function load(relative, overrides = {}) {
  const jsx = (type, props) => ({ type, props });
  const noop = () => null;
  const fallback = new Proxy({}, { get: (_target, key) => key === "__esModule" ? false : noop });
  const mocks = {
    react: { useState: (value) => [typeof value === "function" ? value() : value, noop],
      useMemo: (fn) => fn(), useRef: (current) => ({ current }), useEffect: noop },
    "react/jsx-runtime": { jsx, jsxs: jsx, Fragment: "fragment" },
    "react-router-dom": { Link: "a" },
    "@/components/modal": { Modal: ({ children }) => children },
    "@/components/overflow-text": { OverflowText: ({ children }) => children },
    "@/lib/jobs": { useJobs: () => ({ refresh: noop, upsert: noop }) },
    "@/components/feedback": { useToast: () => ({ success: noop, error: noop }) },
    "@/lib/format": { formatBytes: (bytes) => `${bytes} B` },
    "@/lib/time": fallback,
    "@/lib/player/bandwidth": { formatBandwidth: () => null },
    "@/lib/language-labels": { languageLabel: (value) => value },
    ...overrides,
  };
  const cache = new Map();

  function resolveLocal(specifier, parentUrl) {
    let targetUrl = null;
    if (specifier.startsWith("@/components/task-center/")) {
      targetUrl = new URL(`../${specifier.slice(2)}`, import.meta.url);
    } else if (specifier.startsWith("./") || specifier.startsWith("../")) {
      targetUrl = new URL(specifier, parentUrl);
    }
    if (!targetUrl) return null;
    for (const suffix of ["", ".tsx", ".ts", "/index.tsx", "/index.ts"]) {
      const candidate = new URL(`${targetUrl.href}${suffix}`);
      if (existsSync(candidate) && statSync(candidate).isFile()) return candidate;
    }
    return null;
  }

  function loadModule(fileUrl) {
    if (cache.has(fileUrl.href)) return cache.get(fileUrl.href).exports;
    const mod = { exports: {} };
    cache.set(fileUrl.href, mod);
    const code = ts.transpileModule(readFileSync(fileUrl, "utf8"), {
      compilerOptions: { module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX },
    }).outputText;
    vm.runInNewContext(code, {
      module: mod,
      exports: mod.exports,
      require: (name) => {
        if (name in mocks) return mocks[name];
        const localUrl = resolveLocal(name, fileUrl);
        if (localUrl) return loadModule(localUrl);
        return fallback;
      },
    });
    return mod.exports;
  }

  return loadModule(new URL(relative, import.meta.url));
}
function expand(tree) {
  if (Array.isArray(tree)) return tree.flatMap(expand);
  if (!tree || typeof tree !== "object") return [tree];
  if (typeof tree.type === "function") return expand(tree.type(tree.props));
  return [tree, ...expand(tree.props?.children)];
}
const text = (tree) => expand(tree).filter((node) => typeof node === "string" || typeof node === "number").join("");

test("task center renders actual task snapshots without sources, units or placeholder errors", () => {
  const task = { id: "pending:s1:fixture", actionable: true, info_hash: null, name: "Fixture task", downloader_id: null,
    downloader_name: null, progress: null, size_bytes: 100, dlspeed_bytes: null, upspeed_bytes: null,
    uploaded_bytes: null, completed_bytes: null, state: "error", site_id: "site1",
    media_item_id: "media1", media_title: "Fixture Media", media_kind: "movie", score: 80,
    subscriptions: [{ id: "s1", media_item_id: "media1", media_title: "Fixture Media", media_kind: "movie" }] };
  const group = { key: "media:media1", mediaItemId: "media1", title: "Fixture Media", kind: "movie", tasks: [task] };
  const { TaskCenterView } = load("../components/task-center-view.tsx", {
    "@/lib/download-tasks": { useDownloadTasks: () => ({ tasks: [task], loading: false, error: null, refreshedAt: null, refresh() {} }) },
    "@/lib/download-task-actions": downloadActions,
    "@/lib/task-activity": { useTaskActivity: () => ({ ingestJobsByHash: new Map(),
      attentionDownloadGroups: [group], activeDownloadGroups: [], boostTasks: [], standaloneAttentionJobs: [],
      standaloneActiveJobs: [], standaloneHistoricalJobs: [], attentionTotal: 1, activeTotal: 0 }),
      taskSourceOf: () => "subscription", isSubscriptionTask: () => true, downloadTaskNeedsAttention: () => true },
  });
  let rendered;
  assert.doesNotThrow(() => { rendered = TaskCenterView({ view: "all", onViewChange() {} }); });
  const content = text(rendered);
  assert.match(content, /Fixture Media/);
  assert.match(content, /下载器报告该任务出错/);
  assert.match(content, /换种/);
  const displayOnly = { ...task, id: "display:s1:fixture", actionable: false };
  group.tasks = [displayOnly];
  const readonlyContent = text(TaskCenterView({ view: "all", onViewChange() {} }));
  assert.match(readonlyContent, /Fixture Media/);
  assert.doesNotMatch(readonlyContent, /立即换种|删除下载任务/);
});

test("browser diagnostics retain session decisions and a working close control without server diagnostics", () => {
  const { DiagnosticsPanel } = load("../components/player/diagnostics-panel.tsx");
  let closed = false;
  const panel = DiagnosticsPanel({ session: { session_id: "session-fixture", hw_backend: null,
    source: { container: "mkv", video_codec: "h264", resolution: "1080p" },
    decision: { tier: 1, container: "mp4", audio_tracks: [], video: { action: "copy" }, reason: "Fixture decision" } },
    engine: null, qoe: () => ({}), landscape: false, onClose() { closed = true; } });
  const content = text(panel);
  assert.match(content, /播放诊断/);
  assert.match(content, /session-fixture/);
  assert.match(content, /1080p/);
  assert.match(content, /Fixture decision/);
  assert.match(content, /掉帧/);
  const close = expand(panel).find((node) => node?.props?.["aria-label"] === "关闭播放诊断");
  close.props.onClick();
  assert.equal(closed, true);
});

test("a stale confirmation closes, reloads, and never confirms a newly listed delivery", async () => {
  const shown = { id: "pending:s1:original", actionable: true, state: "error" };
  const current = { ...shown, id: "pending:s1:current" };
  const group = { key: "media:media1", mediaItemId: "media1", title: "Fixture", kind: "movie", tasks: [shown] };
  const retained = [];
  const attempted = [];
  let hook = 0;
  let refreshed = 0;
  const { TaskCenterView } = load("../components/task-center-view.tsx", {
    react: {
      useState(initial) {
        const slot = hook++;
        if (!(slot in retained)) retained[slot] = typeof initial === "function" ? initial() : initial;
        return [retained[slot], (next) => {
          retained[slot] = typeof next === "function" ? next(retained[slot]) : next;
        }];
      },
      useRef: (current) => ({ current }),
      useEffect() {},
    },
    "@/lib/download-task-actions": downloadActions,
    "@/lib/download-tasks": { useDownloadTasks: () => ({
      refresh() { refreshed += 1; group.tasks = [current]; },
    }) },
    "@/lib/api/downloaders": { async deleteDownloadTask(id, deleteFiles) {
      attempted.push([id, deleteFiles]);
      throw { status: 409, details: { error: { code: "task.stale" } } };
    } },
    "@/lib/task-activity": { useTaskActivity: () => ({
      ingestJobsByHash: new Map(), attentionDownloadGroups: [group], activeDownloadGroups: [],
      boostTasks: [], standaloneAttentionJobs: [], standaloneActiveJobs: [],
      standaloneHistoricalJobs: [], attentionTotal: 1, activeTotal: 0,
    }) },
  });
  function findNode(tree, name) {
    if (Array.isArray(tree)) return tree.map((child) => findNode(child, name)).find(Boolean);
    if (!tree || typeof tree !== "object") return undefined;
    return tree.type?.name === name ? tree : findNode(tree.props?.children, name);
  }
  function render() {
    hook = 0;
    return TaskCenterView({ view: "all", onViewChange() {} });
  }

  findNode(render(), "DownloadTaskGroupCard").props.onDelete(shown);
  const confirmation = findNode(render(), "DeleteDownloadTaskDialog");
  assert.equal(confirmation.props.task.id, shown.id);
  confirmation.props.onConfirm(false);
  await new Promise((resolve) => setImmediate(resolve));

  const updated = render();
  assert.equal(refreshed, 1);
  assert.deepEqual(attempted, [[shown.id, false]]);
  assert.equal(findNode(updated, "DeleteDownloadTaskDialog"), undefined);
  assert.equal(findNode(updated, "DownloadTaskGroupCard").props.group.tasks[0].id, current.id);
});
