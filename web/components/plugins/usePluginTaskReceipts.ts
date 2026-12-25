import { useEffect, useRef, useState } from "react";

import { listPluginTaskReceipts, type PluginTaskView, type TaskReceiptView } from "@/lib/api/plugins";

interface ReceiptPage {
  items: TaskReceiptView[];
  cursor: string | null;
  loading: boolean;
  error?: string;
}

const emptyPage: ReceiptPage = { items: [], cursor: null, loading: false };

export function usePluginTaskReceipts(pluginId: string) {
  const [pages, setPages] = useState<Record<string, ReceiptPage>>({});
  const inFlight = useRef(new Map<string, symbol>());
  useEffect(() => {
    const requests = inFlight.current;
    return () => requests.clear();
  }, []);

  async function load(task: PluginTaskView, older = false) {
    const id = task.binding_id;
    const previous = pages[id] ?? emptyPage;
    const cursor = older ? previous.cursor : null;
    if (older && (!cursor || inFlight.current.has(id))) return;
    const request = Symbol();
    inFlight.current.set(id, request);
    setPages((all) => ({ ...all, [id]: { ...previous, loading: true, error: undefined } }));
    try {
      const page = await listPluginTaskReceipts(pluginId, task.id, cursor);
      if (inFlight.current.get(id) !== request) return;
      if (!Array.isArray(page.items) || (page.next_cursor && (page.next_cursor === cursor || !page.items.length))) {
        throw new Error("插件任务回执列表不完整，请重试");
      }
      const entries = cursor ? [...previous.items, ...page.items] : page.items;
      const items = [...new Map(entries.map((item) => [item.operation_id, item])).values()];
      setPages((all) => ({ ...all, [id]: { items, cursor: page.next_cursor, loading: false } }));
    } catch (err) {
      if (inFlight.current.get(id) !== request) return;
      const error = err instanceof Error ? err.message : "加载任务回执失败";
      setPages((all) => ({ ...all, [id]: { ...previous, loading: false, error } }));
    } finally {
      if (inFlight.current.get(id) === request) inFlight.current.delete(id);
    }
  }

  return { pages, load };
}
