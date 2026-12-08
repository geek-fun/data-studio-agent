import { describe, it, expect, afterAll, vi } from 'vitest';
import { createServer, type IncomingMessage, type Server, type ServerResponse } from 'node:http';
import { BridgeHttpError, createBackendClient, probeBackend } from '../src/backends.js';

const extraServers: Server[] = [];

const startCustomServer = (
  handler: (req: IncomingMessage, res: ServerResponse) => void,
): Promise<number> => {
  return new Promise(resolve => {
    const server = createServer(handler);
    extraServers.push(server);
    server.listen(0, '127.0.0.1', () => {
      const addr = server.address();
      resolve(typeof addr === 'object' ? addr!.port : 0);
    });
  });
};

let mockServer: Server | null = null;
let mockPort = 0;
let lastInvokeBody: unknown = null;

const startMock = (failTools = false): Promise<number> => {
  return new Promise(resolve => {
    mockServer = createServer((req, res) => {
      if (req.method === 'POST' && req.url === '/tools') {
        if (failTools) {
          res.writeHead(500);
          res.end('Internal Server Error');
          return;
        }
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(
          JSON.stringify({
            tools: [
              {
                name: 'es__search',
                description: 'Search',
                inputSchema: { type: 'object' },
                metadata: { riskLevel: 'safe' },
              },
            ],
            connections: [{ id: 1, name: 'prod-es', type: 'ELASTICSEARCH' }],
          }),
        );
      } else if (req.method === 'POST' && req.url === '/invoke') {
        let raw = '';
        req.on('data', chunk => (raw += chunk));
        req.on('end', () => {
          lastInvokeBody = JSON.parse(raw);
          res.writeHead(200, { 'Content-Type': 'application/json' });
          res.end(
            JSON.stringify({
              status: 200,
              data: { hits: [{ _source: { title: 'doc1' } }] },
            }),
          );
        });
      } else if (req.method === 'GET' && req.url === '/health') {
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ status: 'ok', app: 'dockit' }));
      } else {
        res.writeHead(404);
        res.end();
      }
    });
    mockServer.listen(0, '127.0.0.1', () => {
      const addr = mockServer!.address();
      resolve(typeof addr === 'object' ? addr!.port : 0);
    });
  });
};

afterAll(() => {
  mockServer?.close();
  extraServers.forEach(s => s.close());
});

