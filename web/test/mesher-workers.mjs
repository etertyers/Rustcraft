// Mesher workers (M76), in Chrome: ?creative&eager&mute.
//  - 2 to 4 mesher workers start, the page sends them chunks and they answer;
//  - the page keeps drawing frames and nothing panics;
//  - ?no-meshers keeps meshing on the page (no workers, same world drawn).
// Usage: node mesher-workers.mjs   (needs target/web from build-web.sh)
import { launch, waitFor, serve } from "./lib.mjs";
import * as lib from "./lib.mjs";

const stop = await serve();
let failed = false;
const check = (ok, text) => { if (!ok) failed = true; console.log(`${ok ? "ok  " : "FAIL"} ${text}`); };
async function run(query) {
  const { context, page, logs } = await launch(undefined);
  await page.goto(lib.URL_BASE + query);
  await waitFor(async () => page.locator("#click").evaluate((e) => e.style.display === "block").catch(() => false), "the start button");
  await page.click("#go");
  await waitFor(() => logs.some((l) => l.includes("GPU adapter")), "the GPU", 120000);
  await new Promise((r) => setTimeout(r, 10000));
  const stats = await page.evaluate(() => Array.from(window.rustcraft.mesher_stats()));
  const frames = await page.evaluate(() => new Promise((res) => { let n = 0; const t = performance.now(); const f = () => { n++; performance.now() - t < 2000 ? requestAnimationFrame(f) : res(n); }; requestAnimationFrame(f); }));
  return { context, logs, stats, frames };
}
try {
  const a = await run("?creative&seed=5&eager&mute");
  const [workers, sent, got] = a.stats;
  check(workers >= 2 && workers <= 4, `${workers} mesher workers started (2 to 4)`);
  check(sent > 50 && got >= sent - 12, `chunks went to them and came back (${sent} sent, ${got} answered)`);
  check(a.frames > 60, `the page keeps drawing frames (${a.frames} in 2 s)`);
  const bad = a.logs.filter((l) => /^\[(error|pageerror)\]/.test(l) || /panicked|unreadable/.test(l));
  check(bad.length === 0, `no errors, panics or unreadable answers${bad.length ? ": " + bad.slice(0, 3).join(" | ").slice(0, 300) : ""}`);
  const failures = a.logs.filter((l) => /mesher worker \d+: job \d+ failed/.test(l));
  if (failures.length) console.log(`     ${failures.length} failed jobs, e.g. ${[...new Set(failures.map((l) => l.replace(/^.*failed: /, "").replace(/\d+/g, "N")))].slice(0, 3).join(" | ")}`);
  await a.context.close();
  const b = await run("?creative&seed=5&eager&mute&no-meshers");
  check(b.stats.length === 0, "?no-meshers starts no mesher workers");
  check(b.frames > 60, `... and the page still draws (${b.frames} frames in 2 s)`);
  await b.context.close();
} catch (e) {
  console.log("FAILED:", e.message);
  failed = true;
}
await stop();
process.exit(failed ? 1 : 0);
