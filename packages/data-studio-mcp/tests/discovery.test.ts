import { describe, it, expect, beforeEach, afterEach } from 'vitest';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { appDataDir, KNOWN_BACKENDS, launchHint } from '../src/discovery.js';

// Isolate discovery from the developer's real app data dir — stale port files
// on machines with the apps installed would otherwise break these tests.
const testHomeDir = fs.mkdtempSync(path.join(os.tmpdir(), 'mcp-home-'));
const savedEnv = {
  XDG_DATA_HOME: process.env.XDG_DATA_HOME,
  APPDATA: process.env.APPDATA,
  DATA_STUDIO_DATA_DIR: process.env.DATA_STUDIO_DATA_DIR,
};

beforeEach(() => {
  // Clean any leftover env vars
  delete process.env.DOCKIT_MCP_PORT;
  delete process.env.DOCKIT_MCP_DATA_DIR;
  delete process.env.SQLKIT_MCP_PORT;
  delete process.env.SQLKIT_MCP_DATA_DIR;
  delete process.env.ANYTERM_MCP_PORT;
  delete process.env.ANYTERM_MCP_DATA_DIR;
  delete process.env.XDG_DATA_HOME;
  delete process.env.APPDATA;
  process.env.DATA_STUDIO_DATA_DIR = testHomeDir;
});

afterEach(() => {
  if (savedEnv.XDG_DATA_HOME === undefined) delete process.env.XDG_DATA_HOME;
  else process.env.XDG_DATA_HOME = savedEnv.XDG_DATA_HOME;
  if (savedEnv.APPDATA === undefined) delete process.env.APPDATA;
  else process.env.APPDATA = savedEnv.APPDATA;
  if (savedEnv.DATA_STUDIO_DATA_DIR === undefined) delete process.env.DATA_STUDIO_DATA_DIR;
  else process.env.DATA_STUDIO_DATA_DIR = savedEnv.DATA_STUDIO_DATA_DIR;
  // Clean up test dir contents
  try {
    fs.rmSync(testHomeDir, { recursive: true, force: true });
  } catch {
    // ignore
  }
});

// Need to dynamically import after setting up mock dir
const getDiscovery = async () => {
  // Recreate test dir
  fs.mkdirSync(testHomeDir, { recursive: true });
  return await import('../src/discovery.js');
};

