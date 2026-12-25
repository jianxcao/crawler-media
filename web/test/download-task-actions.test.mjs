import assert from "node:assert/strict";
import test from "node:test";

import {
  canActOnDownloadTask,
  isStaleDownloadTaskError,
  shouldOfferInlineReplacement,
} from "../lib/download-task-actions.ts";

test("15 分钟无进度且可定位任务时在提示区提供立即换种", () => {
  assert.equal(
    shouldOfferInlineReplacement({ id: "pending:fixture:delivery-a", actionable: true, state: "stalled" }),
    true,
  );
});

test("出错的任务同样提供立即换种", () => {
  assert.equal(
    shouldOfferInlineReplacement({ id: "pending:fixture:delivery-a", actionable: true, state: "error" }),
    true,
  );
});

test("客户端里已找不到的 missing 任务同样提供立即换种", () => {
  assert.equal(
    shouldOfferInlineReplacement({ id: "pending:fixture:delivery-a", actionable: true, state: "missing" }),
    true,
  );
});

test("尚未进入救援窗口时不提前展示立即换种", () => {
  assert.equal(
    shouldOfferInlineReplacement({ id: "pending:fixture:delivery-a", actionable: true, state: "downloading" }),
    false,
  );
});

test("没有任务 id 时不展示不可执行的换种按钮", () => {
  assert.equal(shouldOfferInlineReplacement({ state: "stalled" }), false);
});

test("仅展示的遗留或非订阅任务不能触发换源", () => {
  for (const actionable of [false, undefined]) {
    assert.equal(
      shouldOfferInlineReplacement({ id: "display:fixture:row", actionable, state: "stalled" }),
      false,
    );
  }
});

test("确认的默认下载器投递不依赖另有 downloader_id", () => {
  assert.equal(canActOnDownloadTask({
    id: "pending:fixture:delivery-a", actionable: true, downloader_id: null,
  }), true);
  assert.equal(canActOnDownloadTask({ id: "", actionable: true }), false);
});

test("只对 task.stale 冲突刷新并要求重新确认", () => {
  const details = { ok: false, error: { code: "task.stale" } };
  assert.equal(isStaleDownloadTaskError({ status: 409, details }), true);
  assert.equal(isStaleDownloadTaskError({ status: 503, details }), false);
  assert.equal(isStaleDownloadTaskError({
    status: 409, details: { ok: false, error: { code: "job.conflict" } },
  }), false);
  assert.equal(isStaleDownloadTaskError(new Error("request failed")), false);
});
