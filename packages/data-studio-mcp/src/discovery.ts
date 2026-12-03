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

export const TRAY_STATUS_HINT = 'Its tray icon shows the MCP Bridge status.';
export const ANYTERM_ACCESS_HINT =
  'Enable local MCP clients in AnyTerm under Agents → Client access.';

// AnyTerm /invoke can wait on pre-review entitlement (10s) + REVIEW_TIMEOUT (22s) +
// post-review entitlement (10s) + session connect (16s) or command exec (15s) ≈ 58s.
const ANYTERM_INVOKE_TIMEOUT_MS = 65_000;
const DEFAULT_INVOKE_TIMEOUT_MS = 30_000;

export type BackendConfig = {
  readonly name: BackendName;
  readonly displayName: string;
  readonly bundleId: string;
  readonly defaultPort: number;
  readonly envVar: string;
  readonly dataDirEnvVar?: string;
  readonly requiresAuthToken: boolean;
  readonly healthAppName?: string;
  readonly invokeTimeoutMs: number;
  readonly supportsConnections: boolean;
  readonly enableAction: string;
  readonly statusHint: string;
  readonly appendStatusHintWhenMissing: boolean;
  readonly authRejectedHint?: string;
};

export const KNOWN_BACKENDS: readonly BackendConfig[] = [
  {
    name: 'dockit',
    displayName: 'DocKit',
    bundleId: 'club.geekfun.dockit',
    defaultPort: 9120,
    envVar: 'DOCKIT_MCP_PORT',
    requiresAuthToken: false,
    invokeTimeoutMs: DEFAULT_INVOKE_TIMEOUT_MS,
    supportsConnections: true,
    enableAction: 'enable MCP Bridge auto-start',
    statusHint: TRAY_STATUS_HINT,
    appendStatusHintWhenMissing: true,
  },
  {
    name: 'sqlkit',
    displayName: 'SqlKit',
    bundleId: 'club.geekfun.sqlkit',
    defaultPort: 9121,
    envVar: 'SQLKIT_MCP_PORT',
    requiresAuthToken: false,
    invokeTimeoutMs: DEFAULT_INVOKE_TIMEOUT_MS,
    supportsConnections: true,
    enableAction: 'enable MCP Bridge auto-start',
    statusHint: TRAY_STATUS_HINT,
    appendStatusHintWhenMissing: true,
  },
  {
    name: 'anyterm',
    displayName: 'AnyTerm',
    bundleId: 'club.geekfun.anyterm',
    defaultPort: 9122,
    envVar: 'ANYTERM_MCP_PORT',
    dataDirEnvVar: 'ANYTERM_MCP_DATA_DIR',
    requiresAuthToken: true,
    healthAppName: 'anyterm',
    invokeTimeoutMs: ANYTERM_INVOKE_TIMEOUT_MS,
    supportsConnections: false,
    enableAction: 'enable local MCP clients under Agents → Client access',
    statusHint: ANYTERM_ACCESS_HINT,
    appendStatusHintWhenMissing: false,
    authRejectedHint:
      'Verify local MCP client access is enabled under Agents → Client access and your subscription is active.',
  },
];

const BACKENDS_BY_NAME: Record<BackendName, BackendConfig> = Object.fromEntries(
  KNOWN_BACKENDS.map(cfg => [cfg.name, cfg]),
) as Record<BackendName, BackendConfig>;

export const getBackendConfig = (name: BackendName): BackendConfig => BACKENDS_BY_NAME[name];

export const displayName = (name: BackendName): string => getBackendConfig(name).displayName;

export const launchHint = (name: BackendName): string => {
  const app = displayName(name);
  if (process.platform === 'darwin') return `Launch ${app} with \`open -a ${app}\``;
  if (process.platform === 'win32') return `Launch ${app} from the Start menu`;
  return `Launch ${app} from your applications menu`;
};

export const appDataDir = (bundleId: string, platform = os.platform()): string => {
  const override = process.env.DATA_STUDIO_DATA_DIR;
  const home = override ?? os.homedir();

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

const discoverBackend = (cfg: BackendConfig): BackendInfo | null => {
  const dir = (cfg.dataDirEnvVar && process.env[cfg.dataDirEnvVar]) || appDataDir(cfg.bundleId);
  const backendInfo = (port: number): BackendInfo => ({
    name: cfg.name,
    port,
    baseUrl: `http://127.0.0.1:${port}`,
    ...(cfg.requiresAuthToken ? { accessToken: readAccessToken(dir) } : {}),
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

const readAccessToken = (dir: string): string | undefined => {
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