describe('discoverBackends', () => {
  it('returns empty array when no backends found', async () => {
    const { discoverBackends } = await getDiscovery();
    // No port files exist and no env vars set
    const backends = discoverBackends();
    expect(backends).toEqual([]);
  });

  it('discovers dockit via DOCKIT_MCP_PORT env var', async () => {
    process.env.DOCKIT_MCP_PORT = '9120';
    const { discoverBackends } = await getDiscovery();
    const backends = discoverBackends();
    expect(backends).toHaveLength(1);
    expect(backends[0]).toMatchObject({
      name: 'dockit',
      port: 9120,
      baseUrl: 'http://127.0.0.1:9120',
    });
  });

  it('discovers sqlkit via SQLKIT_MCP_PORT env var', async () => {
    process.env.SQLKIT_MCP_PORT = '9121';
    const { discoverBackends } = await getDiscovery();
    const backends = discoverBackends();
    expect(backends).toHaveLength(1);
    expect(backends[0]).toMatchObject({
      name: 'sqlkit',
      port: 9121,
      baseUrl: 'http://127.0.0.1:9121',
    });
  });

  it('loads the AnyTerm loopback bridge identity from its discovery directory', async () => {
    const dir = appDataDir('club.geekfun.anyterm');
    fs.mkdirSync(dir, { recursive: true });
    fs.writeFileSync(path.join(dir, 'mcp-port'), '9122');
    fs.writeFileSync(path.join(dir, 'mcp-token'), 'a'.repeat(64));
    const { discoverBackends } = await getDiscovery();
    expect(discoverBackends()).toEqual([
      {
        name: 'anyterm',
        baseUrl: 'http://127.0.0.1:9122',
        port: 9122,
        accessToken: 'a'.repeat(64),
      },
    ]);
  });

  it('uses the port and token from the same discovery record', async () => {
    const dir = appDataDir('club.geekfun.dockit');
    fs.mkdirSync(dir, { recursive: true });
    fs.writeFileSync(path.join(dir, 'mcp-port'), '9120');
    fs.writeFileSync(path.join(dir, 'mcp-token'), 'a'.repeat(64));
    const token = 'b'.repeat(64);
    fs.writeFileSync(path.join(dir, 'mcp-discovery.json'), JSON.stringify({ port: 9440, token }));
    const { discoverBackends } = await getDiscovery();
    expect(discoverBackends()).toEqual([
      { name: 'dockit', baseUrl: 'http://127.0.0.1:9440', port: 9440, accessToken: token },
    ]);

    process.env.DOCKIT_MCP_PORT = '9120';
    expect(discoverBackends()).toEqual([
      {
        name: 'dockit',
        baseUrl: 'http://127.0.0.1:9120',
        port: 9120,
        portMismatch: { envPort: 9120, filePort: 9440 },
      },
    ]);
  });

  it('treats an invalid discovery record as unavailable', async () => {
    const dir = appDataDir('club.geekfun.sqlkit');
    fs.mkdirSync(dir, { recursive: true });
    fs.writeFileSync(path.join(dir, 'mcp-port'), '9121');
    fs.writeFileSync(path.join(dir, 'mcp-token'), 'a'.repeat(64));
    fs.writeFileSync(path.join(dir, 'mcp-discovery.json'), JSON.stringify({ port: 9441 }));
    const { discoverBackends } = await getDiscovery();
    expect(discoverBackends()).toEqual([]);
  });

  it('rejects a malformed AnyTerm mcp-token while preserving the discovered port', async () => {
    const dir = appDataDir('club.geekfun.anyterm');
    fs.mkdirSync(dir, { recursive: true });
    fs.writeFileSync(path.join(dir, 'mcp-port'), '9122');
    fs.writeFileSync(path.join(dir, 'mcp-token'), 'NOT-HEX-OR-SHORT');
    const { discoverBackends } = await getDiscovery();
    expect(discoverBackends()).toEqual([
      {
        name: 'anyterm',
        baseUrl: 'http://127.0.0.1:9122',
        port: 9122,
        accessToken: undefined,
      },
    ]);
  });

  it('honors ANYTERM_MCP_DATA_DIR override when discovering AnyTerm port and token', async () => {
    const customDir = path.join(testHomeDir, 'custom-anyterm');
    fs.mkdirSync(customDir, { recursive: true });
    fs.writeFileSync(path.join(customDir, 'mcp-port'), '9444');
    fs.writeFileSync(path.join(customDir, 'mcp-token'), 'b'.repeat(64));
    process.env.ANYTERM_MCP_DATA_DIR = customDir;

    const { discoverBackends } = await getDiscovery();
    expect(discoverBackends()).toEqual([
      {
        name: 'anyterm',
        baseUrl: 'http://127.0.0.1:9444',
        port: 9444,
        accessToken: 'b'.repeat(64),
      },
    ]);
  });

  it('discovers both backends when both env vars set', async () => {
    process.env.DOCKIT_MCP_PORT = '9120';
    process.env.SQLKIT_MCP_PORT = '9121';
    const { discoverBackends } = await getDiscovery();
    const backends = discoverBackends();
    expect(backends).toHaveLength(2);
    expect(backends.map((b: { name: string }) => b.name).sort()).toEqual(['dockit', 'sqlkit']);
  });

  it('ignores invalid env var values', async () => {
    process.env.DOCKIT_MCP_PORT = 'abc';
    const { discoverBackends } = await getDiscovery();
    const backends = discoverBackends();
    expect(backends).toHaveLength(0);
  });

  it('discovers backend via port file in app data dir', async () => {
    const bundleDir = appDataDir('club.geekfun.dockit');

    const portFile = path.join(bundleDir, 'mcp-port');
    fs.mkdirSync(bundleDir, { recursive: true });
    fs.writeFileSync(portFile, '9988');

    const { discoverBackends } = await getDiscovery();
    const backends = discoverBackends();
    expect(backends).toHaveLength(1);
    expect(backends[0]).toMatchObject({
      name: 'dockit',
      port: 9988,
    });

    // Cleanup
    fs.rmSync(bundleDir, { recursive: true, force: true });
  });

  it('loads dockit and sqlkit access tokens from their discovery directories and honors data-dir overrides', async () => {
    const dockitDir = path.join(testHomeDir, 'custom-dockit');
    fs.mkdirSync(dockitDir, { recursive: true });
    fs.writeFileSync(path.join(dockitDir, 'mcp-port'), '9320');
    fs.writeFileSync(path.join(dockitDir, 'mcp-token'), 'c'.repeat(64));
    process.env.DOCKIT_MCP_DATA_DIR = dockitDir;

    const sqlkitDir = path.join(testHomeDir, 'custom-sqlkit');
    fs.mkdirSync(sqlkitDir, { recursive: true });
    fs.writeFileSync(path.join(sqlkitDir, 'mcp-port'), '9321');
    fs.writeFileSync(path.join(sqlkitDir, 'mcp-token'), 'd'.repeat(64));
    process.env.SQLKIT_MCP_DATA_DIR = sqlkitDir;

    const { discoverBackends } = await getDiscovery();
    expect(discoverBackends()).toEqual([
      {
        name: 'dockit',
        baseUrl: 'http://127.0.0.1:9320',
        port: 9320,
        accessToken: 'c'.repeat(64),
      },
      {
        name: 'sqlkit',
        baseUrl: 'http://127.0.0.1:9321',
        port: 9321,
        accessToken: 'd'.repeat(64),
      },
    ]);
  });

  it('withholds mcp-token and records portMismatch when env port disagrees with mcp-port', async () => {
    const bundleDir = appDataDir('club.geekfun.dockit');
    fs.mkdirSync(bundleDir, { recursive: true });
    fs.writeFileSync(path.join(bundleDir, 'mcp-port'), '9988');
    fs.writeFileSync(path.join(bundleDir, 'mcp-token'), 'e'.repeat(64));
    process.env.DOCKIT_MCP_PORT = '9120';

    const { discoverBackends } = await getDiscovery();
    expect(discoverBackends()).toEqual([
      {
        name: 'dockit',
        port: 9120,
        baseUrl: 'http://127.0.0.1:9120',
        portMismatch: { envPort: 9120, filePort: 9988 },
      },
    ]);
  });

  it('attaches mcp-token when env port matches mcp-port and withholds it when mcp-port is absent', async () => {
    const bundleDir = appDataDir('club.geekfun.sqlkit');
    fs.mkdirSync(bundleDir, { recursive: true });
    fs.writeFileSync(path.join(bundleDir, 'mcp-token'), 'f'.repeat(64));
    process.env.SQLKIT_MCP_PORT = '9121';

    const { discoverBackends } = await getDiscovery();
    expect(discoverBackends()[0].accessToken).toBeUndefined();

    fs.writeFileSync(path.join(bundleDir, 'mcp-port'), '9121');
    expect(discoverBackends()[0].accessToken).toBe('f'.repeat(64));
  });

  it('env var takes precedence over port file', async () => {
    // Write a port file
    const bundleDir = appDataDir('club.geekfun.dockit');
    const portFile = path.join(bundleDir, 'mcp-port');
    fs.mkdirSync(bundleDir, { recursive: true });
    fs.writeFileSync(portFile, '9988');

    // But env var says something else
    process.env.DOCKIT_MCP_PORT = '9120';

    const { discoverBackends } = await getDiscovery();
    const backends = discoverBackends();
    expect(backends).toHaveLength(1);
    expect(backends[0].port).toBe(9120);

    fs.rmSync(bundleDir, { recursive: true, force: true });
  });

  it('does not throw when port file is invalid', async () => {
    const bundleDir = appDataDir('club.geekfun.dockit');
    const portFile = path.join(bundleDir, 'mcp-port');
    fs.mkdirSync(bundleDir, { recursive: true });
    fs.writeFileSync(portFile, 'not-a-number');

    const { discoverBackends } = await getDiscovery();
    const backends = discoverBackends();
    expect(backends).toHaveLength(0);

    fs.rmSync(bundleDir, { recursive: true, force: true });
  });
});

