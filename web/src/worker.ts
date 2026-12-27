/**
 * Runs the engine and does its I/O.
 *
 * The engine never waits. It works until it needs bytes it does not have, then returns a list
 * of ranges. This loop fetches them in parallel and steps the engine again as soon as any of
 * them arrives.
 */

import type { FromWorker, Progress, TableInfo, ToWorker } from "./protocol";

interface Exports {
  memory: WebAssembly.Memory;
  sip_init(): void;
  sip_alloc(len: number): number;
  sip_call(ptr: number, len: number): bigint;
  sip_supply(file: number, offset: number, ptr: number, len: number): void;
  sip_trace(): bigint;
}

interface Request {
  file: number;
  path: string;
  offset: number;
  len: number;
}

const send = (m: FromWorker) => postMessage(m);
const utf8 = new TextEncoder();
const text = new TextDecoder();
const localFiles = new Map<string, File>();

let sip: Exports;
let module: WebAssembly.Module;
let lake = "";
let panic = "";
/** Commands that rebuild the catalog if the engine has to be restarted. */
let catalog: object[] = [];

async function boot() {
  const instance = await WebAssembly.instantiate(module, {
    env: {
      now_ms: () => performance.now(),
      on_panic: (ptr: number, len: number) => {
        panic = text.decode(new Uint8Array(sip.memory.buffer, ptr, len));
      },
    },
  });
  sip = instance.exports as unknown as Exports;
  sip.sip_init();
}

function read(packed: bigint) {
  const value = BigInt.asUintN(64, packed);
  const bytes = new Uint8Array(sip.memory.buffer, Number(value >> 32n), Number(value & 0xffffffffn));
  return JSON.parse(text.decode(bytes));
}

function call(message: object): any {
  const bytes = utf8.encode(JSON.stringify(message));
  const ptr = sip.sip_alloc(bytes.length);
  new Uint8Array(sip.memory.buffer, ptr, bytes.length).set(bytes);
  const reply = read(sip.sip_call(ptr, bytes.length));
  if (reply.error) throw new Error(reply.error);
  return reply;
}

function supply(r: Request, bytes: Uint8Array) {
  const ptr = sip.sip_alloc(bytes.length);
  new Uint8Array(sip.memory.buffer, ptr, bytes.length).set(bytes);
  sip.sip_supply(r.file, r.offset, ptr, bytes.length);
}

async function fetchRange(r: Request, signal: AbortSignal): Promise<Uint8Array> {
  const local = localFiles.get(r.path);
  if (local) return new Uint8Array(await local.slice(r.offset, r.offset + r.len).arrayBuffer());
  for (let attempt = 0; ; attempt++) {
    try {
      const res = await fetch(r.path, { headers: { Range: `bytes=${r.offset}-${r.offset + r.len - 1}` }, signal });
      if (!res.ok) throw new Error(`The server answered ${res.status} for ${r.path}`);
      let bytes = new Uint8Array(await res.arrayBuffer());
      // A server that ignores the range sends the whole file.
      if (res.status === 200) bytes = bytes.slice(r.offset, r.offset + r.len);
      if (bytes.length !== r.len) throw new Error(`The server sent ${bytes.length} bytes instead of ${r.len}`);
      return bytes;
    } catch (e) {
      if (signal.aborted || attempt >= 2) throw e;
      await new Promise((done) => setTimeout(done, 300 * 2 ** attempt));
    }
  }
}

let abort = new AbortController();
let resume: (() => void) | null = null;

interface Io {
  downloaded: number;
  requests: number;
  networkMs: number;
}

/** Repeat a command until the engine reports it is done, feeding it the bytes it asks for. */
async function drive(command: object, io: Io, budget: number, id: number, tick: (reply: any) => void) {
  const signal = abort.signal;
  const queue: Request[] = [];
  const active = new Set<Promise<void>>();
  let failure: unknown = null;
  let busySince = 0;
  let planned = 0;

  const launch = () => {
    while (queue.length && active.size < 8) {
      const r = queue.shift()!;
      if (active.size === 0) busySince = performance.now();
      const job = fetchRange(r, signal)
        .then((bytes) => {
          if (signal.aborted) return;
          supply(r, bytes);
          io.downloaded += r.len;
          io.requests++;
        })
        .catch((e) => void (failure ??= e))
        .finally(() => {
          active.delete(job);
          if (active.size === 0) io.networkMs += performance.now() - busySince;
        });
      active.add(job);
    }
  };

  for (;;) {
    const reply = call(command);
    tick(reply);
    if (reply.status === "done") {
      await Promise.allSettled(active);
      return reply;
    }
    for (const r of (reply.requests ?? []) as Request[]) {
      queue.push(r);
      planned += r.len;
    }
    if (planned > budget) {
      send({ type: "budget", id, needed: planned });
      await new Promise<void>((done) => (resume = done));
      budget = Infinity;
    }
    launch();
    if (reply.status === "pending" && active.size) await Promise.race(active);
    // Let messages in, so that Stop works during long computations.
    else await new Promise((done) => setTimeout(done));
    if (signal.aborted) throw new Error("Stopped");
    if (failure) throw failure;
    launch();
  }
}