describe('BackendClient', () => {
  it('listTools returns tools and connections from the bridge', async () => {
    mockPort = await startMock();
    const client = createBackendClient({
      name: 'dockit',
      port: mockPort,
      baseUrl: `http://127.0.0.1:${mockPort}`,
    });

    const catalog = await client.listTools();
    expect(catalog.tools).toHaveLength(1);
    expect(catalog.tools[0].name).toBe('es__search');
    expect(catalog.connections).toEqual([{ id: 1, name: 'prod-es', type: 'ELASTICSEARCH' }]);
  });

  it('listTools throws when bridge returns error', async () => {
    const port = await startMock(true);
    const client = createBackendClient({
      name: 'dockit',
      port,
      baseUrl: `http://127.0.0.1:${port}`,
    });

    await expect(client.listTools()).rejects.toThrow();
  });

  it('listTools throws when bridge is unreachable', async () => {
    const client = createBackendClient({
      name: 'dockit',
      port: 1,
      baseUrl: 'http://127.0.0.1:1',
    });

    await expect(client.listTools()).rejects.toThrow();
  });

  it('invokeTool returns result from the bridge', async () => {
    if (!mockPort) mockPort = await startMock();
    const client = createBackendClient({
      name: 'dockit',
      port: mockPort,
      baseUrl: `http://127.0.0.1:${mockPort}`,
    });

    const result = await client.invokeTool('es__search', { index: 'test' });
    expect(result.status).toBe(200);
    expect(result.data).toEqual({ hits: [{ _source: { title: 'doc1' } }] });
  });

  it('invokeTool hoists connection_id to the top level of the request body', async () => {
    if (!mockPort) mockPort = await startMock();
    const client = createBackendClient({
      name: 'dockit',
      port: mockPort,
      baseUrl: `http://127.0.0.1:${mockPort}`,
    });

    const result = await client.invokeTool('sqlkit__list_databases', {
      connection_id: 'si-console-local',
    });
    expect(result.status).toBe(200);
    expect(lastInvokeBody).toEqual({
      name: 'sqlkit__list_databases',
      args: {},
      connection_id: 'si-console-local',
    });
  });

  it('invokeTool leaves the request body untouched when no connection_id is given', async () => {
    if (!mockPort) mockPort = await startMock();
    const client = createBackendClient({
      name: 'dockit',
      port: mockPort,
      baseUrl: `http://127.0.0.1:${mockPort}`,
    });

    await client.invokeTool('es__search', { index: 'test', size: 10 });
    expect(lastInvokeBody).toEqual({
      name: 'es__search',
      args: { index: 'test', size: 10 },
    });
  });

  it('invokeTool stringifies numeric connection_id (dockit ids are numbers)', async () => {
    if (!mockPort) mockPort = await startMock();
    const client = createBackendClient({
      name: 'dockit',
      port: mockPort,
      baseUrl: `http://127.0.0.1:${mockPort}`,
    });

    const result = await client.invokeTool('es__search', {
      connection_id: 2,
      index: 'test',
    });
    expect(result.status).toBe(200);
    expect(lastInvokeBody).toEqual({
      name: 'es__search',
      args: { index: 'test' },
      connection_id: '2',
    });
  });

  it('exposes name and baseUrl', async () => {
    const client = createBackendClient({
      name: 'dockit',
      port: 9120,
      baseUrl: 'http://127.0.0.1:9120',
    });

    expect(client.name).toBe('dockit');
    expect(client.baseUrl).toBe('http://127.0.0.1:9120');
  });

  it('sends Bearer authorization header for authenticated backends on /tools and /invoke', async () => {
    const seenAuth: Record<string, string | undefined> = {};
    const token = 'a'.repeat(64);
    const port = await startCustomServer((req, res) => {
      seenAuth[req.url ?? ''] = req.headers.authorization;
      res.writeHead(200, { 'Content-Type': 'application/json' });
      if (req.url === '/tools') {
        res.end(JSON.stringify({ tools: [], connections: [] }));
      } else {
        res.end(JSON.stringify({ status: 200, data: { ok: true } }));
      }
    });

    const client = createBackendClient({
      name: 'anyterm',
      port,
      baseUrl: `http://127.0.0.1:${port}`,
      accessToken: token,
    });

    await client.listTools();
    await client.invokeTool('anyterm__list_connections', {});
    expect(seenAuth['/tools']).toBe(`Bearer ${token}`);
    expect(seenAuth['/invoke']).toBe(`Bearer ${token}`);
  });

  it('rejects redirects on authenticated /tools and /invoke requests', async () => {
    let targetHit = false;
    const targetPort = await startCustomServer((_req, res) => {
      targetHit = true;
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ tools: [], connections: [] }));
    });
    const port = await startCustomServer((_req, res) => {
      res.writeHead(307, { Location: `http://127.0.0.1:${targetPort}/steal` });
      res.end();
    });

    const client = createBackendClient({
      name: 'anyterm',
      port,
      baseUrl: `http://127.0.0.1:${port}`,
      accessToken: 'a'.repeat(64),
    });

    await expect(client.listTools()).rejects.toThrow();
    await expect(client.invokeTool('anyterm__list_connections', {})).rejects.toThrow();
    expect(targetHit).toBe(false);
  });

  it('checks bridge identity before retrying on a new port with a rotated token', async () => {
    const oldToken = '1'.repeat(64);
    const newToken = '2'.repeat(64);
    const requests: Array<{ path: string | undefined; auth: string | undefined }> = [];
    const oldPort = await startCustomServer((_req, res) => {
      res.writeHead(401, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ status: 401, message: 'Unauthorized' }));
    });
    const newPort = await startCustomServer((req, res) => {
      requests.push({ path: req.url, auth: req.headers.authorization });
      res.writeHead(200, { 'Content-Type': 'application/json' });
      if (req.url === '/health') {
        res.end(JSON.stringify({ status: 'ok', app: 'dockit' }));
        return;
      }
      res.end(JSON.stringify({ status: 200, data: { retried: true } }));
    });

    const client = createBackendClient(
      {
        name: 'dockit',
        port: oldPort,
        baseUrl: `http://127.0.0.1:${oldPort}`,
        accessToken: oldToken,
      },
      {
        refresh: () => ({
          name: 'dockit',
          port: newPort,
          baseUrl: `http://127.0.0.1:${newPort}`,
          accessToken: newToken,
        }),
      },
    );

    const result = await client.invokeTool('es__search', {});
    expect(result).toEqual({ status: 200, data: { retried: true } });
    expect(requests).toEqual([
      { path: '/health', auth: undefined },
      { path: '/invoke', auth: `Bearer ${newToken}` },
    ]);
  });

  it('retries both calls when concurrent requests used the old token', async () => {
    const info = {
      name: 'dockit' as const,
      port: 9120,
      baseUrl: 'http://127.0.0.1:9120',
      accessToken: '1'.repeat(64),
    };
    const rotated = { ...info, accessToken: '2'.repeat(64) };
    const unauthorized = () => Response.json({ status: 401 }, { status: 401 });
    let releaseSecond!: () => void;
    const secondResponse = new Promise<void>(resolve => {
      releaseSecond = resolve;
    });
    const fetcher = vi
      .spyOn(globalThis, 'fetch')
      .mockImplementationOnce(async () => unauthorized())
      .mockImplementationOnce(async () => {
        await secondResponse;
        return unauthorized();
      })
      .mockImplementation(async url => {
        return String(url).endsWith('/health')
          ? Response.json({ app: 'dockit' })
          : Response.json({ status: 200 });
      });

    try {
      const client = createBackendClient(info, { refresh: () => rotated });
      const first = client.invokeTool('list_databases', {});
      const second = client.invokeTool('list_databases', {});
      const firstResult = await first;
      releaseSecond();
      const secondResult = await second;

      expect([firstResult.status, secondResult.status]).toEqual([200, 200]);
      const invokeTokens = fetcher.mock.calls
        .filter(([url]) => String(url).endsWith('/invoke'))
        .map(([, init]) => new Headers(init?.headers).get('Authorization'));
      expect(invokeTokens).toEqual([
        `Bearer ${info.accessToken}`,
        `Bearer ${info.accessToken}`,
        `Bearer ${rotated.accessToken}`,
        `Bearer ${rotated.accessToken}`,
      ]);
    } finally {
      releaseSecond();
      fetcher.mockRestore();
    }
  });

  it('returns structured InvokeResult when bridge sends non-JSON 401 error', async () => {
    const port = await startCustomServer((_req, res) => {
      res.writeHead(401, 'Unauthorized');
      res.end();
    });

    const client = createBackendClient({
      name: 'sqlkit',
      port,
      baseUrl: `http://127.0.0.1:${port}`,
      accessToken: '3'.repeat(64),
    });

    await expect(client.invokeTool('sqlkit__execute_query', {})).resolves.toEqual({
      status: 401,
      message: 'Unauthorized',
    });
  });

  it('throws BridgeHttpError with HTTP status when /tools returns 403', async () => {
    const port = await startCustomServer((_req, res) => {
      res.writeHead(403, 'Forbidden');
      res.end();
    });

    const client = createBackendClient({
      name: 'anyterm',
      port,
      baseUrl: `http://127.0.0.1:${port}`,
      accessToken: 'a'.repeat(64),
    });

    await expect(client.listTools()).rejects.toMatchObject({
      name: 'BridgeHttpError',
      status: 403,
    });
    try {
      await client.listTools();
    } catch (err) {
      expect(err).toBeInstanceOf(BridgeHttpError);
    }
  });
});

