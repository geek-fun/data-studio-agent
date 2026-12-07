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
  const disallowRedirects = () => Boolean(current.accessToken || cfg.requiresAuthToken);
  const headers = () => ({
    'Content-Type': 'application/json',
    ...identityHeaders(),
    ...(current.accessToken ? { Authorization: `Bearer ${current.accessToken}` } : {}),
  });
  const sendInvoke = (payload: string) =>
    fetch(`${current.baseUrl}/invoke`, {
      method: 'POST',
      headers: headers(),
      ...(disallowRedirects() ? { redirect: 'error' as const } : {}),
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
      const res = await fetch(`${current.baseUrl}/tools`, {
        method: 'POST',
        headers: headers(),
        ...(disallowRedirects() ? { redirect: 'error' as const } : {}),
        signal: AbortSignal.timeout(5_000),
      });

      if (!res.ok) {
        throw new BridgeHttpError(current.name, res.status, res.statusText);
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

      let res = await sendInvoke(payload);
      if (res.status === 401 && options?.refresh) {
        const refreshed = options.refresh();
        if (
          refreshed &&
          !refreshed.portMismatch &&
          refreshed.accessToken &&
          (refreshed.accessToken !== current.accessToken || refreshed.baseUrl !== current.baseUrl)
        ) {
          current = refreshed;
          res = await sendInvoke(payload);
        }
      }

      return await parseInvokeResponse(res);
    },
  };
};

/** Any HTTP response (even 404) proves the port is listening — guards against stale port files. */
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
