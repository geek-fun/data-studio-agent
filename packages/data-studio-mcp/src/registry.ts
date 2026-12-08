import { createBackendClient, probeBackend, type BackendClient } from './backends.js';
import { listConnections, type MergedConnection } from './connections.js';
import {
  discoverBackends,
  getBackendConfig,
  KNOWN_BACKENDS,
  launchHint,
  type BackendInfo,
  type BackendName,
} from './discovery.js';
import { buildToolCatalog, type CatalogFailure, type McpToolDef, type Route } from './tools.js';
import { SERVER_VERSION, type BackendStatus, type RegistrySnapshot } from './status.js';

export type BackendRegistryOptions = {
  readonly: boolean;
  pollIntervalMs?: number;
  discover?: () => readonly BackendInfo[];
  probe?: (info: BackendInfo) => Promise<boolean>;
};

export class BackendRegistry {
  private readonly readOnly: boolean;
  private readonly pollIntervalMs: number;
  private readonly discover: () => readonly BackendInfo[];
  private readonly probe: (info: BackendInfo) => Promise<boolean>;
  private readonly startedAt = Date.now();
  private timer: ReturnType<typeof setInterval> | null = null;
  private tools: readonly McpToolDef[] = [];
  private routeMap = new Map<string, Route>();
  private clients = new Map<string, BackendClient>();
  private statuses: readonly BackendStatus[] = [];
  private connections: Record<string, MergedConnection[]> = {};
  private signature = '';
  private connSignature = '';
  private refreshing = false;

  onToolsChanged: ((snapshot: RegistrySnapshot) => void) | null = null;

  constructor(options: BackendRegistryOptions) {
    this.readOnly = options.readonly;
    this.pollIntervalMs = options.pollIntervalMs ?? 10_000;
    this.discover = options.discover ?? discoverBackends;
    this.probe = options.probe ?? probeBackend;
  }

  async start(): Promise<RegistrySnapshot> {
    await this.refresh();
    this.timer = setInterval(() => {
      void this.refresh();
    }, this.pollIntervalMs);
    this.timer.unref();
    return this.snapshot();
  }

  stop(): void {
    if (this.timer) {
      clearInterval(this.timer);
      this.timer = null;
    }
  }

  snapshot(): RegistrySnapshot {
    return {
      tools: this.tools,
      routeMap: this.routeMap,
      clients: this.clients,
      statuses: this.statuses,
      connections: this.connections,
      version: SERVER_VERSION,
      uptimeSeconds: Math.floor((Date.now() - this.startedAt) / 1000),
      readOnly: this.readOnly,
    };
  }

  async refresh(): Promise<boolean> {
    if (this.refreshing) return false;
    this.refreshing = true;
    try {
      return await this.poll();
    } finally {
      this.refreshing = false;
    }
  }

  private async poll(): Promise<boolean> {
    const candidates = this.discover();
    const reachable = await this.probeAll(candidates);
    const connected = candidates.filter(c => reachable.has(c.name));
    const { tools, routeMap, failedBackends } = await buildToolCatalog(connected);
    const active = connected.filter(b => !failedBackends.has(b.name));

    this.clients = new Map(
      active.map(b => [
        b.name,
        createBackendClient(b, {
          refresh: () => this.discover().find(candidate => candidate.name === b.name) ?? null,
        }),
      ]),
    );
    this.statuses = this.buildStatuses(candidates, reachable, failedBackends, tools);
    this.connections = await this.collectConnections(active);

    const signature = tools
      .map(t => t.name)
      .sort()
      .join(',');
    const connSignature = Object.entries(this.connections)
      .sort(([a], [b]) => a.localeCompare(b))
      .map(
        ([backend, conns]) =>
          `${backend}:${conns
            .map(c => c.id)
            .sort()
            .join('|')}`,
      )
      .join(',');
    const changed = signature !== this.signature || connSignature !== this.connSignature;
    if (changed) {
      this.tools = tools;
      this.routeMap = routeMap;
      this.signature = signature;
      this.connSignature = connSignature;
      this.onToolsChanged?.(this.snapshot());
    }
    return changed;
  }

