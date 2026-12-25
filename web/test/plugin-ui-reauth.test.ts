import "./plugin-ui-env";

import assert from "node:assert/strict";
import test from "node:test";

import { reauthPluginAdmin } from "../lib/api/plugins";
import { HttpError } from "../lib/http";

test("reauthPluginAdmin keeps session on 401 auth.invalid but logs out and redirects on 401 auth.required", async () => {
  const origFetch = globalThis.fetch;
  const origWindow = globalThis.window;
  let redirectedTo: string | null = null;
  let errorCode = "auth.invalid";

  const fakeLocation = {
    pathname: "/settings/plugins",
    search: "?tab=market",
    get href() {
      return `http://127.0.0.1:3334${this.pathname}${this.search}`;
    },
    set href(next: string) {
      redirectedTo = next;
    },
  };
  const winProxy = new Proxy(origWindow, {
    get(target, prop, receiver) {
      if (prop === "location") return fakeLocation;
      const val = Reflect.get(target, prop, receiver);
      return typeof val === "function" ? val.bind(target) : val;
    },
  });
  Object.defineProperty(globalThis, "window", {
    value: winProxy,
    configurable: true,
    writable: true,
  });

  globalThis.fetch = (async () =>
    new Response(
      JSON.stringify({
        ok: false,
        error: {
          code: errorCode,
          message: errorCode === "auth.invalid" ? "密码错误" : "请先登录",
        },
      }),
      { status: 401, headers: { "Content-Type": "application/json" } },
    )) as typeof fetch;

  try {
    origWindow.localStorage.setItem("mc_token", "live-admin-token");
    await assert.rejects(
      reauthPluginAdmin("wrong-pass", "plugin:upload"),
      (err: unknown) => {
        assert.ok(err instanceof HttpError);
        assert.equal(err.status, 401);
        assert.equal(err.message, "密码错误");
        return true;
      },
    );
    assert.equal(origWindow.localStorage.getItem("mc_token"), "live-admin-token");
    assert.equal(redirectedTo, null);

    errorCode = "auth.required";
    await assert.rejects(
      reauthPluginAdmin("any-pass", "plugin:upload"),
      (err: unknown) => {
        assert.ok(err instanceof HttpError);
        assert.equal(err.status, 401);
        return true;
      },
    );
    assert.equal(origWindow.localStorage.getItem("mc_token"), null);
    assert.equal(redirectedTo, "/login?next=%2Fsettings%2Fplugins%3Ftab%3Dmarket");
  } finally {
    origWindow.localStorage.removeItem("mc_token");
    Object.defineProperty(globalThis, "window", {
      value: origWindow,
      configurable: true,
      writable: true,
    });
    globalThis.fetch = origFetch;
  }
});
