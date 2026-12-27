// Runs every example in a real browser and checks the results.
// Usage: node e2e.mjs [url] [--shots folder]
import { chromium } from "playwright-core";
import { preview } from "vite";

const args = process.argv.slice(2);
const shots = args.includes("--shots") ? args[args.indexOf("--shots") + 1] : null;
let url = args[0]?.startsWith("http") ? args[0] : null;
const server = url ? null : await preview({ preview: { port: 4179 }, logLevel: "error" });
url ??= "http://localhost:4179/";

const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL ?? (process.platform === "win32" ? "msedge" : "chrome") });
const failures = [];
const check = (ok, what) => {
  console.log(`${ok ? "ok  " : "FAIL"} ${what}`);
  if (!ok) failures.push(what);
};

async function open(options = {}, hash = "") {
  const page = await browser.newPage({ viewport: { width: 1360, height: 900 }, ...options });
  page.on("pageerror", (e) => check(false, `page error: ${e.message}`));
  page.on("console", (m) => m.type() === "error" && check(false, `console: ${m.text()}`));
  await page.goto(url + hash);
  await idle(page);
  return page;
}

async function idle(page) {
  await page.waitForFunction(() => {
    const more = [...document.querySelectorAll("#message button")].find((b) => b.textContent === "Download it");
    more?.click();
    return document.getElementById("run").textContent === "Run";
  }, null, { timeout: 120_000 });
}

const facts = (page) => page.evaluate(() => ({
  read: document.getElementById("read").textContent,
  of: document.getElementById("of").textContent,
  timing: document.getElementById("timing").textContent,
  rows: document.querySelectorAll("#rows tbody tr").length,
  first: [...document.querySelectorAll("#rows tbody tr:first-child td")].map((d) => d.textContent),
  error: document.getElementById("message").textContent,
  summary: document.getElementById("summary").textContent,
}));
const type = async (page, sql) => {
  await page.fill("#sql", sql);
  await page.click("#run");
  await idle(page);
  return facts(page);
};
const shot = (page, name, o = {}) => shots && page.screenshot({ path: `${shots}/${name}.png`, ...o });

const page = await open();
const titles = await page.$$eval("#examples option", (o) => o.map((x) => x.textContent));
const seen = [];
for (const [i, title] of titles.entries()) {
  if (i) {
    await page.selectOption("#examples", String(i));
    await page.waitForTimeout(80);
    await idle(page);
  }
  const f = await facts(page);
  seen.push(f);
  check(f.rows > 0 && !f.error, `${title}: ${f.summary}, ${f.read} ${f.of}, ${f.timing}`);
  await shot(page, `example-${i}`, { fullPage: true });
}
check(seen[2].read === "0 bytes" && seen[2].first[0] === "65,2" + seen[2].first[0].slice(4), "count(*) reads nothing");
check(JSON.stringify(seen[5].first) === JSON.stringify(seen[6].first), "both smog layouts give the same answer");

await page.click("#tab-plan");
check((await page.locator("#plan .facts").count()) > 2, "the plan shows rows and times");
await shot(page, "plan");
await page.click("#tab-rows");

let f = await type(page, "select borogh from zones");
check(f.error.includes("Did you mean"), `a typo gives a hint: ${f.error}`);
f = await type(page, "select '<img src=x onerror=alert(1)>' as x");
check(f.first[0]?.startsWith("<img"), "data is shown as text, not HTML");
f = await type(page, "select count(*) from trips a, trips b where a.fare = b.fare and a.pickup_at < '2024-01-01 00:05:00' and b.pickup_at < '2024-01-01 00:05:00'");
check(f.rows === 1 && !f.error, `self join: ${f.first}`);

// Stop a long query.
await page.fill("#sql", "select median(fare), median(tip), count(distinct distance_mi) from trips");
await page.click("#run");
await page.waitForTimeout(700);
await page.click("#run");
await idle(page);
f = await facts(page);
check(f.error === "Stopped", `Stop works: ${f.error}`);
f = await type(page, "select count(*) from zones");
check(f.first[0] === "265", "the engine still works after a stop");

// A file from the visitor's own disk.
if (process.env.PARQUET) {
  await page.click("#own");
  await page.setInputFiles("#file", process.env.PARQUET);
  await page.waitForFunction(() => !document.getElementById("dialog").open);
  await idle(page);
  f = await facts(page);
  check(f.rows > 0 && !f.error, `own file: ${f.summary} ${f.error}`);
}

const linked = await open({}, `#q=${encodeURIComponent("select 41 + 1 as answer")}`);
check((await facts(linked)).first[0] === "42", "a shared link runs its query");

const phone = await open({ viewport: { width: 390, height: 844 }, deviceScaleFactor: 2 });
check(await phone.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "no sideways scrolling on a phone");
await shot(phone, "phone", { fullPage: true });
const dark = await open({ colorScheme: "dark" });
await shot(dark, "dark", { fullPage: true });

await browser.close();
await server?.close();
console.log(failures.length ? `${failures.length} failed` : "All passed");
process.exit(failures.length ? 1 : 0);
