import { getVersion } from "./app";

export interface Update {
  version: string;
  currentVersion: string;
  body?: string;
  date?: string;
  releaseUrl?: string;
}

interface UpdateCheckResponse {
  currentVersion?: string;
  latestVersion?: string | null;
  available?: boolean;
  notes?: string | null;
  publishedAt?: string | null;
  releaseUrl?: string | null;
}

/**
 * Web 版不能自更新，但会向服务器查询最新发布版本。
 * 服务器端 `/api/update/check` 查询 GitHub/Gitee 最新 release 并缓存 5 分钟。
 */
export async function check(): Promise<Update | null> {
  const response = await fetch("/api/update/check", {
    credentials: "same-origin",
  });
  if (!response.ok) {
    let message = `检查更新失败 (HTTP ${response.status})`;
    try {
      const data = (await response.json()) as {
        error?: { message?: string };
      };
      if (data?.error?.message) message = data.error.message;
    } catch {
      /* 非 JSON 响应 */
    }
    throw new Error(message);
  }
  const data = (await response.json()) as UpdateCheckResponse;
  if (!data.available || !data.latestVersion) return null;
  return {
    version: data.latestVersion,
    currentVersion: data.currentVersion || (await getVersion()),
    body: data.notes ?? undefined,
    date: data.publishedAt ?? undefined,
    releaseUrl: data.releaseUrl ?? undefined,
  };
}
