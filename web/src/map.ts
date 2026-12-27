/**
 * The read map. Every file is a block. Inside an opened file, columns are stripes as wide as
 * their share of the bytes and row groups are stacked, so the lit part of a block is the part
 * of the file that was read.
 */

import { bytes, count, el, percent } from "./format";
import type { FileTrace, TableInfo } from "./protocol";

const REASON: Record<string, string> = {
  skipped_by_log: "Skipped: the Delta log shows it cannot match",
  skipped_by_footer: "Skipped: footer statistics show it cannot match",
  skipped_by_pages: "Skipped: the page index shows no page can match",
  skipped_by_join: "Skipped: no key from the other side of the join is in range",
  unread: "Not opened",
  opened: "Opened",
  read: "Read",
};

const tip = document.getElementById("tip")!;

function css(name: string) {
  return getComputedStyle(document.documentElement).getPropertyValue(name).trim();
}

function shortDate(label: string) {
  if (!label) return "";
  const [y, m] = label.split("-");
  const month = "JanFebMarAprMayJunJulAugSepOctNovDec".substr((Number(m) - 1) * 3, 3);
  return m === "01" ? `${month} ${y}` : month;
}

export interface MapTable {
  name: string;
  files: FileTrace[];
}

export function emptyTrace(t: TableInfo): MapTable {
  return {
    name: t.name,
    files: t.files.map((f) => ({
      table: t.name, path: f.path, label: f.label, size: f.size, rows: f.rows ?? 0, state: "unread", names: [], groups: [],
    })),
  };
}

export function byTable(trace: FileTrace[]): MapTable[] {
  const out: MapTable[] = [];
  const seen = new Set<string>();
  for (const f of trace) {
    // The same alias can be scanned twice, for instance in a UNION. Start a new block then.
    const last = out.at(-1);
    const key = `${f.table}\n${f.path}`;
    if (last?.name === f.table && !seen.has(key)) last.files.push(f);
    else {
      seen.clear();
      out.push({ name: f.table, files: [f] });
    }
    seen.add(key);
  }
  return out.sort((a, b) => size(b) - size(a));
}

const size = (t: MapTable) => t.files.reduce((n, f) => n + f.size, 0);

function draw(canvas: HTMLCanvasElement, f: FileTrace) {
  const scale = devicePixelRatio || 1;
  const [w, h] = [canvas.clientWidth, canvas.clientHeight];
  canvas.width = w * scale;
  canvas.height = h * scale;
  const g = canvas.getContext("2d")!;
  g.scale(scale, scale);
  const [off, line, on] = [css("--unread"), css("--panel"), css("--read")];
  g.fillStyle = off;
  g.fillRect(0, 0, w, h);
  if (!f.groups.length) return;
  const rows = f.groups.reduce((n, r) => n + r.rows, 0) || 1;
  const sizes = f.names.map((_, c) => f.groups.reduce((n, r) => n + r.sizes[c], 0));
  const total = sizes.reduce((a, b) => a + b, 0) || 1;
  const x = [0];
  sizes.forEach((s) => x.push(x.at(-1)! + (s / total) * w));
  let y = 0;
  const lit: [number, number, number, number][] = [];
  for (const r of f.groups) {
    const height = (r.rows / rows) * h;
    for (const [c, , ranges] of r.reads) {
      for (const [a, b] of ranges) lit.push([x[c], y + (a / r.rows) * height, x[c + 1] - x[c], ((b - a) / r.rows) * height]);
    }
    y += height;
    g.fillStyle = line;
    if (y < h - 1) g.fillRect(0, y - 0.5, w, 1);
  }
  g.fillStyle = line;
  for (const at of x.slice(1, -1)) g.fillRect(at - 0.25, 0, 0.5, h);
  // A single page can be thinner than a pixel. Keep it visible.
  g.fillStyle = on;
  for (const [a, b, c, d] of lit) g.fillRect(a, Math.min(b, h - 1.5), Math.max(c, 1.5), Math.max(d, 1.5));
}

