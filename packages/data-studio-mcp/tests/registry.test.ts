import { describe, it, expect, afterEach } from 'vitest';
import { createServer, type Server } from 'node:http';
import { BackendRegistry } from '../src/registry.js';
import { ANYTERM_ACCESS_HINT, launchHint, type BackendInfo } from '../src/discovery.js';

const mockServers: Server[] = [];
const registries: BackendRegistry[] = [];

const startMockBackend = async (tools: unknown[]): Promise<number> => {
  return new Promise(resolve => {
    const server = createServer((req, res) => {
      if (req.method === 'POST' && req.url === '/tools') {
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ tools, connections: [] }));
      } else {
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end('{}');
      }
    });
    mockServers.push(server);
    server.listen(0, '127.0.0.1', () => {
      const addr = server.address();
      resolve(typeof addr === 'object' ? addr!.port : 0);
    });
  });
};

afterEach(() => {
  mockServers.splice(0).forEach(s => s.close());
  registries.splice(0).forEach(r => r.stop());
});

const makeRegistry = (
  opts: {
    candidates?: BackendInfo[];
    reachable?: Set<string>;
    pollIntervalMs?: number;
  } = {},
): BackendRegistry => {
  const registry = new BackendRegistry({
    readonly: false,
    pollIntervalMs: opts.pollIntervalMs ?? 60_000,
    discover: () => opts.candidates ?? [],
    probe: async info => opts.reachable?.has(info.name) ?? false,
  });
  registries.push(registry);
  return registry;
};

const searchTool = {
  name: 'es_search',
  description: 'Search an index',
  inputSchema: { type: 'object' },
  metadata: { riskLevel: 'safe' },
};

const TEST_TOKEN = 'a'.repeat(64);

