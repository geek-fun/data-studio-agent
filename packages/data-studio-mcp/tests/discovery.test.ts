import { describe, it, expect, beforeEach, afterEach } from 'vitest';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { appDataDir, KNOWN_BACKENDS, launchHint } from '../src/discovery.js';

// Isolate discovery from the developer's real app data dir — stale port files
// on machines with the apps installed would otherwise break these tests.
const testHomeDir = fs.mkdtempSync(path.join(os.tmpdir(), 'mcp-home-'));

beforeEach(() => {
  // Clean any leftover env vars
  delete process.env.DOCKIT_MCP_PORT;
  delete process.env.SQLKIT_MCP_PORT;
  delete process.env.ANYTERM_MCP_PORT;
  delete process.env.ANYTERM_MCP_DATA_DIR;
  process.env.DATA_STUDIO_DATA_DIR = testHomeDir;
});

afterEach(() => {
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

describe('KNOWN_BACKENDS', () => {
  it('lists dockit and sqlkit with env vars and default ports', () => {
    expect(KNOWN_BACKENDS.map(b => b.name)).toEqual(['dockit', 'sqlkit', 'anyterm']);
    expect(KNOWN_BACKENDS[0]).toMatchObject({
      name: 'dockit',
      envVar: 'DOCKIT_MCP_PORT',
      defaultPort: 9120,
    });
    expect(KNOWN_BACKENDS[1]).toMatchObject({
      name: 'sqlkit',
      envVar: 'SQLKIT_MCP_PORT',
      defaultPort: 9121,
    });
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