function describe(f: FileTrace, px: number, py: number): (Node | string)[] {
  const title = el("strong", {}, f.label ? `File from ${f.label}` : f.path.split("/").pop()!);
  const facts = `${bytes(f.size)}, ${count(f.rows)} rows`;
  if (!f.groups.length) return [title, el("div", {}, facts), el("div", {}, REASON[f.state])];
  const rows = f.groups.reduce((n, r) => n + r.rows, 0) || 1;
  let y = 0;
  const at = f.groups.findIndex((r) => (y += r.rows / rows) >= py);
  const group = f.groups[Math.max(at, 0)];
  const sizes = f.names.map((_, c) => f.groups.reduce((n, r) => n + r.sizes[c], 0));
  const total = sizes.reduce((a, b) => a + b, 0) || 1;
  let x = 0;
  const col = Math.max(sizes.findIndex((s) => (x += s / total) >= px), 0);
  const read = group.reads.find((r) => r[0] === col);
  const status = group.state !== "read"
    ? REASON[group.state]
    : read ? `Read ${bytes(read[1])} of ${bytes(group.sizes[col])}` : "Not read: the query did not need it here";
  return [title, el("div", {}, facts), el("div", {}, `Column ${f.names[col]}, row group ${at + 1} of ${f.groups.length}`), el("div", {}, status)];
}

export class ReadMap {
  private canvases: { canvas: HTMLCanvasElement; file: FileTrace }[] = [];
  private shape = "";

  constructor(private root: HTMLElement) {
    new ResizeObserver(() => this.paint()).observe(root);
    matchMedia("(prefers-color-scheme: dark)").addEventListener("change", () => this.paint());
    root.addEventListener("pointermove", (e) => this.hover(e));
    root.addEventListener("pointerleave", () => (tip.hidden = true));
  }

  show(tables: MapTable[]) {
    // Rebuild the page only when the set of files changes. Otherwise repaint in place.
    const shape = JSON.stringify(tables.map((t) => [t.name, t.files.map((f) => f.path)]));
    if (shape !== this.shape) {
      this.shape = shape;
      this.canvases = [];
      this.root.replaceChildren(...tables.map((t) => this.table(t, size(tables[0]))));
    } else {
      const files = tables.flatMap((t) => t.files);
      this.canvases.forEach((c, i) => (c.file = files[i]));
    }
    this.paint();
  }

  private table(t: MapTable, largest: number) {
    const small = size(t) < largest / 50;
    const blocks = t.files.map((file) => {
      const canvas = el("canvas", { role: "img" }) as HTMLCanvasElement;
      this.canvases.push({ canvas, file });
      return el("div", { class: "block" }, canvas, ...(t.files.length > 1 ? [el("span", {}, shortDate(file.label))] : []));
    });
    const files = `${t.files.length} file${t.files.length === 1 ? "" : "s"}`;
    const caption = el("p", {}, el("b", {}, t.name), ` ${bytes(size(t))} in ${files}${small ? ", not to scale" : ""}`);
    return el("div", { class: `table ${small ? "small" : t.files.length > 1 ? "many" : "one"}` }, caption, el("div", { class: "blocks" }, ...blocks));
  }

  private paint() {
    for (const { canvas, file } of this.canvases) {
      draw(canvas, file);
      const read = file.groups.reduce((n, g) => n + g.reads.reduce((m, r) => m + r[1], 0), 0);
      canvas.setAttribute("aria-label", `${file.label || "File"}: ${percent(read, file.size)} read. ${REASON[file.state]}`);
      canvas.parentElement!.classList.toggle("skipped", file.state.startsWith("skipped"));
    }
  }

  private hover(e: PointerEvent) {
    const hit = this.canvases.find((c) => c.canvas === e.target);
    tip.hidden = !hit;
    if (!hit) return;
    const box = hit.canvas.getBoundingClientRect();
    tip.replaceChildren(...describe(hit.file, (e.clientX - box.x) / box.width, (e.clientY - box.y) / box.height));
    const left = Math.min(e.clientX + 14, innerWidth - tip.offsetWidth - 8);
    const below = e.clientY + 18;
    tip.style.left = `${Math.max(8, left)}px`;
    tip.style.top = `${below + tip.offsetHeight > innerHeight ? e.clientY - tip.offsetHeight - 12 : below}px`;
  }
}