describe('BackendRegistry', () => {
  it('S2: reports both backends unavailable with hints when none reachable', async () => {
    const registry = makeRegistry();
    await registry.start();
    const snap = registry.snapshot();

    expect(snap.tools).toEqual([]);
    expect(snap.statuses).toHaveLength(3);
    for (const s of snap.statuses) {
      expect(s.status).toBe('unavailable');
      expect(s.hint.length).toBeGreaterThan(0);
      expect(s.toolCount).toBe(0);
    }
    expect(snap.statuses[0].hint).toBe(
      `DocKit is not running or its discovery files are missing or invalid. ${launchHint('dockit')} and enable MCP Bridge auto-start, or set DOCKIT_MCP_PORT. Its tray icon shows the MCP Bridge status.`,
    );
    expect(snap.statuses[2].hint).toBe(
      `AnyTerm is not running or its discovery files are missing or invalid. ${launchHint('anyterm')} and enable local MCP clients under Agents → Client access, or set ANYTERM_MCP_PORT.`,
    );
  });

  it('S2b: reports discovered-but-unreachable backends with their port and a hint', async () => {
    const candidates: BackendInfo[] = [
      { name: 'sqlkit', port: 9121, baseUrl: 'http://127.0.0.1:9121', accessToken: TEST_TOKEN },
      {
        name: 'anyterm',
        port: 9122,
        baseUrl: 'http://127.0.0.1:9122',
        accessToken: TEST_TOKEN,
      },
    ];
    const registry = makeRegistry({ candidates, reachable: new Set() });
    await registry.start();

    const sqlkit = registry.snapshot().statuses.find(s => s.name === 'sqlkit');
    expect(sqlkit?.status).toBe('unavailable');
    expect(sqlkit?.port).toBe(9121);
    expect(sqlkit?.hint).toBe(
      `Discovery reports port 9121, but no bridge is responding. ${launchHint('sqlkit')}. Once the bridge is running, its tools appear automatically. Its tray icon shows the MCP Bridge status.`,
    );

    const anyterm = registry.snapshot().statuses.find(s => s.name === 'anyterm');
    expect(anyterm?.status).toBe('unavailable');
    expect(anyterm?.port).toBe(9122);
    expect(anyterm?.hint).toBe(
      `Discovery reports port 9122, but no bridge is responding. ${launchHint('anyterm')}. Once the bridge is running, its tools appear automatically. ${ANYTERM_ACCESS_HINT}`,
    );
  });

  it('reports missing or invalid AnyTerm access token accurately instead of unreachable', async () => {
    const candidates: BackendInfo[] = [
      { name: 'anyterm', port: 9122, baseUrl: 'http://127.0.0.1:9122' },
    ];
    const registry = makeRegistry({ candidates, reachable: new Set(['anyterm']) });
    await registry.start();
    const snap = registry.snapshot();

    const anyterm = snap.statuses.find(s => s.name === 'anyterm');
    expect(anyterm?.status).toBe('unavailable');
    expect(anyterm?.port).toBe(9122);
    expect(anyterm?.hint).toContain('missing a valid access token');
    expect(anyterm?.hint).toContain(ANYTERM_ACCESS_HINT);
    expect(snap.clients.has('anyterm')).toBe(false);
  });

  it('marks AnyTerm unavailable when /health succeeds but /tools returns 403', async () => {
    const port = await new Promise<number>(resolve => {
      const server = createServer((req, res) => {
        if (req.method === 'POST' && req.url === '/tools') {
          res.writeHead(403, 'Forbidden');
          res.end();
        } else {
          res.writeHead(200, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify({ status: 'ok', app: 'anyterm' }));
        }
      });
      mockServers.push(server);
      server.listen(0, '127.0.0.1', () => {
        const addr = server.address();
        resolve(typeof addr === 'object' ? addr!.port : 0);
      });
    });

    const candidates: BackendInfo[] = [
      {
        name: 'anyterm',
        port,
        baseUrl: `http://127.0.0.1:${port}`,
        accessToken: 'a'.repeat(64),
      },
    ];
    const registry = makeRegistry({ candidates, reachable: new Set(['anyterm']) });
    await registry.start();
    const snap = registry.snapshot();

    const anyterm = snap.statuses.find(s => s.name === 'anyterm');
    expect(anyterm?.status).toBe('unavailable');
    expect(anyterm?.toolCount).toBe(0);
    expect(anyterm?.hint).toContain('HTTP 403');
    expect(anyterm?.hint).toContain('Agents → Client access');
    expect(snap.clients.has('anyterm')).toBe(false);
  });

  it('reports portMismatch hint and refuses to probe when pinned env port conflicts with mcp-port', async () => {
    const candidates: BackendInfo[] = [
      {
        name: 'dockit',
        port: 9120,
        baseUrl: 'http://127.0.0.1:9120',
        portMismatch: { envPort: 9120, filePort: 54321 },
      },
    ];
    let probed = false;
    const registry = new BackendRegistry({
      readonly: false,
      pollIntervalMs: 60_000,
      discover: () => candidates,
      probe: async () => {
        probed = true;
        return true;
      },
    });
    registries.push(registry);
    await registry.start();
    const dockit = registry.snapshot().statuses.find(s => s.name === 'dockit');
    expect(probed).toBe(false);
    expect(dockit?.status).toBe('unavailable');
    expect(dockit?.hint).toContain('DOCKIT_MCP_PORT');
    expect(dockit?.hint).toContain('54321');
    expect(registry.snapshot().clients.has('dockit')).toBe(false);
  });

  it('S6: registers tools from reachable backends and marks them connected', async () => {
    const port = await startMockBackend([searchTool]);
    const candidates: BackendInfo[] = [
      { name: 'dockit', port, baseUrl: `http://127.0.0.1:${port}`, accessToken: TEST_TOKEN },
    ];
    const registry = makeRegistry({ candidates, reachable: new Set(['dockit']) });
    await registry.start();
    const snap = registry.snapshot();

    expect(snap.tools.map(t => t.name)).toEqual(['data_studio__dockit__es_search']);
    expect(snap.routeMap.has('data_studio__dockit__es_search')).toBe(true);
    expect(snap.clients.has('dockit')).toBe(true);

    const dockit = snap.statuses.find(s => s.name === 'dockit');
    expect(dockit?.status).toBe('connected');
    expect(dockit?.toolCount).toBe(1);
    expect(snap.statuses.find(s => s.name === 'sqlkit')?.status).toBe('unavailable');
  });

  it('S3: registers tools and notifies exactly once when a backend comes online', async () => {
    const port = await startMockBackend([searchTool]);
    let candidates: BackendInfo[] = [];
    const reachable = new Set<string>();
    const registry = new BackendRegistry({
      readonly: false,
      pollIntervalMs: 60_000,
      discover: () => candidates,
      probe: async info => reachable.has(info.name),
    });
    registries.push(registry);
    let onChangeCalls = 0;
    registry.onToolsChanged = () => {
      onChangeCalls += 1;
    };

    await registry.start();
    expect(registry.snapshot().tools).toEqual([]);
    expect(onChangeCalls).toBe(0);

    candidates = [
      { name: 'dockit', port, baseUrl: `http://127.0.0.1:${port}`, accessToken: TEST_TOKEN },
    ];
    reachable.add('dockit');
    const changed = await registry.refresh();
    expect(changed).toBe(true);
    expect(onChangeCalls).toBe(1);
    expect(registry.snapshot().tools.map(t => t.name)).toEqual(['data_studio__dockit__es_search']);

    const changedAgain = await registry.refresh();
    expect(changedAgain).toBe(false);
    expect(onChangeCalls).toBe(1);
  });

  it('S3b: removes tools and notifies when a backend goes offline', async () => {
    const port = await startMockBackend([searchTool]);
    const candidates: BackendInfo[] = [
      { name: 'dockit', port, baseUrl: `http://127.0.0.1:${port}`, accessToken: TEST_TOKEN },
    ];
    const reachable = new Set<string>(['dockit']);
    const registry = new BackendRegistry({
      readonly: false,
      pollIntervalMs: 60_000,
      discover: () => candidates,
      probe: async info => reachable.has(info.name),
    });
    registries.push(registry);

    await registry.start();
    expect(registry.snapshot().tools).toHaveLength(1);

    let onChangeCalls = 0;
    registry.onToolsChanged = () => {
      onChangeCalls += 1;
    };

    reachable.delete('dockit');
    const changed = await registry.refresh();
    expect(changed).toBe(true);
    expect(onChangeCalls).toBe(1);
    expect(registry.snapshot().tools).toEqual([]);
    expect(registry.snapshot().clients.has('dockit')).toBe(false);
    expect(registry.snapshot().statuses.find(s => s.name === 'dockit')?.status).toBe('unavailable');
  });

  it('skips overlapping refresh calls while one is in flight', async () => {
    let releaseProbe: () => void = () => {};
    const probeGate = new Promise<void>(resolve => {
      releaseProbe = resolve;
    });
    let probeCalls = 0;
    const registry = new BackendRegistry({
      readonly: false,
      pollIntervalMs: 60_000,
      discover: () => [
        { name: 'dockit', port: 9120, baseUrl: 'http://127.0.0.1:9120', accessToken: TEST_TOKEN },
      ],
      probe: async () => {
        probeCalls += 1;
        await probeGate;
        return false;
      },
    });
    registries.push(registry);

    const first = registry.refresh();
    const second = registry.refresh();
    releaseProbe();

    const [, secondResult] = await Promise.all([first, second]);
    expect(probeCalls).toBe(1);
    expect(secondResult).toBe(false);
  });
});
