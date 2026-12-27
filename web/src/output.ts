import { cell, count, el, ms } from "./format";
import type { PlanNode, Result } from "./protocol";

const NUMERIC = new Set(["BIGINT", "DOUBLE"]);
const SVG = "http://www.w3.org/2000/svg";

function svg(tag: string, attrs: Record<string, string | number>, text = "") {
  const e = document.createElementNS(SVG, tag);
  for (const [k, v] of Object.entries(attrs)) e.setAttribute(k, String(v));
  e.textContent = text;
  return e;
}

/** A line chart, when the result is an ordered series with one or two measures. */
function chart(r: Result): Element | null {
  const measures = r.columns.map((c, i) => ({ ...c, i })).slice(1);
  const n = r.rows.length;
  const first = r.columns[0];
  const xs = r.rows.map((row) => (typeof row[0] === "number" ? row[0] : Date.parse(`${String(row[0]).replace(" ", "T")}${String(row[0]).length > 10 ? "Z" : ""}`)));
  const ordered = xs.every((x, i) => Number.isFinite(x) && (i === 0 || x > xs[i - 1]));
  if (n < 6 || n > 400 || r.totalRows > n || measures.length < 1 || measures.length > 2) return null;
  if (!ordered || !["DATE", "TIMESTAMP", "BIGINT"].includes(first.type) || !measures.every((m) => NUMERIC.has(m.type))) return null;

  const [W, H, L, R, T, B] = [760, 250, 48, 96, 14, 28];
  const values = r.rows.flatMap((row) => measures.map((m) => row[m.i])).filter((v): v is number => typeof v === "number");
  if (!values.length) return null;
  const top = Math.max(...values, 0);
  const low = Math.min(...values, 0);
  const step = 10 ** Math.floor(Math.log10((top - low || 1) / 3));
  const tick = [1, 2, 5, 10].map((k) => k * step).find((s) => (top - low) / s <= 5)!;
  const [y0, y1] = [Math.floor(low / tick) * tick, Math.ceil(top / tick) * tick];
  const x = (v: number) => L + ((v - xs[0]) / (xs[n - 1] - xs[0])) * (W - L - R);
  const y = (v: number) => T + (1 - (v - y0) / (y1 - y0 || 1)) * (H - T - B);
  const label = (i: number) => cell(r.rows[i][0], first.type);

  const g = svg("svg", { viewBox: `0 0 ${W} ${H}`, role: "img", "aria-label": `${measures.map((m) => m.name).join(" and ")} by ${first.name}. The table below has the values.` });
  for (let v = y0; v <= y1 + tick / 2; v += tick) {
    g.append(svg("line", { x1: L, x2: W - R, y1: y(v), y2: y(v), class: "grid" }));
    g.append(svg("text", { x: L - 8, y: y(v) + 4, "text-anchor": "end" }, v.toLocaleString("en-US", { maximumFractionDigits: 6 })));
  }
  const every = Math.ceil(n / 7);
  for (let i = 0; i < n; i += every) g.append(svg("text", { x: x(xs[i]), y: H - 8, "text-anchor": "middle" }, label(i)));

  const ends: number[] = [];
  measures.forEach((m, k) => {
    let d = "";
    let pen = false;
    r.rows.forEach((row, i) => {
      const v = row[m.i];
      if (typeof v !== "number") return void (pen = false);
      d += `${pen ? "L" : "M"}${x(xs[i]).toFixed(1)} ${y(v).toFixed(1)}`;
      pen = true;
    });
    g.append(svg("path", { d, class: `line s${k}` }));
    const last = r.rows.findLast((row) => typeof row[m.i] === "number")!;
    let at = y(last[m.i] as number) + 4;
    if (ends.length && Math.abs(ends[0] - at) < 15) at = at < ends[0] ? ends[0] - 15 : ends[0] + 15;
    ends.push(at);
    g.append(svg("rect", { x: W - R + 8, y: at - 5.5, width: 10, height: 3, class: `key s${k}` }));
    g.append(svg("text", { x: W - R + 22, y: at }, m.name));
  });

  const cross = svg("line", { y1: T, y2: H - B, class: "cross", visibility: "hidden" });
  const dots = measures.map((_, k) => svg("circle", { r: 4.5, class: `dot s${k}`, visibility: "hidden" }));
  g.append(cross, ...dots);
  const tip = document.getElementById("tip")!;
  const hide = () => {
    tip.hidden = true;
    [cross, ...dots].forEach((e) => e.setAttribute("visibility", "hidden"));
  };
  g.addEventListener("pointermove", (e) => {
    const p = e as PointerEvent;
    const box = g.getBoundingClientRect();
    const at = ((p.clientX - box.x) / box.width) * W;
    let i = 0;
    xs.forEach((v, k) => Math.abs(x(v) - at) < Math.abs(x(xs[i]) - at) && (i = k));
    cross.setAttribute("x1", String(x(xs[i])));
    cross.setAttribute("x2", String(x(xs[i])));
    cross.setAttribute("visibility", "visible");
    measures.forEach((m, k) => {
      const v = r.rows[i][m.i];
      dots[k].setAttribute("visibility", typeof v === "number" ? "visible" : "hidden");
      if (typeof v === "number") {
        dots[k].setAttribute("cx", String(x(xs[i])));
        dots[k].setAttribute("cy", String(y(v)));
      }
    });
    tip.replaceChildren(el("strong", {}, `${first.name} ${label(i)}`), ...measures.map((m) => el("div", {}, `${m.name}: ${cell(r.rows[i][m.i], m.type)}`)));
    tip.hidden = false;
    tip.style.left = `${Math.min(p.clientX + 14, innerWidth - tip.offsetWidth - 8)}px`;
    tip.style.top = `${p.clientY + 16}px`;
  });
  g.addEventListener("pointerleave", hide);
  return el("figure", {}, g);
}

