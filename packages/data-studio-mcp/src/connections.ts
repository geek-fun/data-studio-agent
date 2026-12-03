import type { BackendClient } from './backends.js';
import { KNOWN_BACKENDS } from './discovery.js';

export type MergedConnection = {
  backend: string;
  id: unknown;
  name: string;
  type: string;
};

const supportsConnections = (backend: string): boolean => {
  const cfg = KNOWN_BACKENDS.find(b => b.name === backend);
  return cfg ? cfg.supportsConnections : true;
};

export const listConnections = async (
  clients: Map<string, BackendClient>,
): Promise<MergedConnection[]> => {
  const results = await Promise.all(
    [...clients.entries()]
      .filter(([backend]) => supportsConnections(backend))
      .map(async ([backend, client]) => {
        try {
          const { connections } = await client.listTools();
          return connections.map(conn => ({ backend, ...conn }));
        } catch {
          return [];
        }
      }),
  );
  return results.flat();
};
