import "@fontsource-variable/instrument-sans";
import "@fontsource-variable/jetbrains-mono";
import "./style.css";
import { attach } from "./editor";
import { EXAMPLES, RULES } from "./examples";
import { bytes, count, el, ms, percent } from "./format";
import { byTable, emptyTrace, ReadMap } from "./map";
import { renderPlan, renderRows } from "./output";
import type { Commit, FromWorker, PlanNode, Progress, TableInfo, ToWorker } from "./protocol";

const $ = <T extends HTMLElement = HTMLElement>(id: string) => document.getElementById(id) as T;
const area = $<HTMLTextAreaElement>("sql");
const runButton = $<HTMLButtonElement>("run");
const message = $("message");
const dialog = $<HTMLDialogElement>("dialog");
const examples = $<HTMLSelectElement>("examples");

/** Ask before a query downloads more than this. */
const BUDGET = 80e6;

const worker = new Worker(new URL("./worker.ts", import.meta.url), { type: "module" });
const post = (m: ToWorker) => worker.postMessage(m);
const map = new ReadMap($("map"));

const tables = new Map<string, TableInfo>();
const off = new Set<string>();
let history: Record<string, Commit[]> = {};
let job = 0;
let running = false;
let ready = false;
let plan: PlanNode | null = null;
let title = "";
const runs: { title: string; off: number; bytes: number; ms: number }[] = [];

const setSql = attach(area, $("paint"), run);

// ---- Running ----

function run() {
  if (!ready || running) return;
  job++;
  running = true;
  say("");
  runButton.textContent = "Stop";
  title = EXAMPLES[Number(examples.value)]?.title ?? "Your query";
  post({ type: "run", id: job, sql: area.value, options: Object.fromEntries([...off].map((k) => [k, false])), budget: BUDGET });
}

function stop() {
  post({ type: "cancel" });
}

function finish() {
  running = false;
  runButton.textContent = "Run";
}

runButton.addEventListener("click", () => (running ? stop() : run()));

function say(text: string, kind = "error", ...actions: HTMLElement[]) {
  message.hidden = !text;
  message.className = kind;
  message.replaceChildren(text, ...actions);
}

function button(label: string, act: () => void) {
  const b = el("button", {}, label);
  b.addEventListener("click", act);
  return b;
}

function showProgress(p: Progress, done: boolean) {
  const scanned = p.trace ? byTable(p.trace) : [];
  const whole = scanned.reduce((n, t) => n + t.files.reduce((m, f) => m + f.size, 0), 0);
  $("read").textContent = bytes(p.bytesRead);
  $("of").textContent = whole ? `read of ${bytes(whole)}, ${percent(p.bytesRead, whole)}` : "read";
  const network = p.requests ? `${bytes(p.downloaded)} downloaded in ${count(p.requests)} request${p.requests === 1 ? "" : "s"}` : done && p.bytesRead ? "all from this tab's cache" : "no requests";
  $("timing").textContent = `${ms(p.ms)}, ${network}`;
  if (scanned.length) map.show(scanned);
}

function logRun(bytesRead: number, time: number) {
  runs.unshift({ title, off: off.size, bytes: bytesRead, ms: time });
  runs.length = Math.min(runs.length, 5);
  const most = Math.max(...runs.map((r) => r.bytes), 1);
  $("log").hidden = false;
  $("log").querySelector("tbody")!.replaceChildren(
    ...runs.map((r) => {
      const bar = el("i");
      bar.style.width = `${Math.max((100 * r.bytes) / most, r.bytes ? 0.5 : 0)}%`;
      const rules = r.off ? ` (${r.off} rule${r.off > 1 ? "s" : ""} off)` : "";
      return el("tr", {}, el("td", {}, r.title + rules), el("td", { class: "bar" }, bar), el("td", { class: "num" }, bytes(r.bytes)), el("td", { class: "num" }, ms(r.ms)));
    }),
  );
}

worker.onmessage = ({ data: m }: MessageEvent<FromWorker>) => {
  if ("id" in m && m.id !== job) return;
  switch (m.type) {
    case "ready": {
      ready = true;
      history = m.history;
      m.tables.sort((a, b) => b.bytes - a.bytes).forEach((t) => tables.set(t.name, t));
      showTables();
      map.show([emptyTrace(m.tables[0])]);
      runButton.disabled = false;
      runButton.textContent = "Run";
      return run();
    }
    case "failed":
      runButton.textContent = "Not available";
      return say(`The engine could not start. ${m.error}`);
    case "plan":
      plan = m.plan;
      renderPlan($("plan"), m.plan);
      if (m.explain) {
        finish();
        $("rows").replaceChildren(el("pre", { class: "explain" }, m.text));
        $("summary").textContent = "";
      }
      return;
    case "progress":
      return showProgress(m.progress, false);
    case "budget":
      return say(
        `This query needs at least ${bytes(m.needed)}.`, "ask",
        button("Download it", () => (say(""), post({ type: "continue" }))),
        button("Stop", stop),
      );
    case "result":
      finish();
      say("");
      showProgress(m.result, true);
      logRun(m.result.bytesRead, m.result.ms);
      renderRows($("rows"), m.result);
      if (plan) renderPlan($("plan"), plan, m.result.nodes);
      $("summary").textContent = `${count(m.result.totalRows)} row${m.result.totalRows === 1 ? "" : "s"}`;
      return;
    case "error":
      if (dialog.open) {
        $("dialog-error").textContent = m.error;
        $("dialog-error").hidden = false;
        return;
      }
      finish();
      return say(m.error, m.error === "Stopped" ? "ask" : "error");
    case "opened": {
      dialog.close();
      tables.set(m.table.name, m.table);
      showTables();
      examples.value = "";
      $("note").textContent = `${count(m.table.rows)} rows, ${m.table.columns.length} columns.${m.skipped.length ? ` Lists are not supported, so these are left out: ${m.skipped.join(", ")}.` : ""}`;
      setSql(`select *\nfrom ${m.table.name}\nlimit 20`);
      return run();
    }
  }
};