describe('appDataDir', () => {
  it('uses absolute XDG_DATA_HOME on linux when DATA_STUDIO_DATA_DIR is unset', () => {
    delete process.env.DATA_STUDIO_DATA_DIR;
    process.env.XDG_DATA_HOME = '/custom/xdg';
    expect(appDataDir('club.geekfun.dockit', 'linux')).toBe(
      path.join('/custom/xdg', 'club.geekfun.dockit'),
    );
  });

  it('ignores relative XDG_DATA_HOME and falls back to ~/.local/share on linux', () => {
    delete process.env.DATA_STUDIO_DATA_DIR;
    process.env.XDG_DATA_HOME = 'relative/xdg';
    expect(appDataDir('club.geekfun.dockit', 'linux')).toBe(
      path.join(os.homedir(), '.local', 'share', 'club.geekfun.dockit'),
    );
  });

  it('uses APPDATA on win32 when DATA_STUDIO_DATA_DIR is unset', () => {
    delete process.env.DATA_STUDIO_DATA_DIR;
    process.env.APPDATA = '/custom/appdata';
    expect(appDataDir('club.geekfun.sqlkit', 'win32')).toBe(
      path.join('/custom/appdata', 'club.geekfun.sqlkit'),
    );
  });

  it('prefers DATA_STUDIO_DATA_DIR over XDG_DATA_HOME and APPDATA', () => {
    process.env.DATA_STUDIO_DATA_DIR = testHomeDir;
    process.env.XDG_DATA_HOME = '/ignored/xdg';
    process.env.APPDATA = '/ignored/appdata';
    expect(appDataDir('club.geekfun.anyterm', 'linux')).toBe(
      path.join(testHomeDir, '.local', 'share', 'club.geekfun.anyterm'),
    );
    expect(appDataDir('club.geekfun.anyterm', 'win32')).toBe(
      path.join(testHomeDir, 'AppData', 'Roaming', 'club.geekfun.anyterm'),
    );
  });
});

