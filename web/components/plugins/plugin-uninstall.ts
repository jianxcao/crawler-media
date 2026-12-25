import type { ConfirmOptions } from "@/components/feedback";

export function uninstallPrompt(name: string) {
  return {
    title: `卸载插件「${name}」？`,
    description: "插件版本、授权、定时任务和配置将被删除。仅想暂停使用时，请选择停用。",
    confirmLabel: "卸载",
    tone: "danger",
    checkbox: {
      label: "同时删除插件私有数据",
      description: "一并清除插件保存的 KV、文件数据、配额和操作私有数据。",
    },
  } satisfies ConfirmOptions & { checkbox: NonNullable<ConfirmOptions["checkbox"]> };
}
