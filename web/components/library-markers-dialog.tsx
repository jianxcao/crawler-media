import { useRef, useState } from "react";

import { Modal } from "@/components/modal";
import {
  refreshLibraryMarkers,
  type MarkersRefreshMode,
  type MarkersRefreshReceipt,
  type MediaLibrary,
} from "@/lib/api/libraries";

const MODES = [
  {
    value: "missing",
    label: "只探测缺少片头片尾的剧集",
    description: "跳过已识别片头片尾的季，复用已有有效声纹，保留手工锁定的时间点。",
  },
  {
    value: "force",
    label: "强制全部重新探测",
    description: "重新采集本库全部剧集的音频声纹并重算片头片尾；新结果生成前保留原有标记。",
  },
] as const;

export function LibraryMarkersDialog({
  library,
  onClose,
  onSubmitted,
}: {
  library: Pick<MediaLibrary, "id" | "name">;
  onClose: () => void;
  onSubmitted: (receipt: MarkersRefreshReceipt) => void;
}) {
  const [mode, setMode] = useState<MarkersRefreshMode>("missing");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const submitting = useRef(false);
  const close = () => {
    if (!submitting.current) onClose();
  };
  const submit = async () => {
    if (submitting.current) return;
    submitting.current = true;
    setBusy(true);
    setError(null);
    try {
      const receipt = await refreshLibraryMarkers(library.id, mode);
      onSubmitted(receipt);
      onClose();
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "片头片尾探测提交失败，请重试");
    } finally {
      submitting.current = false;
      setBusy(false);
    }
  };

  return (
    <Modal open onClose={close} label={`片头片尾探测 · ${library.name}`}>
      <div className="p-5">
        <h2 className="text-title font-bold text-white">探测片头片尾</h2>
        <p className="mt-2 text-sub leading-6 text-[var(--text-muted)]">
          为「{library.name}」提交独立的片头片尾声纹探测与同季比对任务，选择本次探测范围：
        </p>
        <fieldset disabled={busy} className="mt-4 space-y-2">
          <legend className="sr-only">探测范围</legend>
          {MODES.map((option) => (
            <label
              key={option.value}
              className="flex cursor-pointer items-start gap-3 rounded-xl border border-white/10 p-3 has-[:checked]:border-[var(--accent)] has-[:checked]:bg-white/5"
            >
              <input
                type="radio"
                name="markers-mode"
                value={option.value}
                checked={mode === option.value}
                onChange={() => setMode(option.value)}
                className="mt-1 accent-[var(--accent)]"
              />
              <span>
                <span className="block text-ui font-medium text-white">{option.label}</span>
                <span className="mt-1 block text-sub leading-6 text-[var(--text-muted)]">
                  {option.description}
                </span>
              </span>
            </label>
          ))}
        </fieldset>
        <p className="mt-3 text-sub leading-6 text-[var(--text-muted)]">
          即使本库关闭了自动片头片尾开关，手动提交也会强制进入独立片头片尾队列执行；与媒体信息探测队列完全独立，仅受底层「暂停 STRM 后台读取」限制。
        </p>
        {error && (
          <p role="alert" className="mt-3 text-sub text-[var(--danger)]">
            {error}
          </p>
        )}
        <div className="mt-5 flex justify-end gap-2">
          <button
            type="button"
            disabled={busy}
            onClick={close}
            className="btn-glass px-4 py-2 text-ui font-medium disabled:opacity-40"
          >
            取消
          </button>
          <button
            type="button"
            disabled={busy}
            onClick={() => void submit()}
            className="btn-accent rounded-full px-4 py-2 text-ui font-semibold disabled:opacity-40"
          >
            {busy ? "正在提交…" : "开始探测"}
          </button>
        </div>
      </div>
    </Modal>
  );
}
