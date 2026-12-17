"use client";

import { useToast } from "@/components/feedback";
import type {
  FingerprintQueueStatus,
  ProbeQueueStatus,
} from "@/lib/api/probe";
import type {
  FingerprintQueueController,
  ProbeQueueContextValue,
} from "@/lib/task-activity";

import { FingerprintQueueCard, fingerprintQueueCounts } from "./fingerprint-queue-card";
import { ProbeQueueCard } from "./probe-queue-card";

export function ProbeQueueCards({
  probeStatus,
  probeQueue,
  fingerprintStatus,
  fingerprintQueue,
}: {
  probeStatus: ProbeQueueStatus | null;
  probeQueue?: ProbeQueueContextValue;
  fingerprintStatus: FingerprintQueueStatus | null;
  fingerprintQueue?: FingerprintQueueController;
}) {
  const toast = useToast();
  const hasProbeCard =
    probeStatus != null && (probeStatus.total_pending > 0 || probeStatus.running_metadata > 0);
  const hasFingerprintCard =
    fingerprintStatus != null && fingerprintQueueCounts(fingerprintStatus).totalPending > 0;

  if (!hasProbeCard && !hasFingerprintCard) {
    return null;
  }

  async function handlePauseProbe() {
    if (!probeQueue) return;
    try {
      await probeQueue.pause();
      toast.success("后台批量媒体探测已暂停");
    } catch (caught) {
      toast.error((caught as Error).message || "暂停探测队列失败");
    }
  }

  async function handleResumeProbe() {
    if (!probeQueue) return;
    try {
      await probeQueue.resume();
      toast.success("已恢复后台媒体探测队列");
    } catch (caught) {
      toast.error((caught as Error).message || "继续执行探测失败");
    }
  }

  async function handleCancelProbe(libraryId?: string) {
    if (!probeQueue) return;
    try {
      const receipt = await probeQueue.cancel(libraryId);
      toast.success(
        `已清空媒体信息待探测队列（取消 ${receipt.cancelled_units} 项，清理 ${receipt.cleared_obligations} 条待办）`,
      );
    } catch (caught) {
      toast.error((caught as Error).message || "清空探测队列失败");
    }
  }

  async function handlePauseFingerprint() {
    if (!fingerprintQueue) return;
    try {
      await fingerprintQueue.pause();
      toast.success("后台片头片尾探测队列已暂停");
    } catch (caught) {
      toast.error((caught as Error).message || "暂停片头片尾队列失败");
    }
  }

  async function handleResumeFingerprint() {
    if (!fingerprintQueue) return;
    try {
      await fingerprintQueue.resume();
      toast.success("已恢复后台片头片尾探测队列");
    } catch (caught) {
      toast.error((caught as Error).message || "继续执行片头片尾探测失败");
    }
  }

  async function handleCancelFingerprint(libraryId?: string) {
    if (!fingerprintQueue) return;
    try {
      const receipt = await fingerprintQueue.cancel(libraryId);
      toast.success(`已清空片头片尾队列（取消 ${receipt.cancelled_units} 项）`);
    } catch (caught) {
      toast.error((caught as Error).message || "清空片头片尾队列失败");
    }
  }

  return (
    <>
      {probeStatus && hasProbeCard && (
        <ProbeQueueCard
          status={probeStatus}
          busyAction={probeQueue?.busyAction ?? null}
          onPause={() => void handlePauseProbe()}
          onResume={() => void handleResumeProbe()}
          onCancel={(libraryId) => void handleCancelProbe(libraryId)}
        />
      )}
      {fingerprintStatus && hasFingerprintCard && (
        <FingerprintQueueCard
          status={fingerprintStatus}
          busyAction={fingerprintQueue?.busyAction ?? null}
          onPause={() => void handlePauseFingerprint()}
          onResume={() => void handleResumeFingerprint()}
          onCancel={(libraryId) => void handleCancelFingerprint(libraryId)}
        />
      )}
    </>
  );
}
