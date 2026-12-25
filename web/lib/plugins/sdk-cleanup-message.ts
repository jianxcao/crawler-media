function isControlOrBidiCode(code: number): boolean {
  return (
    code <= 0x1f ||
    (code >= 0x7f && code <= 0x9f) ||
    code === 0x200e ||
    code === 0x200f ||
    code === 0x2028 ||
    code === 0x2029 ||
    (code >= 0x202a && code <= 0x202e) ||
    (code >= 0x2066 && code <= 0x2069)
  );
}

export function escapeControlChars(value: string): string {
  let out = "";
  for (let i = 0; i < value.length; i += 1) {
    const ch = value[i];
    if (ch === "\\") {
      out += "\\\\";
      continue;
    }
    const code = ch.charCodeAt(0);
    if (!isControlOrBidiCode(code)) {
      out += ch;
      continue;
    }
    switch (ch) {
      case "\n":
        out += "\\n";
        break;
      case "\r":
        out += "\\r";
        break;
      case "\t":
        out += "\\t";
        break;
      default:
        out += `\\u${code.toString(16).padStart(4, "0")}`;
        break;
    }
  }
  return out;
}

export function cleanupPreviewMessage(
  paths: readonly string[],
  retainedBytes: number,
): string {
  const safeBytes = Number.isFinite(retainedBytes) && retainedBytes >= 0 ? retainedBytes : 0;
  const lines = paths.map((path, index) => `${index + 1}. ${escapeControlChars(path)}`);
  return `将永久删除 ${paths.length} 个路径（释放 ${safeBytes} B）：\n${lines.join("\n")}`;
}

export interface CleanupPreviewValidationInput {
  plan_handle?: string | null;
  revision?: number | string | null;
  confirmation_token?: string | null;
  tasks?: ReadonlyArray<{ paths?: ReadonlyArray<string> | null }> | null;
}

export function extractValidCleanupPreviewPaths(
  preview: CleanupPreviewValidationInput,
  expectedPlanHandle: string,
): string[] | null {
  if (
    !preview.plan_handle ||
    preview.plan_handle !== expectedPlanHandle ||
    !preview.confirmation_token ||
    preview.revision === undefined ||
    preview.revision === null
  ) {
    return null;
  }
  const paths = (preview.tasks ?? []).flatMap((task) => task.paths ?? []);
  if (paths.length === 0 || paths.some((path) => typeof path !== "string" || path.trim() === "")) {
    return null;
  }
  return paths;
}

export function shouldResetPendingAfterPreviewError(err: unknown): boolean {
  const sdkErr = err as { code?: string; httpStatus?: number } | null;
  return (
    sdkErr?.code === "stale-handle" ||
    sdkErr?.code === "revision-conflict" ||
    sdkErr?.httpStatus === 404 ||
    sdkErr?.httpStatus === 409
  );
}