// ---- Examples, rules, tables ----

examples.append(...EXAMPLES.map((e, i) => el("option", { value: String(i) }, e.title)));

function choose(i: number) {
  examples.value = String(i);
  $("note").textContent = EXAMPLES[i].note;
  setSql(EXAMPLES[i].sql);
}

examples.addEventListener("change", () => {
  stop();
  choose(Number(examples.value));
  const start = () => (running ? setTimeout(start, 30) : run());
  start();
});

area.addEventListener("input", () => {
  // Once edited it is no longer the example.
  if (EXAMPLES[Number(examples.value)]?.sql !== area.value) {
    examples.selectedIndex = -1;
    $("note").textContent = "";
  }
});

$("rules").append(
  ...RULES.map(([key, label, help]) => {
    const box = el("input", { type: "checkbox", checked: true }) as HTMLInputElement;
    box.addEventListener("change", () => {
      if (box.checked) off.delete(key);
      else off.add(key);
      $("rules-state").textContent = off.size ? `${off.size} off` : "all on";
    });
    return el("label", {}, box, el("span", {}, el("b", {}, label), el("small", {}, help)));
  }),
);

function showTables() {
  $("tables").replaceChildren(
    ...[...tables.values()].map((t) => {
      const commits = history[t.name];
      const about = `${count(t.rows)} rows, ${bytes(t.bytes)}${commits ? `, versions 0 to ${commits.length - 1}` : ""}`;
      return el("div", {}, el("h3", {}, t.name), el("p", { class: "note" }, about),
        el("ul", {}, ...t.columns.map((c) => el("li", {}, c.name, el("small", {}, c.type.toLowerCase())))));
    }),
  );
}

// ---- Sharing ----

$("share").addEventListener("click", async () => {
  const link = `${location.origin}${location.pathname}#q=${encodeURIComponent(area.value)}`;
  window.history.replaceState(null, "", link);
  try {
    await navigator.clipboard.writeText(link);
    $("share").textContent = "Link copied";
  } catch {
    $("share").textContent = "Link is in the address bar";
  }
  setTimeout(() => ($("share").textContent = "Copy link"), 2000);
});

// ---- Your own files ----

function open(source: File | string) {
  if (!ready || running) return;
  job++;
  $("dialog-error").hidden = true;
  const path = typeof source === "string" ? new URL(source).pathname : source.name;
  const base = decodeURIComponent(path).split("/").pop()!.replace(/\.parquet$/i, "");
  let name = base.replace(/\W+/g, "_").replace(/^(?=\d)/, "t_").replace(/^_+|_+$/g, "").toLowerCase() || "file";
  // Never shadow the demo tables.
  if (history[name]) name += "_file";
  post({ type: "open", id: job, name, source });
}

$("own").addEventListener("click", () => dialog.showModal());
$<HTMLInputElement>("file").addEventListener("change", (e) => {
  const input = e.target as HTMLInputElement;
  if (input.files?.[0]) open(input.files[0]);
  input.value = "";
});
dialog.querySelector("form")!.addEventListener("submit", (e) => {
  if ((e as SubmitEvent).submitter?.id !== "open-url") return;
  e.preventDefault();
  const url = $<HTMLInputElement>("url");
  if (url.value && url.reportValidity()) open(url.value);
});
addEventListener("dragover", (e) => e.preventDefault());
addEventListener("drop", (e) => {
  e.preventDefault();
  const file = e.dataTransfer?.files[0];
  if (!file) return;
  if (!dialog.open) dialog.showModal();
  open(file);
});

// ---- Tabs ----

const tabs = [$("tab-rows"), $("tab-plan")];
function selectTab(tab: HTMLElement) {
  for (const t of tabs) {
    t.setAttribute("aria-selected", String(t === tab));
    t.tabIndex = t === tab ? 0 : -1;
    $(t.getAttribute("aria-controls")!).hidden = t !== tab;
  }
}
tabs.forEach((t, i) => {
  t.addEventListener("click", () => selectTab(t));
  t.addEventListener("keydown", (e) => {
    if (e.key !== "ArrowRight" && e.key !== "ArrowLeft") return;
    const next = tabs[1 - i];
    selectTab(next);
    next.focus();
  });
});
selectTab(tabs[0]);

// ---- Start ----

const shared = /^#q=(.+)$/.exec(location.hash);
let sharedSql: string | null = null;
try {
  sharedSql = shared && decodeURIComponent(shared[1]);
} catch {
  // A damaged link falls back to the first example.
}
choose(0);
if (sharedSql) {
  examples.selectedIndex = -1;
  $("note").textContent = "From a shared link.";
  setSql(sharedSql);
}
const here = new URL(".", location.href).href.replace(/\/$/, "");
post({ type: "init", lake: `${here}/lake`, wasm: `${here}/sipql.wasm` });
