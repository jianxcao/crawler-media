/**
 * Structured parser for host-captured process plugin log lines.
 * Handles both clean lines (no host prefix) and legacy lines prefixed with
 * `{unix_ms} [stdout] ` or `{unix_ms} [stderr] `.
 */

export type ProcessLogLevel = "ERROR" | "WARN" | "INFO" | "DEBUG" | "TRACE";

export interface ParsedLogField {
  key: string;
  value: string;
}

export interface ParsedLogLine {
  raw: string;
  stream: "stdout" | "stderr";
  timestamp: string | null;
  localTime: string | null;
  level: ProcessLogLevel | null;
  message: string;
  fields: ParsedLogField[];
}

// eslint-disable-next-line no-control-regex
const ANSI_RE = /\x1b\[[0-9;]*m/g;
const LEGACY_PREFIX_RE = /^\d{1,16}\s+\[(stdout|stderr)\]\s+/;
const STDERR_PREFIX_RE = /^\[(stderr)\]\s+/;
const ISO_TS_RE = /^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z)\s+/;
const LEVEL_RE = /^(ERROR|WARN|INFO|DEBUG|TRACE)\s+/;

// Matches trailing/inline `key=value` pairs where value may be quoted `"..."`,
// parenthesized like `Unix("...")`, or a bare non-whitespace token.
const KV_TOKEN_RE = /([a-zA-Z_][a-zA-Z0-9_.-]*)=("(?:\\.|[^"\\])*"|[A-Za-z_][A-Za-z0-9_]*\([^)]*\)|[^\s]+)/g;

function pad2(n: number): string {
  return String(n).padStart(2, "0");
}

function formatLocalTime(iso: string): string {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  return `${pad2(d.getMonth() + 1)}-${pad2(d.getDate())} ${pad2(d.getHours())}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}`;
}

function unquote(value: string): string {
  if (value.length >= 2 && value.startsWith('"') && value.endsWith('"')) {
    return value.slice(1, -1).replace(/\\"/g, '"').replace(/\\\\/g, "\\");
  }
  return value;
}

export function parseProcessLogLine(raw: string): ParsedLogLine {
  let rest = raw.replace(ANSI_RE, "");
  let stream: "stdout" | "stderr" = "stdout";

  const legacy = LEGACY_PREFIX_RE.exec(rest);
  if (legacy) {
    stream = legacy[1] === "stderr" ? "stderr" : "stdout";
    rest = rest.slice(legacy[0].length);
  } else {
    const stderrMatch = STDERR_PREFIX_RE.exec(rest);
    if (stderrMatch) {
      stream = "stderr";
      rest = rest.slice(stderrMatch[0].length);
    }
  }

  let timestamp: string | null = null;
  let localTime: string | null = null;
  const tsMatch = ISO_TS_RE.exec(rest);
  if (tsMatch) {
    timestamp = tsMatch[1];
    localTime = formatLocalTime(tsMatch[1]);
    rest = rest.slice(tsMatch[0].length);
  }

  let level: ProcessLogLevel | null = null;
  const levelMatch = LEVEL_RE.exec(rest);
  if (levelMatch) {
    level = levelMatch[1] as ProcessLogLevel;
    rest = rest.slice(levelMatch[0].length);
  }

  const fields: ParsedLogField[] = [];
  const msgParts: string[] = [];
  let lastIndex = 0;
  KV_TOKEN_RE.lastIndex = 0;

  let m: RegExpExecArray | null;
  while ((m = KV_TOKEN_RE.exec(rest)) !== null) {
    // Only treat as a structured field when preceded by start-of-string or whitespace.
    const prev = m.index > 0 ? rest[m.index - 1] : " ";
    if (!/\s/.test(prev)) {
      continue;
    }
    const before = rest.slice(lastIndex, m.index).trim();
    if (before) msgParts.push(before);
    fields.push({ key: m[1], value: unquote(m[2]) });
    lastIndex = m.index + m[0].length;
  }

  const tail = rest.slice(lastIndex).trim();
  if (tail) msgParts.push(tail);

  const message = msgParts.join(" ").trim() || (fields.length === 0 ? rest.trim() : "");

  return {
    raw,
    stream,
    timestamp,
    localTime,
    level,
    message,
    fields,
  };
}
