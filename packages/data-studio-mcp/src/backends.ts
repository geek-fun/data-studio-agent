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

export const createBackendClient = (info: BackendInfo): BackendClient => {
  const cfg = getBackendConfig(info.name);
  const disallowRedirects = Boolean(info.accessToken || cfg.requiresAuthToken);
  const headers = () => ({
    'Content-Type': 'application/json',
    ...identityHeaders(),
    ...(info.accessToken ? { Authorization: `Bearer ${info.accessToken}` } : {}),
  });
  return {
    get name() {
      return info.name;
    },

    get baseUrl() {
      return info.baseUrl;
    },

    async listTools(): Promise<BridgeCatalog> {
      const res = await fetch(`${info.baseUrl}/tools`, {
        method: 'POST',
        headers: headers(),
        ...(disallowRedirects ? { redirect: 'error' as const } : {}),
        signal: AbortSignal.timeout(5_000),
      });

      if (!res.ok) {
        throw new BridgeHttpError(info.name, res.status, res.statusText);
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

      const res = await fetch(`${info.baseUrl}/invoke`, {
        method: 'POST',
        headers: headers(),
        ...(disallowRedirects ? { redirect: 'error' as const } : {}),
        body: JSON.stringify(body),
        signal: AbortSignal.timeout(cfg.invokeTimeoutMs),
      });

      return (await res.json()) as InvokeResult;
    },
  };
};

/** Any HTTP response (even 404) proves the port is listening — guards against stale port files. */
export const probeBackend = async (info: BackendInfo): Promise<boolean> => {
  const cfg = getBackendConfig(info.name);
  try {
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
