import { copyFileSync, createReadStream, existsSync, statSync } from "node:fs";
import type { IncomingMessage, ServerResponse } from "node:http";
import { join, normalize } from "node:path";
import { defineConfig } from "vite";

const root = import.meta.dirname;
const wasm = join(root, "../target/wasm32-unknown-unknown/release/sipql.wasm");
const lake = join(root, "../data/lake");

/** Serve data/lake at /lake with range requests, as the static host does in production. */
function serveLake(req: IncomingMessage, res: ServerResponse, next: () => void) {
  const path = decodeURIComponent((req.url ?? "").split("?")[0]);
  const file = normalize(join(lake, path));
  if (!file.startsWith(lake) || !existsSync(file) || !statSync(file).isFile()) return next();
  const size = statSync(file).size;
  const range = /^bytes=(\d+)-(\d+)$/.exec(req.headers.range ?? "");
  res.setHeader("Accept-Ranges", "bytes");
  if (!range) {
    res.setHeader("Content-Length", size);
    return void createReadStream(file).pipe(res);
  }
  const [start, end] = [Number(range[1]), Math.min(Number(range[2]), size - 1)];
  res.writeHead(206, { "Content-Range": `bytes ${start}-${end}/${size}`, "Content-Length": end - start + 1 });
  createReadStream(file, { start, end }).pipe(res);
}

export default defineConfig({
  base: "./",
  build: { target: "es2022" },
  plugins: [
    {
      name: "sipql",
      buildStart() {
        if (existsSync(wasm)) copyFileSync(wasm, join(root, "public/sipql.wasm"));
      },
      configureServer: (s) => void s.middlewares.use("/lake", serveLake),
      configurePreviewServer: (s) => void s.middlewares.use("/lake", serveLake),
    },
  ],
});
