import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

export type BackendName = 'dockit' | 'sqlkit' | 'anyterm';

export type BackendInfo = {
  name: BackendName;
  port: number;
  baseUrl: string;
  accessToken?: string;
};

export const KNOWN_BACKENDS: ReadonlyArray<{
  name: BackendName;
  bundleId: string;
  defaultPort: number;
  envVar: string;
}> = [
  { name: 'dockit', bundleId: 'club.geekfun.dockit', defaultPort: 9120, envVar: 'DOCKIT_MCP_PORT' },
  { name: 'sqlkit', bundleId: 'club.geekfun.sqlkit', defaultPort: 9121, envVar: 'SQLKIT_MCP_PORT' },
  {
    name: 'anyterm',
    bundleId: 'club.geekfun.anyterm',
    defaultPort: 9122,
    envVar: 'ANYTERM_MCP_PORT',
  },
];

const displayNames: Record<BackendName, string> = {
  dockit: 'DocKit',
  sqlkit: 'SqlKit',
  anyterm: 'AnyTerm',
};
export const displayName = (name: BackendName): string => displayNames[name];

export const TRAY_STATUS_HINT = 'Its tray icon shows the MCP Bridge status.';

export const launchHint = (name: BackendName): string => {
  const app = displayName(name);
  if (process.platform === 'darwin') return `Launch ${app} with \`open -a ${app}\``;
  if (process.platform === 'win32') return `Launch ${app} from the Start menu`;
  return `Launch ${app} from your applications menu`;
};

export const appDataDir = (bundleId: string): string => {
  const override = process.env.DATA_STUDIO_DATA_DIR;
  const home = override ?? os.homedir();
  const platform = os.platform();

  if (platform === 'darwin') return path.join(home, 'Library', 'Application Support', bundleId);
  if (platform === 'linux') {
    const dataHome = override ? undefined : process.env.XDG_DATA_HOME;
    return dataHome && path.isAbsolute(dataHome)
      ? path.join(dataHome, bundleId)
      : path.join(home, '.local', 'share', bundleId);
  }
  if (platform === 'win32') {
    const roaming = override ? undefined : process.env.APPDATA;
    return roaming ? path.join(roaming, bundleId) : path.join(home, 'AppData', 'Roaming', bundleId);
  }
  return path.join(home, '.local', 'share', bundleId);
};

const discoverBackend = (cfg: (typeof KNOWN_BACKENDS)[number]): BackendInfo | null => {
  const dir =
    (cfg.name === 'anyterm' && process.env.ANYTERM_MCP_DATA_DIR) || appDataDir(cfg.bundleId);
  const backendInfo = (port: number): BackendInfo => ({
    name: cfg.name,
    port,
    baseUrl: `http://127.0.0.1:${port}`,
    ...(cfg.name === 'anyterm' ? { accessToken: readAnyTermToken(dir) } : {}),
  });
  const envPort = process.env[cfg.envVar];
  if (envPort) {
    const port = parseInt(envPort, 10);
    if (!isNaN(port) && port > 0 && port < 65536) {
      return backendInfo(port);
    }
  }

  const portFile = path.join(dir, 'mcp-port');
  try {
    const content = fs.readFileSync(portFile, 'utf-8').trim();
    const port = parseInt(content, 10);
    if (!isNaN(port) && port > 0 && port < 65536) {
      return backendInfo(port);
    }
  } catch {
    // Port file not found
  }

  return null;
};

const readAnyTermToken = (dir: string): string | undefined => {
  try {
    const token = fs.readFileSync(path.join(dir, 'mcp-token'), 'utf8').trim();
    return /^[a-f0-9]{64}$/.test(token) ? token : undefined;
  } catch {
    return undefined;
  }
};

export const discoverBackends = (): BackendInfo[] => {
  return KNOWN_BACKENDS.map(discoverBackend).filter((b): b is BackendInfo => b !== null);
};