/** Drop the time of day from columns where it is always midnight, as after date_trunc. */
function trimMidnight(r: Result) {
  r.columns.forEach((c, i) => {
    const midnight = / 00:00:00$/;
    if (c.type !== "TIMESTAMP" || !r.rows.every((row) => row[i] === null || midnight.test(String(row[i])))) return;
    for (const row of r.rows) if (row[i] !== null) row[i] = String(row[i]).replace(midnight, "");
  });
}

export function renderRows(root: HTMLElement, r: Result) {
  trimMidnight(r);
  const kind = r.columns.map((c) => (NUMERIC.has(c.type) ? "num" : c.type === "DATE" || c.type === "TIMESTAMP" ? "when" : ""));
  const head = el("tr", {}, ...r.columns.map((c, i) => el("th", { scope: "col", class: kind[i], title: c.type }, c.name)));
  const body = r.rows.map((row) =>
    el("tr", {}, ...row.map((v, i) => el("td", { class: `${kind[i]}${v === null ? " null" : ""}` }, cell(v, r.columns[i].type)))),
  );
  const parts: Element[] = [];
  const c = chart(r);
  if (c) parts.push(c);
  parts.push(el("div", { class: "scroll" }, el("table", {}, el("thead", {}, head), el("tbody", {}, ...body))));
  if (!r.rows.length) parts.push(el("p", { class: "note" }, "No rows matched."));
  if (r.totalRows > r.rows.length) parts.push(el("p", { class: "note" }, `Showing the first ${count(r.rows.length)} of ${count(r.totalRows)} rows.`));
  root.replaceChildren(...parts);
}

export function renderPlan(root: HTMLElement, plan: PlanNode, nodes?: [number, number][]) {
  // Times include the operators below, so subtract those to get each one's own share.
  const own = (n: PlanNode): number => (nodes ? Math.max(0, nodes[n.id][1] - n.children.reduce((s, c) => s + nodes[c.id][1], 0)) : 0);
  const all: PlanNode[] = [];
  const walk = (n: PlanNode) => (all.push(n), n.children.forEach(walk));
  walk(plan);
  const total = all.reduce((s, n) => s + own(n), 0) || 1;
  const item = (n: PlanNode): HTMLElement => {
    const facts = nodes ? [el("span", { class: "facts" }, `${count(nodes[n.id][0])} rows, ${ms(own(n))}`)] : [];
    const bar = el("i", { class: "bar" });
    bar.style.width = `${(100 * own(n)) / total}%`;
    const kids = n.children.length ? [el("ul", {}, ...n.children.map(item))] : [];
    return el("li", {}, el("div", { class: "node" }, el("b", {}, n.op), ...facts, el("span", { class: "detail" }, n.detail), ...(nodes ? [bar] : [])), ...kids);
  };
  root.replaceChildren(
    el("p", { class: "note" }, "Rows flow from the innermost operators outwards. Times are compute only, without waiting for the network."),
    el("ul", { class: "tree" }, item(plan)),
  );
}
