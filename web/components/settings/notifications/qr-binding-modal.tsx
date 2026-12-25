"use client";

import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { CheckIcon, RefreshIcon, XIcon } from "@/components/icons";
import { Modal } from "@/components/modal";
import {
  type BindingFlowSnapshot,
  getWeixinQrFlow,
  startWeixinQrFlow,
  submitWeixinQrFlowInput,
} from "@/lib/api/notifications";

import { renderQrSvg } from "./qr-svg";

const TERMINAL_STATUSES = new Set(["confirmed", "already_bound", "expired", "failed"]);

export interface QrBindingModalProps {
  open: boolean;
  onClose: () => void;
  onBound: () => void;
}

export function QrBindingModal({ open, onClose, onBound }: QrBindingModalProps) {
  const [snapshot, setSnapshot] = useState<BindingFlowSnapshot | null>(null);
  const [starting, setStarting] = useState(false);
  const [error, setError] = useState("");
  const [pollStoppedError, setPollStoppedError] = useState(false);
  const [verifyCode, setVerifyCode] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const openGenRef = useRef(0);
  const onBoundRef = useRef(onBound);

  useEffect(() => {
    onBoundRef.current = onBound;
  }, [onBound]);

  const stopPolling = useCallback(() => {
    if (timerRef.current) {
      clearTimeout(timerRef.current);
      timerRef.current = null;
    }
  }, []);

  const beginFlow = useCallback(async (gen: number) => {
    stopPolling();
    setStarting(true);
    setError("");
    setPollStoppedError(false);
    setVerifyCode("");
    setSnapshot(null);
    try {
      const snap = await startWeixinQrFlow({ kind: "weixin_ilink" });
      if (openGenRef.current !== gen) return;
      setSnapshot(snap);
    } catch (err) {
      if (openGenRef.current !== gen) return;
      setError((err as Error).message || "发起扫码流程失败");
    } finally {
      if (openGenRef.current === gen) setStarting(false);
    }
  }, [stopPolling]);

  useEffect(() => {
    const gen = openGenRef.current + 1;
    openGenRef.current = gen;
    if (open) {
      void beginFlow(gen);
    } else {
      stopPolling();
      setStarting(false);
      setSubmitting(false);
      setSnapshot(null);
      setError("");
      setPollStoppedError(false);
      setVerifyCode("");
    }
    return () => {
      openGenRef.current += 1;
      stopPolling();
    };
  }, [open, beginFlow, stopPolling]);

  const flowId = snapshot?.flow_id ?? null;
  const flowStatus = snapshot?.status ?? null;

  useEffect(() => {
    if (!open || !flowId || !flowStatus || TERMINAL_STATUSES.has(flowStatus)) {
      stopPolling();
      return;
    }
    const gen = openGenRef.current;
    const MAX_TRANSIENT_FAILURES = 3;
    let cancelled = false;
    let failures = 0;

    const scheduleNext = () => {
      if (cancelled || openGenRef.current !== gen) return;
      timerRef.current = setTimeout(tick, 1500);
    };

    const tick = () => {
      timerRef.current = null;
      void getWeixinQrFlow(flowId)
        .then((next) => {
          if (cancelled || openGenRef.current !== gen) return;
          failures = 0;
          setError("");
          setPollStoppedError(false);
          setSnapshot(next);
          if (next.status === "confirmed" || next.status === "already_bound") {
            stopPolling();
            onBoundRef.current();
          } else if (TERMINAL_STATUSES.has(next.status)) {
            stopPolling();
          } else {
            scheduleNext();
          }
        })
        .catch((err: unknown) => {
          if (cancelled || openGenRef.current !== gen) return;
          failures += 1;
          if (failures >= MAX_TRANSIENT_FAILURES) {
            setError((err as Error).message || "查询扫码状态失败");
            setPollStoppedError(true);
            stopPolling();
            return;
          }
          scheduleNext();
        });
    };

    scheduleNext();
    return () => {
      cancelled = true;
      stopPolling();
    };
  }, [open, flowId, flowStatus, stopPolling]);

  const qrRender = useMemo<{ svg: string | null; failed: boolean }>(() => {
    if (!snapshot?.qr_content) return { svg: null, failed: false };
    try {
      return { svg: renderQrSvg(snapshot.qr_content), failed: false };
    } catch {
      return { svg: null, failed: true };
    }
  }, [snapshot?.qr_content]);

  const handleSubmitCode = async () => {
    if (!snapshot || !verifyCode.trim() || submitting) return;
    const gen = openGenRef.current;
    setSubmitting(true);
    setError("");
    try {
      const next = await submitWeixinQrFlowInput(snapshot.flow_id, verifyCode.trim());
      if (openGenRef.current !== gen) return;
      setSnapshot(next);
      setVerifyCode("");
    } catch (err) {
      if (openGenRef.current !== gen) return;
      setError((err as Error).message || "提交验证数字失败");
    } finally {
      if (openGenRef.current === gen) setSubmitting(false);
    }
  };

  const handleRetry = () => {
    const gen = openGenRef.current + 1;
    openGenRef.current = gen;
    void beginFlow(gen);
  };

  const isConfirmed = snapshot?.status === "confirmed" || snapshot?.status === "already_bound";
  const isExpiredOrFailed = snapshot?.status === "expired" || snapshot?.status === "failed";

  return (
    <Modal open={open} onClose={onClose} label="扫码绑定个人微信" width="md">
      <div className="flex items-center justify-between border-b border-white/[0.08] px-6 py-4">
        <h2 className="text-body font-semibold text-[var(--text)]">扫码绑定个人微信（iLink）</h2>
        <button
          type="button"
          aria-label="关闭弹窗"
          onClick={onClose}
          className="rounded-lg p-1.5 text-[var(--text-muted)] transition hover:bg-white/10 hover:text-white"
        >
          <XIcon className="size-4" />
        </button>
      </div>

      <div className="space-y-4 px-6 py-6 text-center">
        {starting && (
          <p className="py-10 text-ui text-[var(--text-muted)]">正在获取微信登录二维码…</p>
        )}

        {!starting && snapshot && !isConfirmed && qrRender.svg && (
          <div className="mx-auto inline-block overflow-hidden rounded-2xl border border-white/15 bg-white p-2 shadow-lg">
            <div
              className="size-56"
              dangerouslySetInnerHTML={{ __html: qrRender.svg }}
            />
          </div>
        )}

        {!starting && snapshot && !isConfirmed && qrRender.failed && (
          <p
            role="alert"
            className="rounded-xl border border-rose-400/25 bg-rose-500/10 px-3.5 py-2.5 text-caption text-rose-200"
          >
            二维码生成失败，请点击下方按钮重新获取。
          </p>
        )}

        {!starting && isConfirmed && (
          <div className="mx-auto flex size-14 items-center justify-center rounded-full bg-[var(--ok)]/15 text-[var(--ok)]">
            <CheckIcon className="size-7" />
          </div>
        )}

        {snapshot && (
          <div className="space-y-1.5">
            <p className="text-ui font-medium text-[var(--text)]">{snapshot.message}</p>
            {isConfirmed && (
              <p className="rounded-xl border border-emerald-400/25 bg-emerald-500/10 px-3.5 py-2.5 text-caption leading-5 text-emerald-200">
                请先在手机微信向机器人发送任意一条消息激活会话，激活后即可收到通知推送。
              </p>
            )}
          </div>
        )}

        {snapshot?.status === "need_input" && (
          <div className="space-y-2 pt-2">
            <p className="text-caption text-[var(--text-muted)]">
              {snapshot.input_label ?? "请输入手机微信上显示的验证数字"}
            </p>
            <div className="flex items-center justify-center gap-2">
              <input
                type="text"
                inputMode="numeric"
                value={verifyCode}
                onChange={(e) => setVerifyCode(e.target.value)}
                placeholder="输入验证数字"
                className="w-40 rounded-xl border border-white/[0.12] bg-white/[0.06] px-3 py-2 text-center text-ui text-[var(--text)] outline-none focus:border-[var(--accent)]/60"
              />
              <button
                type="button"
                disabled={submitting || !verifyCode.trim()}
                onClick={() => void handleSubmitCode()}
                className="btn-glass px-4 py-2 text-ui font-medium"
              >
                {submitting ? "提交中…" : "确认"}
              </button>
            </div>
          </div>
        )}

        {error && (
          <p role="alert" className="text-caption text-[var(--danger)]">
            {error}
          </p>
        )}

        {(isExpiredOrFailed || qrRender.failed || (!starting && Boolean(error) && (pollStoppedError || !snapshot))) && (
          <button
            type="button"
            onClick={handleRetry}
            className="btn-glass btn-glass--muted mx-auto px-4 py-2 text-ui font-medium"
          >
            <RefreshIcon className="size-4" />
            <span>重新获取二维码</span>
          </button>
        )}
      </div>

      <div className="flex justify-end border-t border-white/[0.08] px-6 py-3.5">
        <button
          type="button"
          onClick={onClose}
          className="btn-glass btn-glass--muted px-4 py-2 text-ui font-medium"
        >
          {isConfirmed ? "完成" : "关闭"}
        </button>
      </div>
    </Modal>
  );
}
