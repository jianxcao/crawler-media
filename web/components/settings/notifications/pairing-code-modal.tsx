"use client";

import { useCallback, useEffect, useRef, useState } from "react";

import { useToast } from "@/components/feedback";
import { CopyIcon, RefreshIcon, TrashIcon, XIcon } from "@/components/icons";
import { Modal } from "@/components/modal";
import {
  type NotificationBinding,
  type NotificationChannel,
  type PairingCodeView,
  deleteChannelBinding,
  issuePairingCode,
  listChannelBindings,
} from "@/lib/api/notifications";

export interface PairingCodeModalProps {
  open: boolean;
  channel: NotificationChannel | null;
  supportsPairing?: boolean;
  onClose: () => void;
  onChanged: () => void;
}

function formatCountdown(remainingMs: number): string {
  const secs = Math.max(0, Math.floor(remainingMs / 1000));
  const mm = String(Math.floor(secs / 60)).padStart(2, "0");
  const ss = String(secs % 60).padStart(2, "0");
  return `${mm}:${ss}`;
}

export function PairingCodeModal({
  open,
  channel,
  supportsPairing: supportsPairingProp,
  onClose,
  onChanged,
}: PairingCodeModalProps) {
  const toast = useToast();
  const [pairing, setPairing] = useState<PairingCodeView | null>(null);
  const [bindings, setBindings] = useState<NotificationBinding[]>([]);
  const [busy, setBusy] = useState(false);
  const [nowMs, setNowMs] = useState(() => Date.now());
  const [error, setError] = useState("");
  const openGenRef = useRef(0);
  const prevBindingsCountRef = useRef<number | null>(null);
  const onChangedRef = useRef(onChanged);
  const toastRef = useRef(toast);

  useEffect(() => {
    onChangedRef.current = onChanged;
  }, [onChanged]);

  useEffect(() => {
    toastRef.current = toast;
  }, [toast]);

  const supportsPairing =
    supportsPairingProp ??
    Boolean(channel && (channel.kind === "telegram" || channel.kind === "wecom_bot"));

  const loadBindings = useCallback(async (channelId: string, gen: number) => {
    try {
      const list = await listChannelBindings(channelId);
      if (openGenRef.current !== gen) return;
      prevBindingsCountRef.current = list.length;
      setBindings(list);
    } catch (err) {
      if (openGenRef.current !== gen) return;
      setError((err as Error).message || "读取绑定列表失败");
    }
  }, []);

  const generateCode = useCallback(async (channelId: string, gen: number) => {
    setBusy(true);
    setError("");
    try {
      const view = await issuePairingCode(channelId);
      if (openGenRef.current !== gen) return;
      setPairing(view);
      setNowMs(Date.now());
    } catch (err) {
      if (openGenRef.current !== gen) return;
      setError((err as Error).message || "生成配对码失败");
    } finally {
      if (openGenRef.current === gen) setBusy(false);
    }
  }, []);

  useEffect(() => {
    const gen = openGenRef.current + 1;
    openGenRef.current = gen;
    prevBindingsCountRef.current = null;
    if (open && channel) {
      void loadBindings(channel.id, gen);
      if (supportsPairing) {
        void generateCode(channel.id, gen);
      } else {
        setPairing(null);
      }
    } else {
      setBusy(false);
      setPairing(null);
      setBindings([]);
      setError("");
    }
    return () => {
      openGenRef.current += 1;
    };
  }, [open, channel, supportsPairing, loadBindings, generateCode]);

  const channelId = channel?.id ?? null;

  useEffect(() => {
    if (!open) return;
    const ticker = setInterval(() => {
      setNowMs(Date.now());
    }, 1000);
    return () => clearInterval(ticker);
  }, [open]);

  useEffect(() => {
    if (!open || !channelId) return;
    const gen = openGenRef.current;
    const poll = setInterval(() => {
      if (openGenRef.current !== gen) return;
      void listChannelBindings(channelId)
        .then((list) => {
          if (openGenRef.current !== gen) return;
          const prevCount = prevBindingsCountRef.current;
          prevBindingsCountRef.current = list.length;
          setBindings(list);
          if (prevCount !== null && list.length !== prevCount) {
            onChangedRef.current();
            if (list.length > prevCount) {
              toastRef.current.success("已检测到新的账号绑定");
            }
          }
        })
        .catch(() => {
          /* ignore transient poll error */
        });
    }, 3000);
    return () => clearInterval(poll);
  }, [open, channelId]);

  const handleCopy = async () => {
    if (!pairing) return;
    try {
      await navigator.clipboard.writeText(pairing.code);
      toastRef.current.success("配对码已复制");
    } catch {
      toastRef.current.info(`配对码：${pairing.code}`);
    }
  };

  const handleDeleteBinding = async (bindingId: string) => {
    if (!channel) return;
    const gen = openGenRef.current;
    try {
      await deleteChannelBinding(channel.id, bindingId);
      if (openGenRef.current !== gen) return;
      setBindings((prev) => {
        const next = prev.filter((item) => item.id !== bindingId);
        prevBindingsCountRef.current = next.length;
        return next;
      });
      onChangedRef.current();
      toastRef.current.success("已解除绑定");
    } catch (err) {
      if (openGenRef.current !== gen) return;
      toastRef.current.error((err as Error).message || "解除绑定失败");
    }
  };

  const remainingMs = pairing ? pairing.expires_at_ms - nowMs : 0;
  const instruction =
    channel?.kind === "telegram"
      ? `请在 Telegram 向该机器人发送 /pair ${pairing?.code ?? "XXXXXX"} 或直接发送 6 位数字配对码。`
      : channel?.kind === "wecom_bot"
        ? `请在企业微信与智能机器人的会话中发送 ${pairing?.code ?? "XXXXXX"} 完成绑定。`
        : "请在对应平台向机器人发送配对码完成绑定。";

  return (
    <Modal open={open} onClose={onClose} label="配对与账号绑定" width="lg">
      <div className="flex items-center justify-between border-b border-white/[0.08] px-6 py-4">
        <div>
          <h2 className="text-body font-semibold text-[var(--text)]">
            配对与绑定{channel ? ` · ${channel.name}` : ""}
          </h2>
          <p className="mt-0.5 text-caption text-[var(--text-muted)]">
            管理可接收通知和执行交互指令的平台账号
          </p>
        </div>
        <button
          type="button"
          aria-label="关闭弹窗"
          onClick={onClose}
          className="rounded-lg p-1.5 text-[var(--text-muted)] transition hover:bg-white/10 hover:text-white"
        >
          <XIcon className="size-4" />
        </button>
      </div>

      <div className="min-h-0 flex-1 space-y-5 overflow-y-auto px-6 py-5">
        {supportsPairing && channel && (
          <section className="rounded-2xl border border-white/[0.08] bg-white/[0.03] p-4 text-center">
            <p className="text-caption text-[var(--text-muted)]">{instruction}</p>
            {pairing ? (
              <div className="mt-3 flex flex-col items-center gap-3">
                <div className="font-mono text-3xl font-semibold tracking-[0.28em] text-[var(--text)]">
                  {pairing.code}
                </div>
                <p className="text-caption text-[var(--text-faint)]">
                  {remainingMs > 0
                    ? `剩余有效期 ${formatCountdown(remainingMs)}（最多尝试 ${pairing.max_attempts} 次）`
                    : "配对码已过期，请重新生成"}
                </p>
                <div className="flex items-center gap-2">
                  <button
                    type="button"
                    onClick={() => void handleCopy()}
                    className="btn-glass btn-glass--muted px-3.5 py-1.5 text-caption font-medium"
                  >
                    <CopyIcon className="size-3.5" />
                    <span>复制配对码</span>
                  </button>
                  <button
                    type="button"
                    disabled={busy}
                    onClick={() => void generateCode(channel.id, openGenRef.current)}
                    className="btn-glass btn-glass--muted px-3.5 py-1.5 text-caption font-medium"
                  >
                    <RefreshIcon className="size-3.5" />
                    <span>重新生成</span>
                  </button>
                </div>
              </div>
            ) : (
              <button
                type="button"
                disabled={busy}
                onClick={() => void generateCode(channel.id, openGenRef.current)}
                className="btn-glass mt-3 px-4 py-1.5 text-caption font-medium"
              >
                {busy ? "生成中…" : "生成 6 位配对码"}
              </button>
            )}
          </section>
        )}

        {error && (
          <p role="alert" className="text-caption text-[var(--danger)]">
            {error}
          </p>
        )}

        <section className="space-y-2.5">
          <h3 className="text-caption font-semibold uppercase tracking-wide text-[var(--text-faint)]">
            已绑定账号（{bindings.length}）
          </h3>
          {bindings.length === 0 ? (
            <p className="rounded-xl border border-white/[0.06] bg-white/[0.02] px-4 py-5 text-center text-caption text-[var(--text-faint)]">
              暂无绑定记录
            </p>
          ) : (
            <div className="divide-y divide-white/[0.06] rounded-xl border border-white/[0.08] bg-white/[0.02]">
              {bindings.map((binding) => (
                <div
                  key={binding.id}
                  className="flex items-center justify-between gap-3 px-4 py-3"
                >
                  <div className="min-w-0">
                    <p className="truncate text-ui font-medium text-[var(--text)]">
                      {binding.display_name || binding.platform_user_id}
                    </p>
                    <p className="truncate font-mono text-[11px] text-[var(--text-faint)]">
                      user: {binding.platform_user_id} · chat: {binding.platform_chat_id}
                    </p>
                  </div>
                  <button
                    type="button"
                    onClick={() => void handleDeleteBinding(binding.id)}
                    className="btn-glass btn-glass--danger shrink-0 px-2.5 py-1 text-caption"
                  >
                    <TrashIcon className="size-3.5" />
                    <span>解绑</span>
                  </button>
                </div>
              ))}
            </div>
          )}
        </section>
      </div>

      <div className="flex justify-end border-t border-white/[0.08] px-6 py-3.5">
        <button
          type="button"
          onClick={onClose}
          className="btn-glass btn-glass--muted px-4 py-2 text-ui font-medium"
        >
          关闭
        </button>
      </div>
    </Modal>
  );
}
