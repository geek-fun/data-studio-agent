import { execFileSync, spawnSync } from 'node:child_process';
import { appendFileSync, readFileSync, writeFileSync } from 'node:fs';
import { setTimeout as delay } from 'node:timers/promises';

const packagePath = 'packages/data-studio-mcp';
const packageFile = `${packagePath}/package.json`;
const serverFile = `${packagePath}/server.json`;
const git = (...args) => execFileSync('git', args, { encoding: 'utf8' }).trim();
const readAt = (commit, path) => JSON.parse(git('show', `${commit}:${path}`));
const { name, version, mcpName } = JSON.parse(readFileSync(packageFile, 'utf8'));
const tag = `data-studio-mcp-v${version}`;

const npmVersion = () => {
  const result = spawnSync(
    'npm',
    [
      'view', `${name}@${version}`, 'version', 'gitHead', 'mcpName', '--json',
      '--prefer-online', '--fetch-retries=1', '--fetch-retry-mintimeout=1000', '--fetch-timeout=10000',
    ],
    { encoding: 'utf8' },
  );
  if (result.error) throw result.error;
  const record = JSON.parse(result.stdout || 'null');
  if (result.status !== 0) {
    if (record?.error?.code === 'E404') return null;
    throw new Error(result.stderr.trim() || 'npm version lookup failed');
  }
  if (record?.version !== version || record.mcpName !== mcpName || !/^[a-f0-9]{40}$/.test(record.gitHead)) {
    throw new Error(`npm metadata for ${name}@${version} is missing the expected version, MCP name, or source commit`);
  }
  return record;
};

const prepareDescriptor = (commit) => {
  const descriptor = readAt(commit, serverFile);
  const npmPackage = descriptor.packages?.find(
    pkg => pkg.registryType === 'npm' && pkg.identifier === name,
  );
  if (descriptor.name !== mcpName || !npmPackage) {
    throw new Error('server.json must match the MCP name and npm package in package.json');
  }
  descriptor.version = version;
  npmPackage.version = version;
  writeFileSync(serverFile, `${JSON.stringify(descriptor, null, 2)}\n`);
};

const checkVersion = () => {
  const before = process.env.BEFORE_SHA;
  const unchanged = before && !/^0+$/.test(before) && readAt(before, packageFile).version === version;
  console.log(unchanged ? `MCP version ${version} is unchanged` : `MCP release version ${version}`);
  appendFileSync(process.env.GITHUB_OUTPUT, `version=${version}\nshould_release=${!unchanged}\n`);
};

const plan = () => {
  const head = git('rev-parse', 'HEAD');
  const published = npmVersion();
  const source = published?.gitHead ?? head;
  if (published) {
    git('merge-base', '--is-ancestor', source, head);
    const publishedManifest = readAt(source, packageFile);
    if (publishedManifest.name !== name || publishedManifest.version !== version || publishedManifest.mcpName !== mcpName) {
      throw new Error(`Published npm source ${source} has different package metadata`);
    }
    console.log(`${name}@${version} is already on npm, resuming from ${source}`);
  }

  if (git('tag', '--list', tag) && git('rev-parse', `refs/tags/${tag}^{commit}`) !== source) {
    throw new Error(`${tag} already points to a different commit`);
  }

  prepareDescriptor(source);
  appendFileSync(
    process.env.GITHUB_OUTPUT,
    `source=${source}\npublish_npm=${!published}\n`,
  );
};

const waitForNpm = async (source) => {
  for (let attempt = 1; attempt <= 24; attempt += 1) {
    const published = npmVersion();
    if (published) {
      if (published.gitHead !== source) {
        throw new Error(`${name}@${version} was published from ${published.gitHead}, expected ${source}`);
      }
      console.log(`${name}@${version} is available from ${source}`);
      return;
    }
    if (attempt < 24) await delay(5000);
  }
  throw new Error(`${name}@${version} did not become visible on npm`);
};

const registryStatus = () => {
  const url = `https://registry.modelcontextprotocol.io/v0.1/servers/${encodeURIComponent(mcpName)}/versions/${encodeURIComponent(version)}`;
  const response = execFileSync(
    'curl',
    ['--silent', '--show-error', '--retry', '3', '--max-time', '15', '--write-out', '\n%{http_code}', url],
    { encoding: 'utf8' },
  );
  const statusStart = response.lastIndexOf('\n');
  const status = response.slice(statusStart + 1);
  if (status === '404') return false;
  if (status !== '200') throw new Error(`MCP Registry lookup returned HTTP ${status}`);
  const { server } = JSON.parse(response.slice(0, statusStart));
  if (
    server?.name !== mcpName ||
    server.version !== version ||
    !server.packages?.some(
      pkg => pkg.registryType === 'npm' && pkg.identifier === name && pkg.version === version,
    )
  ) {
    throw new Error('The published MCP Registry entry has different package metadata');
  }
  return true;
};

const [command, source] = process.argv.slice(2);
switch (command) {
  case 'check-version':
    checkVersion();
    break;
  case 'plan':
    plan();
    break;
  case 'wait-npm':
    await waitForNpm(source);
    break;
  case 'registry-status':
    console.log(registryStatus());
    break;
  default:
    throw new Error(`Unknown MCP release command: ${command}`);
}
