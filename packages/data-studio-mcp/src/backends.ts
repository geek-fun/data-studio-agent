import { getBackendConfig, type BackendInfo } from './discovery.js';
import { identityHeaders } from './identity.js';

export class BridgeHttpError extends Error {
  readonly status: number;

  constructor(backendName: string, status: number, statusText: string) {
    super(`Backend ${backendName} returned HTTP ${status}: ${statusText}`);
    this.name = 'BridgeHttpError';
    this.status = status;
  }
}

export type BridgeToolDef = {
  name: string;
  description: string;
  inputSchema: object;
  metadata?: {
    riskLevel?: 'safe' | 'elevated' | 'destructive';
    requiredPermission?: string;
  };
};

export type InvokeResult = {
  status: number;
  data?: unknown;
  message?: string;
};

export type BridgeConnection = {
  id: unknown;
  name: string;
  type: string;
};

export type BridgeCatalog = {
  tools: BridgeToolDef[];
  connections: BridgeConnection[];
};

export type BackendClient = {
  readonly name: string;
  readonly baseUrl: string;
  listTools(): Promise<BridgeCatalog>;
  invokeTool(name: string, args: Record<string, unknown>): Promise<InvokeResult>;
};

export type BackendClientOptions = {
  refresh?: () => BackendInfo | null;
};

const parseInvokeResponse = async (res: Response): Promise<InvokeResult> => {
  try {
    return (await res.json()) as InvokeResult;
  } catch (err) {
    if (!res.ok) {
      return {
        status: res.status,
        message: res.statusText || `HTTP ${res.status}`,
      };
    }
    throw err;
  }
};

export const createBackendClient = (
  info: BackendInfo,
  options?: BackendClientOptions,
): BackendClient => {
  const cfg = getBackendConfig(info.name);
  let current = info;
  const disallowRedirects = (target: BackendInfo) =>
    Boolean(target.accessToken || cfg.requiresAuthToken);
  const headers = (target: BackendInfo) => ({
    'Content-Type': 'application/json',
    ...identityHeaders(),
    ...(target.accessToken ? { Authorization: `Bearer ${target.accessToken}` } : {}),
  });
  const sendInvoke = (target: BackendInfo, payload: string) =>
    fetch(`${target.baseUrl}/invoke`, {
      method: 'POST',
      headers: headers(target),
      ...(disallowRedirects(target) ? { redirect: 'error' as const } : {}),
      body: payload,
      signal: AbortSignal.timeout(cfg.invokeTimeoutMs),
    });
  return {
    get name() {
      return current.name;
    },

    get baseUrl() {
      return current.baseUrl;
    },

    async listTools(): Promise<BridgeCatalog> {
      const target = current;
      const res = await fetch(`${target.baseUrl}/tools`, {
        method: 'POST',
        headers: headers(target),
        ...(disallowRedirects(target) ? { redirect: 'error' as const } : {}),
        signal: AbortSignal.timeout(5_000),
      });

      if (!res.ok) {
        throw new BridgeHttpError(target.name, res.status, res.statusText);
      }

      const body = (await res.json()) as {
        tools: BridgeToolDef[];
        connections?: BridgeConnection[];
      };

      return { tools: body.tools ?? [], connections: body.connections ?? [] };
    },

    async invokeTool(name: string, args: Record<string, unknown>): Promise<InvokeResult> {
      // Bridge InvokeRequest requires connection_id at top level, not inside args.
      // Normalize to string: dockit connection ids are numbers, bridge expects string.
      const { connection_id, ...restArgs } = args;
      const body =
        connection_id === undefined
          ? { name, args: restArgs }
          : { name, args: restArgs, connection_id: String(connection_id) };
      const payload = JSON.stringify(body);

      const sent = current;
      let res = await sendInvoke(sent, payload);
      if (res.status === 401 && options?.refresh) {
        const beforeRefresh = current;
        const refreshed = options.refresh();
        if (
          refreshed?.name === sent.name &&
          refreshed.accessToken &&
          (refreshed.accessToken !== sent.accessToken || refreshed.baseUrl !== sent.baseUrl) &&
          (await probeBackend(refreshed))
        ) {
          if (current === beforeRefresh) current = refreshed;
          void res.body?.cancel().catch(() => {});
          res = await sendInvoke(refreshed, payload);
        }
      }

      return await parseInvokeResponse(res);
    },
  };
};

/** Verify the bridge identity before using an authenticated endpoint. */
export const probeBackend = async (info: BackendInfo): Promise<boolean> => {
  const cfg = getBackendConfig(info.name);
  try {
    if (info.portMismatch) return false;
    if (cfg.requiresAuthToken && !info.accessToken) return false;
    if (cfg.healthAppName) {
      const response = await fetch(`${info.baseUrl}/health`, {
        signal: AbortSignal.timeout(1_500),
        redirect: 'error',
      });
      if (!response.ok) return false;
      const body = (await response.json()) as { app?: string };
      return body.app === cfg.healthAppName;
    }
    await fetch(info.baseUrl, {
      headers: identityHeaders(),
      signal: AbortSignal.timeout(1_500),
    });
    return true;
  } catch {
    return false;
  }
};