  private async collectConnections(
    _connected: readonly BackendInfo[],
  ): Promise<Record<string, MergedConnection[]>> {
    const all = await listConnections(this.clients);
    const byBackend: Record<string, MergedConnection[]> = {};
    for (const conn of all) {
      (byBackend[conn.backend] ??= []).push(conn);
    }
    return byBackend;
  }

  private async probeAll(candidates: readonly BackendInfo[]): Promise<Set<BackendName>> {
    const results = await Promise.all(
      candidates.map(async c => {
        if (c.portMismatch) {
          return { name: c.name, ok: false };
        }
        if (getBackendConfig(c.name).requiresAuthToken && !c.accessToken) {
          return { name: c.name, ok: false };
        }
        return { name: c.name, ok: await this.probe(c) };
      }),
    );
    return new Set(results.filter(r => r.ok).map(r => r.name));
  }

  private buildStatuses(
    candidates: readonly BackendInfo[],
    reachable: ReadonlySet<BackendName>,
    failedBackends: ReadonlyMap<BackendName, CatalogFailure>,
    tools: readonly McpToolDef[],
  ): BackendStatus[] {
    return KNOWN_BACKENDS.map(cfg => {
      const candidate = candidates.find(c => c.name === cfg.name);

      if (!candidate) {
        const parts = [
          `${cfg.displayName} is not running or its discovery files are missing or invalid.`,
          `${launchHint(cfg.name)} and ${cfg.enableAction}, or set ${cfg.envVar}.`,
        ];
        if (cfg.appendStatusHintWhenMissing) {
          parts.push(cfg.statusHint);
        }
        return {
          name: cfg.name,
          port: null,
          baseUrl: null,
          status: 'unavailable',
          toolCount: 0,
          hint: parts.join(' '),
        };
      }
      if (candidate.portMismatch) {
        return {
          name: cfg.name,
          port: candidate.port,
          baseUrl: candidate.baseUrl,
          status: 'unavailable',
          toolCount: 0,
          hint: [
            `${cfg.displayName} ${cfg.envVar} is set to ${candidate.portMismatch.envPort}, but discovery reports port ${candidate.portMismatch.filePort}.`,
            `Update or unset ${cfg.envVar} so the MCP client can authenticate to the bridge.`,
          ].join(' '),
        };
      }
      if (cfg.requiresAuthToken && !candidate.accessToken) {
        return {
          name: cfg.name,
          port: candidate.port,
          baseUrl: candidate.baseUrl,
          status: 'unavailable',
          toolCount: 0,
          hint: [
            `${cfg.displayName} bridge on port ${candidate.port} is missing a valid access token (mcp-token).`,
            cfg.statusHint,
          ].join(' '),
        };
      }
      if (!reachable.has(cfg.name)) {
        return {
          name: cfg.name,
          port: candidate.port,
          baseUrl: candidate.baseUrl,
          status: 'unavailable',
          toolCount: 0,
          hint: [
            `Discovery reports port ${candidate.port}, but no bridge is responding.`,
            `${launchHint(cfg.name)}. Once the bridge is running, its tools appear automatically.`,
            cfg.statusHint,
          ].join(' '),
        };
      }
      const catalogFailure = failedBackends.get(cfg.name);
      if (catalogFailure) {
        const isAuthError = catalogFailure.status === 401 || catalogFailure.status === 403;
        return {
          name: cfg.name,
          port: candidate.port,
          baseUrl: candidate.baseUrl,
          status: 'unavailable',
          toolCount: 0,
          hint: isAuthError
            ? [
                `${cfg.displayName} bridge on port ${candidate.port} rejected the request (HTTP ${catalogFailure.status}).`,
                cfg.authRejectedHint ?? cfg.statusHint,
              ].join(' ')
            : [
                `${cfg.displayName} bridge on port ${candidate.port} failed to load tools (${catalogFailure.message}).`,
                cfg.statusHint,
              ].join(' '),
        };
      }
      return {
        name: cfg.name,
        port: candidate.port,
        baseUrl: candidate.baseUrl,
        status: 'connected',
        toolCount: tools.filter(t => t.backendName === cfg.name).length,
        hint: `Connected on port ${candidate.port}.`,
      };
    });
  }
}
