import "./plugin-ui-env";

import assert from "node:assert/strict";
import test from "node:test";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import React from "react";

import { PluginSchemaForm } from "../components/plugins/PluginSchemaForm";

test("R8-F3: optional nested objects with boolean, array, or auto-materialized sibling defaults collapse back to omitted when cleared", async () => {
  const schema = {
    type: "object",
    additionalProperties: false,
    properties: {
      proxy_bool: {
        type: "object",
        title: "Bool Proxy",
        required: ["host"],
        additionalProperties: false,
        properties: {
          host: { type: "string", title: "Bool Host" },
          tls: { type: "boolean", title: "Bool TLS" },
        },
      },
      proxy_arr: {
        type: "object",
        title: "Array Proxy",
        required: ["host"],
        additionalProperties: false,
        properties: {
          host: { type: "string", title: "Arr Host" },
          no_proxy: {
            type: "array",
            title: "No Proxy",
            items: { type: "string" },
          },
        },
      },
      proxy_def: {
        type: "object",
        title: "Default Sibling Proxy",
        required: ["host", "port"],
        additionalProperties: false,
        properties: {
          host: { type: "string", title: "Def Host" },
          port: { type: "integer", title: "Def Port", default: 8080 },
        },
      },
    },
  };

  const saves: Array<Record<string, unknown>> = [];
  try {
    render(
      <PluginSchemaForm
        schema={schema}
        values={{
          proxy_bool: { host: "10.0.0.1", tls: false },
          proxy_arr: { host: "10.0.0.2", no_proxy: ["localhost"] },
        }}
        editable
        sites={[]}
        downloaders={[]}
        onSave={async (vals) => {
          saves.push(vals);
        }}
      />,
    );

    // Repro A & B: Clear `Bool Host`, `Arr Host`, and `No Proxy`
    fireEvent.change(screen.getByLabelText("Bool Host"), { target: { value: "" } });
    fireEvent.change(screen.getByLabelText("Arr Host"), { target: { value: "" } });
    fireEvent.change(screen.getByLabelText("No Proxy"), { target: { value: "" } });

    // Repro C: Transiently type into unset `Def Host` (auto-filling `Def Port = 8080`) then backspace `Def Host` to ""
    fireEvent.change(screen.getByLabelText("Def Host"), { target: { value: "x" } });
    assert.equal((screen.getByLabelText("Def Port") as HTMLInputElement).value, "8080");
    fireEvent.change(screen.getByLabelText("Def Host"), { target: { value: "" } });

    fireEvent.click(screen.getByRole("button", { name: "保存配置" }));
    await waitFor(() => assert.equal(saves.length, 1));
    assert.deepEqual(saves[0], {});
  } finally {
    cleanup();
  }
});

test("R8-F4: client validation parity for cleared constrained strings/arrays, closed objects + strict JSON types", async () => {
  const schema = {
    type: "object",
    additionalProperties: false,
    required: ["profile"],
    properties: {
      webhook: { type: "string", title: "Webhook URL", pattern: "^https://" },
      prefix: { type: "string", title: "Tag Prefix", minLength: 3, default: "abc" },
      qualities: {
        type: "array",
        title: "Qualities",
        minItems: 1,
        default: ["hd"],
        items: { type: "string" },
      },
      rules: {
        type: "array",
        title: "Rules JSON",
        items: {
          type: "object",
          additionalProperties: false,
          required: ["name"],
          properties: {
            name: { type: "string" },
            enabled: { type: "boolean" },
            prio: { type: "integer", minimum: 1 },
          },
        },
      },
      profile: { type: "string", title: "Profile" },
      nested_opt: {
        type: "object",
        title: "Nested Optional",
        additionalProperties: false,
        required: ["token"],
        properties: {
          endpoint: { type: "string", title: "Nested Endpoint" },
          token: { type: "string", title: "Nested Token" },
        },
      },
    },
  };

  const saves: Array<{
    values: Record<string, unknown>;
  }> = [];

  try {
    render(
      <PluginSchemaForm
        schema={schema}
        values={{ stale_legacy_key: "must-be-dropped" }}
        editable
        sites={[]}
        downloaders={[]}
        onSave={async (values) => {
          saves.push({ values });
        }}
      />,
    );

    // 4.3a: Missing required profile must fail
    fireEvent.click(screen.getByRole("button", { name: "保存配置" }));
    assert.match((await screen.findByRole("alert")).textContent ?? "", /profile/);
    assert.equal(saves.length, 0);

    fireEvent.change(screen.getByLabelText("Profile"), { target: { value: "standard" } });

    // 4.2: Array-of-objects rejects unknown properties and coerced/wrong JSON primitive types
    const rulesInput = screen.getByLabelText("Rules JSON");
    for (const badJson of [
      '[{"name": "r1", "unknown": 1}]',
      '[{"name": 123}]',
      '[{"name": "r1", "enabled": "yes"}]',
      '[{"name": "r1", "prio": true}]',
      '[{"name": "r1", "prio": []}]',
    ]) {
      fireEvent.change(rulesInput, { target: { value: badJson } });
      fireEvent.click(screen.getByRole("button", { name: "保存配置" }));
      assert.ok(await screen.findByRole("alert"), `expected alert for ${badJson}`);
      assert.equal(saves.length, 0);
    }
    fireEvent.change(rulesInput, {
      target: { value: '[{"name": "r1", "enabled": true, "prio": 2}]' },
    });

    // 4.1: Type & clear optional `webhook` (pattern), clear `prefix` (minLength + default), clear `qualities` (minItems + default)
    fireEvent.change(screen.getByLabelText("Webhook URL"), { target: { value: "bad" } });
    fireEvent.change(screen.getByLabelText("Webhook URL"), { target: { value: "" } });
    fireEvent.change(screen.getByLabelText("Tag Prefix"), { target: { value: "" } });
    fireEvent.change(screen.getByLabelText("Qualities"), { target: { value: "" } });

    // `nested_opt` is omitted, so `nested_opt.token` is NOT required unless `nested_opt` is populated
    fireEvent.click(screen.getByRole("button", { name: "保存配置" }));
    await waitFor(() => assert.equal(saves.length, 1));
    assert.deepEqual(saves[0].values, {
      profile: "standard",
      rules: [{ name: "r1", enabled: true, prio: 2 }],
    });
  } finally {
    cleanup();
  }
});