async function run(m: Extract<ToWorker, { type: "run" }>) {
  const start = performance.now();
  const io: Io = { downloaded: 0, requests: 0, networkMs: 0 };
  const started = call({ cmd: "start", sql: m.sql, options: m.options, cap: 1000 });
  send({ type: "plan", id: m.id, plan: started.plan, text: started.text, explain: started.explain });
  if (started.explain) return;
  let shown = 0;
  let bytesRead = 0;
  const progress = (): Progress => ({ bytesRead, downloaded: io.downloaded, requests: io.requests, ms: performance.now() - start, trace: null });
  const done = await drive({ cmd: "step", budget_ms: 24 }, io, m.budget, m.id, (reply) => {
    bytesRead = reply.bytes_read;
    const now = performance.now();
    if (reply.status !== "done" && now - shown > 90) {
      shown = now;
      send({ type: "progress", id: m.id, progress: { ...progress(), trace: read(sip.sip_trace()) } });
    }
  });
  send({
    type: "result",
    id: m.id,
    result: {
      ...progress(),
      columns: started.columns,
      rows: done.rows,
      totalRows: done.total_rows,
      nodes: done.nodes,
      trace: done.trace,
      networkMs: io.networkMs,
    },
  });
}

async function get(path: string) {
  const res = await fetch(path);
  if (!res.ok) throw new Error(`Could not load ${path} (${res.status})`);
  return res.text();
}

async function init(m: Extract<ToWorker, { type: "init" }>) {
  lake = m.lake;
  const [bytes, list] = await Promise.all([fetch(m.wasm).then((r) => r.arrayBuffer()), get(`${lake}/catalog.json`)]);
  module = await WebAssembly.compile(bytes);
  await boot();
  const tables: TableInfo[] = [];
  const history: Record<string, any> = {};
  const entries = Object.entries(JSON.parse(list) as Record<string, { commits: number }>);
  const logs = await Promise.all(
    entries.map(([name, t]) =>
      Promise.all(
        Array.from({ length: t.commits }, (_, v) => get(`${lake}/${name}/_delta_log/${String(v).padStart(20, "0")}.json`)),
      ),
    ),
  );
  entries.forEach(([name], i) => {
    const command = { cmd: "add_delta", name, base: `${lake}/${name}`, commits: logs[i] };
    const r = call(command);
    catalog.push(command);
    tables.push(r.table);
    history[name] = r.history;
  });
  send({ type: "ready", tables, history });
}

async function open(m: Extract<ToWorker, { type: "open" }>) {
  let path: string;
  let size: number;
  if (typeof m.source === "string") {
    path = m.source;
    const res = await fetch(path, { method: "HEAD" }).catch(() => {
      throw new Error("The server did not allow this page to read the file. It needs to send CORS headers");
    });
    if (!res.ok) throw new Error(`The server answered ${res.status}`);
    size = Number(res.headers.get("Content-Length"));
    if (!size) throw new Error("The server did not say how large the file is");
  } else {
    path = `local:${m.id}:${m.source.name}`;
    size = m.source.size;
    localFiles.set(path, m.source);
  }
  const command = { cmd: "add_parquet", name: m.name, path, size };
  const io: Io = { downloaded: 0, requests: 0, networkMs: 0 };
  const r = await drive(command, io, Infinity, m.id, () => {});
  catalog.push(command);
  send({ type: "opened", id: m.id, table: r.table, skipped: r.skipped });
}

/** After a trap the instance is unusable, so start a new one with the same tables. */
async function recover(error: unknown) {
  if (!(error instanceof WebAssembly.RuntimeError)) return error instanceof Error ? error.message : String(error);
  const why = panic || error.message;
  panic = "";
  await boot();
  for (const c of catalog) {
    await drive(c, { downloaded: 0, requests: 0, networkMs: 0 }, Infinity, -1, () => {}).catch(() => {});
  }
  return `The engine crashed and was restarted: ${why}`;
}

let chain: Promise<void> = Promise.resolve();

onmessage = ({ data: m }: MessageEvent<ToWorker>) => {
  if (m.type === "continue") return resume?.();
  if (m.type === "cancel") {
    abort.abort();
    return resume?.();
  }
  // One job at a time. The engine holds a single running query.
  chain = chain.then(async () => {
    abort = new AbortController();
    try {
      if (m.type === "init") await init(m);
      else if (m.type === "run") await run(m);
      else await open(m);
    } catch (e) {
      const error = await recover(e);
      if (m.type === "init") send({ type: "failed", error });
      else send({ type: "error", id: m.id, error });
    }
  });
};
