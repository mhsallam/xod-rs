// Browser loader for XOD databases declared via <link rel="xod" name="..." href="...xodx"> (PLAN-044).
import init, { WasmDatabase } from './pkg/xod_wasm.js';

let initPromise = null;

async function ensureInit() {
  if (!initPromise) {
    initPromise = init();
  }
  await initPromise;
}

/**
 * Opens a XOD database declared by `<link rel="xod" name="..." href="...">` or directly by URL.
 * @param {string} nameOrUrl - Either the `name` attribute of a `<link rel="xod">` tag, or a URL to a `.xodx` file.
 * @param {{ password?: string, applicationKey?: string }} [options]
 */
export async function open(nameOrUrl, options = {}) {
  await ensureInit();
  let href = nameOrUrl;
  const link =
    document.querySelector(`link[rel="xod"][name="${CSS.escape(nameOrUrl)}"]`) ||
    document.querySelector(`link[rel="xod"][id="${CSS.escape(nameOrUrl)}"]`);
  if (link) {
    href = link.getAttribute('href');
  }
  const resp = await fetch(href);
  if (!resp.ok) {
    throw new Error(`Failed to fetch ${href}: HTTP ${resp.status}`);
  }
  const bytes = new Uint8Array(await resp.arrayBuffer());
  const raw = WasmDatabase.open_xodx(
    bytes,
    options.password ?? null,
    options.applicationKey ?? null
  );
  return {
    query(sql) {
      return JSON.parse(raw.query_json(sql));
    },
    stats() {
      return JSON.parse(raw.stats_json());
    },
    tables() {
      return JSON.parse(raw.tables_json());
    },
    verifyIndexes() {
      return JSON.parse(raw.verify_indexes_json());
    },
    free() {
      raw.free();
    },
  };
}
