import { createBackendClient, probeBackend, type BackendClient } from './backends.js';
import { listConnections, type MergedConnection } from './connections.js';
import {
  discoverBackends,
  KNOWN_BACKENDS,
  TRAY_STATUS_HINT,
  launchHint,
  displayName,
  type BackendInfo,
  type BackendName,
} from './discovery.js';
import { buildToolCatalog, type McpToolDef, type Route } from './tools.js';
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
    const { tools, routeMap } = await buildToolCatalog(connected);

    this.clients = new Map(connected.map(b => [b.name, createBackendClient(b)]));
    this.statuses = this.buildStatuses(candidates, reachable, tools);
    this.connections = await this.collectConnections(connected);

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
      candidates.map(async c => ({ name: c.name, ok: await this.probe(c) })),
    );
    return new Set(results.filter(r => r.ok).map(r => r.name));
  }

  private buildStatuses(
    candidates: readonly BackendInfo[],
    reachable: ReadonlySet<BackendName>,
    tools: readonly McpToolDef[],
  ): BackendStatus[] {
    return KNOWN_BACKENDS.map(cfg => {
      const candidate = candidates.find(c => c.name === cfg.name);
      const startHint =
        cfg.name === 'anyterm'
          ? 'Enable local MCP clients in AnyTerm under Agents → Client access.'
          : TRAY_STATUS_HINT;
      const connected = reachable.has(cfg.name);

      if (!candidate) {
        return {
          name: cfg.name,
          port: null,
          baseUrl: null,
          status: 'unavailable',
          toolCount: 0,
          hint: [
            `${displayName(cfg.name)} is not running or its port file is missing.`,
            `${launchHint(cfg.name)} and enable MCP Bridge auto-start, or set ${cfg.envVar}.`,
            startHint,
          ].join(' '),
        };
      }
      if (!connected) {
        return {
          name: cfg.name,
          port: candidate.port,
          baseUrl: candidate.baseUrl,
          status: 'unavailable',
          toolCount: 0,
          hint: [
            `Port file points to ${candidate.port} but no bridge is responding.`,
            `${launchHint(cfg.name)}. Once the bridge is running, its tools appear automatically.`,
            TRAY_STATUS_HINT,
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
