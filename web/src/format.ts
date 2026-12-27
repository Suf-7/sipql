import type { Cell } from "./protocol";

export function bytes(n: number): string {
  if (n < 1000) return `${n} bytes`;
  if (n < 1e6) return `${(n / 1e3).toFixed(n < 1e4 ? 1 : 0)} KB`;
  if (n < 1e9) return `${(n / 1e6).toFixed(n < 1e8 ? 1 : 0)} MB`;
  return `${(n / 1e9).toFixed(2)} GB`;
}

export function ms(n: number): string {
  return n < 1000 ? `${Math.round(n)} ms` : `${(n / 1000).toFixed(1)} s`;
}

export function percent(part: number, whole: number): string {
  const p = whole ? (100 * part) / whole : 0;
  if (p === 0) return "0%";
  if (p < 0.01) return "under 0.01%";
  return `${p < 1 ? p.toFixed(2) : p < 10 ? p.toFixed(1) : Math.round(p)}%`;
}

export const count = (n: number) => n.toLocaleString("en-US");

export function cell(v: Cell, type: string): string {
  if (v === null) return "NULL";
  if (typeof v !== "number") return String(v);
  if (type !== "DOUBLE") return count(v);
  return v.toLocaleString("en-US", { maximumFractionDigits: Math.abs(v) < 1 ? 4 : 2 });
}

/** Create an element. Strings become text nodes, so data is never parsed as HTML. */
export function el(tag: string, props: Record<string, string | boolean> = {}, ...children: (Node | string)[]): HTMLElement {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(props)) {
    if (typeof v === "boolean") e.toggleAttribute(k, v);
    else e.setAttribute(k, v);
  }
  e.append(...children);
  return e;
}
