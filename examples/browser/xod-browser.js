// Browser loader for XOD databases declared via <link rel="xod" name="..." href="...xodx"> (PLAN-044).
// Supports both full `.xodx` fetch (`open`) and HTTP Range-Request Central Directory inspection (`inspectRange`).
import init, { WasmDatabase } from './pkg/xod_wasm.js';

let initPromise = null;

async function ensureInit() {
  if (!initPromise) {
    initPromise = init();
  }
  await initPromise;
}

function resolveHref(nameOrUrl) {
  const link =
    document.querySelector(`link[rel="xod"][name="${CSS.escape(nameOrUrl)}"]`) ||
    document.querySelector(`link[rel="xod"][id="${CSS.escape(nameOrUrl)}"]`);
  return link ? link.getAttribute('href') : nameOrUrl;
}

function wrapDb(raw) {
  return {
    query(sql, params) {
      if (params !== undefined && params !== null) {
        return JSON.parse(raw.query_with_params_json(sql, JSON.stringify(params)));
      }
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

/**
 * Opens a XOD database declared by `<link rel="xod" name="..." href="...">` or directly by URL.
 * @param {string} nameOrUrl
 * @param {{ password?: string, applicationKey?: string }} [options]
 */
export async function open(nameOrUrl, options = {}) {
  await ensureInit();
  const href = resolveHref(nameOrUrl);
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
  return wrapDb(raw);
}

/**
 * Reads only the ZIP End-of-Central-Directory & Central Directory of a remote `.xodx` file
 * via HTTP `Range` requests, returning its file catalog (`name`, `compressedSize`, `uncompressedSize`,
 * `localHeaderOffset`) without downloading the entire archive (PLAN-044).
 *
 * Callers can then fetch individual `.xtab` / `.xidx` / `.xpag` entries selectively by byte range.
 * @param {string} nameOrUrl
 */
export async function inspectXodxRange(nameOrUrl) {
  const href = resolveHref(nameOrUrl);
  const head = await fetch(href, { method: 'HEAD' });
  if (!head.ok) {
    throw new Error(`HEAD ${href} failed: HTTP ${head.status}`);
  }
  const totalSize = Number(head.headers.get('content-length') || 0);
  if (!totalSize) {
    throw new Error(`Server did not return Content-Length for ${href}`);
  }

  const tailLen = Math.min(totalSize, 65557);
  const tailStart = totalSize - tailLen;
  const tailResp = await fetch(href, {
    headers: { Range: `bytes=${tailStart}-${totalSize - 1}` },
  });
  if (tailResp.status !== 206 && tailResp.status !== 200) {
    throw new Error(`Range request failed for ${href}: HTTP ${tailResp.status}`);
  }
  const tail = new Uint8Array(await tailResp.arrayBuffer());
  const dv = new DataView(tail.buffer, tail.byteOffset, tail.byteLength);

  // Locate End of Central Directory signature 0x06054b50
  let eocd = -1;
  for (let i = tail.length - 22; i >= 0; i--) {
    if (dv.getUint32(i, true) === 0x06054b50) {
      eocd = i;
      break;
    }
  }
  if (eocd < 0) {
    throw new Error(`Not a valid .xodx ZIP archive: missing EOCD`);
  }

  const cdCount = dv.getUint16(eocd + 10, true);
  const cdSize = dv.getUint32(eocd + 12, true);
  const cdOffset = dv.getUint32(eocd + 16, true);

  let cdBuf;
  if (cdOffset >= tailStart) {
    cdBuf = tail.subarray(cdOffset - tailStart, cdOffset - tailStart + cdSize);
  } else {
    const cdResp = await fetch(href, {
      headers: { Range: `bytes=${cdOffset}-${cdOffset + cdSize - 1}` },
    });
    cdBuf = new Uint8Array(await cdResp.arrayBuffer());
  }

  const cdView = new DataView(cdBuf.buffer, cdBuf.byteOffset, cdBuf.byteLength);
  const decoder = new TextDecoder('utf-8');
  const entries = [];
  let p = 0;
  for (let i = 0; i < cdCount && p + 46 <= cdBuf.length; i++) {
    if (cdView.getUint32(p, true) !== 0x02014b50) break;
    const method = cdView.getUint16(p + 10, true);
    const compressedSize = cdView.getUint32(p + 20, true);
    const uncompressedSize = cdView.getUint32(p + 24, true);
    const nameLen = cdView.getUint16(p + 28, true);
    const extraLen = cdView.getUint16(p + 30, true);
    const commentLen = cdView.getUint16(p + 32, true);
    const localHeaderOffset = cdView.getUint32(p + 42, true);
    const name = decoder.decode(cdBuf.subarray(p + 46, p + 46 + nameLen));
    entries.push({ name, method, compressedSize, uncompressedSize, localHeaderOffset });
    p += 46 + nameLen + extraLen + commentLen;
  }

  return { href, totalSize, entries };
}