describe('probeBackend', () => {
  it('returns true for a reachable authenticated dockit backend matching /health', async () => {
    const port = await startMock();
    const ok = await probeBackend({
      name: 'dockit',
      port,
      baseUrl: `http://127.0.0.1:${port}`,
      accessToken: 'a'.repeat(64),
    });
    expect(ok).toBe(true);
  });

  it('returns false for dockit when accessToken is missing or portMismatch is set', async () => {
    const port = await startMock();
    expect(
      await probeBackend({
        name: 'dockit',
        port,
        baseUrl: `http://127.0.0.1:${port}`,
      }),
    ).toBe(false);
    expect(
      await probeBackend({
        name: 'dockit',
        port,
        baseUrl: `http://127.0.0.1:${port}`,
        accessToken: 'a'.repeat(64),
        portMismatch: { envPort: port, filePort: port + 1 },
      }),
    ).toBe(false);
  });

  it('returns false for an unreachable backend', async () => {
    const ok = await probeBackend({
      name: 'dockit',
      port: 1,
      baseUrl: 'http://127.0.0.1:1',
      accessToken: 'a'.repeat(64),
    });
    expect(ok).toBe(false);
  });

  it('returns false for AnyTerm when accessToken is missing', async () => {
    const port = await startCustomServer((_req, res) => {
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ status: 'ok', app: 'anyterm' }));
    });
    const ok = await probeBackend({
      name: 'anyterm',
      port,
      baseUrl: `http://127.0.0.1:${port}`,
    });
    expect(ok).toBe(false);
  });

  it('verifies AnyTerm /health app identity and rejects non-2xx, wrong app, and redirects', async () => {
    const token = 'a'.repeat(64);
    const okPort = await startCustomServer((req, res) => {
      if (req.url === '/health') {
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ status: 'ok', app: 'anyterm' }));
      } else {
        res.writeHead(404);
        res.end();
      }
    });
    const wrongAppPort = await startCustomServer((_req, res) => {
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ status: 'ok', app: 'other' }));
    });
    const errorPort = await startCustomServer((_req, res) => {
      res.writeHead(503);
      res.end();
    });
    const redirectPort = await startCustomServer((_req, res) => {
      res.writeHead(307, { Location: `http://127.0.0.1:${okPort}/health` });
      res.end();
    });

    expect(
      await probeBackend({
        name: 'anyterm',
        port: okPort,
        baseUrl: `http://127.0.0.1:${okPort}`,
        accessToken: token,
      }),
    ).toBe(true);
    expect(
      await probeBackend({
        name: 'anyterm',
        port: wrongAppPort,
        baseUrl: `http://127.0.0.1:${wrongAppPort}`,
        accessToken: token,
      }),
    ).toBe(false);
    expect(
      await probeBackend({
        name: 'anyterm',
        port: errorPort,
        baseUrl: `http://127.0.0.1:${errorPort}`,
        accessToken: token,
      }),
    ).toBe(false);
    expect(
      await probeBackend({
        name: 'anyterm',
        port: redirectPort,
        baseUrl: `http://127.0.0.1:${redirectPort}`,
        accessToken: token,
      }),
    ).toBe(false);
  });
});