describe('KNOWN_BACKENDS', () => {
  it('lists dockit, sqlkit, and anyterm with env vars and default ports', () => {
    expect(KNOWN_BACKENDS.map(b => b.name)).toEqual(['dockit', 'sqlkit', 'anyterm']);
    expect(KNOWN_BACKENDS[0]).toMatchObject({
      name: 'dockit',
      envVar: 'DOCKIT_MCP_PORT',
      dataDirEnvVar: 'DOCKIT_MCP_DATA_DIR',
      defaultPort: 9120,
      requiresAuthToken: true,
      healthAppName: 'dockit',
      supportsConnections: true,
    });
    expect(KNOWN_BACKENDS[1]).toMatchObject({
      name: 'sqlkit',
      envVar: 'SQLKIT_MCP_PORT',
      dataDirEnvVar: 'SQLKIT_MCP_DATA_DIR',
      defaultPort: 9121,
      requiresAuthToken: true,
      healthAppName: 'sqlkit',
      supportsConnections: true,
    });
    expect(KNOWN_BACKENDS[2]).toMatchObject({
      name: 'anyterm',
      envVar: 'ANYTERM_MCP_PORT',
      dataDirEnvVar: 'ANYTERM_MCP_DATA_DIR',
      defaultPort: 9122,
      requiresAuthToken: true,
      supportsConnections: false,
    });
    expect(KNOWN_BACKENDS[2].invokeTimeoutMs).toBeGreaterThanOrEqual(60_000);
  });
});

describe('launchHint', () => {
  it('returns a launch action for each backend', () => {
    expect(launchHint('dockit')).toMatch(/^Launch DocKit .+[^.]$/);
    expect(launchHint('sqlkit')).toMatch(/^Launch SqlKit .+[^.]$/);
    if (process.platform === 'darwin') {
      expect(launchHint('dockit')).toBe('Launch DocKit with `open -a DocKit`');
    }
  });
});
