/** Messages between the page and the worker, and the JSON the engine produces. */

export interface Column {
  name: string;
  type: string;
}

export interface TableInfo {
  name: string;
  version: number | null;
  rows: number;
  bytes: number;
  columns: Column[];
  files: { path: string; size: number; rows: number | null; label: string }[];
}

export interface PlanNode {
  id: number;
  op: string;
  detail: string;
  children: PlanNode[];
}

export interface GroupTrace {
  rows: number;
  state: "read" | "skipped_by_footer" | "skipped_by_pages" | "skipped_by_join";
  sizes: number[];
  /** column, bytes read, row ranges read */
  reads: [number, number, [number, number][]][];
}

export interface FileTrace {
  table: string;
  path: string;
  label: string;
  size: number;
  rows: number;
  state: "unread" | "opened" | "skipped_by_log" | "skipped_by_join";
  names: string[];
  groups: GroupTrace[];
}

export type Cell = string | number | boolean | null;

export interface Progress {
  bytesRead: number;
  downloaded: number;
  requests: number;
  ms: number;
  trace: FileTrace[] | null;
}

export interface Result extends Progress {
  columns: Column[];
  rows: Cell[][];
  totalRows: number;
  /** [rows produced, inclusive milliseconds] by plan node id */
  nodes: [number, number][];
  trace: FileTrace[];
  networkMs: number;
}

export type ToWorker =
  | { type: "init"; lake: string; wasm: string }
  | { type: "run"; id: number; sql: string; options: Record<string, boolean>; budget: number }
  | { type: "continue" }
  | { type: "cancel" }
  | { type: "open"; id: number; name: string; source: File | string };

export type FromWorker =
  | { type: "ready"; tables: TableInfo[]; history: Record<string, Commit[]> }
  | { type: "failed"; error: string }
  | { type: "plan"; id: number; plan: PlanNode; text: string; explain: boolean }
  | { type: "progress"; id: number; progress: Progress }
  | { type: "budget"; id: number; needed: number }
  | { type: "result"; id: number; result: Result }
  | { type: "error"; id: number; error: string }
  | { type: "opened"; id: number; table: TableInfo; skipped: string[] };

export interface Commit {
  version: number;
  operation: string;
  added: number;
  removed: number;
  timestamp: string | null;
}
