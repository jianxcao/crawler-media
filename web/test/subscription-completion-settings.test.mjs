import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";

const WEB = path.resolve(import.meta.dirname, "..");

function read(rel) {
  return fs.readFileSync(path.join(WEB, rel), "utf8");
}

test("subscription completion settings API client calls /subscriptions/settings and /subscriptions/cleanup-completed", () => {
  const api = read("lib/api/subscription-settings.ts");
  assert.match(api, /export function getSubscriptionSettings\(/);
  assert.match(api, /export function updateSubscriptionSettings\(/);
  assert.match(api, /export function cleanupCompletedSubscriptions\(/);
  assert.match(api, /\/subscriptions\/settings/);
  assert.match(api, /\/subscriptions\/cleanup-completed/);
});

test("subscription settings section mounts auto-delete toggle and subscriptions views mount cleanup button", () => {
  const section = read("components/subscription-settings-section.tsx");
  const card = read("components/subscription-completion-settings-card.tsx");
  const cleanup = read("components/cleanup-completed-subscriptions-action.tsx");
  const glassView = read("components/subscriptions-view.tsx");
  const nfView = read("components/netflix/subscriptions-page.tsx");

  assert.match(section, /<SubscriptionCompletionSettingsCard\s*\/>/);
  assert.match(card, /订阅完成后自动删除/);
  assert.match(card, /不会删除媒体库文件或下载器中的种子/);
  assert.match(cleanup, /清理已完成订阅/);
  assert.match(cleanup, /不会删除媒体库中的视频文件/);
  assert.match(cleanup, /<Modal\b/);
  assert.doesNotMatch(cleanup, /#141720/);
  assert.match(card, /setLoaded\(false\)/);
  assert.match(card, /重试/);
  assert.match(glassView, /<CleanupCompletedSubscriptionsAction/);
  assert.match(nfView, /<CleanupCompletedSubscriptionsAction/);
});
