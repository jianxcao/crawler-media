import { request } from "@/lib/http";

interface ApiEnvelope<T> {
  ok: boolean;
  code: string;
  message: string;
  data: T;
}

async function unwrap<T>(promise: Promise<ApiEnvelope<T>>): Promise<T> {
  return (await promise).data;
}

export interface SubscriptionSettings {
  auto_delete_completed: boolean;
}

export interface CleanupCompletedSubscriptionsReceipt {
  deleted: number;
  deleted_ids: string[];
}

export function getSubscriptionSettings(): Promise<SubscriptionSettings> {
  return unwrap(request<ApiEnvelope<SubscriptionSettings>>("/subscriptions/settings"));
}

export function updateSubscriptionSettings(
  settings: SubscriptionSettings,
): Promise<SubscriptionSettings> {
  return unwrap(
    request<ApiEnvelope<SubscriptionSettings>>("/subscriptions/settings", {
      method: "PUT",
      body: JSON.stringify(settings),
    }),
  );
}

export function cleanupCompletedSubscriptions(): Promise<CleanupCompletedSubscriptionsReceipt> {
  return unwrap(
    request<ApiEnvelope<CleanupCompletedSubscriptionsReceipt>>(
      "/subscriptions/cleanup-completed",
      {
        method: "POST",
        body: JSON.stringify({}),
      },
    ),
  );
}
