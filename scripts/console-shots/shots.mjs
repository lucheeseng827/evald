// Take the README's console screenshots from a running, seeded evald.
//
//   node shots.mjs [base-url] [out-dir]
//     base-url  default http://127.0.0.1:4318, or $EVALD_URL
//     out-dir   default docs/assets, next to this kit (../../docs/assets)
//
// Needs Playwright with Chromium (`npm i -g playwright && npx playwright install chromium`;
// a global install is found with NODE_PATH="$(npm root -g)"). Headless, so no cursor; one
// fixed viewport (1440x900 CSS px) at $SHOTS_DPR (default 2), the console's default theme,
// a fresh profile (no remembered settings). Every image is the whole page (at least the
// viewport), so the sidebar with the evald mark and the "evald <version>" footer is in each.
import { createRequire } from "node:module";
import { mkdirSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const { chromium } = require("playwright");

const here = dirname(fileURLToPath(import.meta.url));
const BASE = (process.argv[2] || process.env.EVALD_URL || "http://127.0.0.1:4318").replace(/\/$/, "");
const OUT = resolve(process.argv[3] || join(here, "..", "..", "docs", "assets"));
const DPR = Number(process.env.SHOTS_DPR || 2);
mkdirSync(OUT, { recursive: true });

const browser = await chromium.launch();
const context = await browser.newContext({ viewport: { width: 1440, height: 900 }, deviceScaleFactor: DPR, colorScheme: "dark" });
const page = await context.newPage();
const errors = [];
page.on("pageerror", (e) => errors.push(e.message));

await page.goto(BASE + "/", { waitUntil: "networkidle" });
// The footer reads "evald <version>" once GET /v1/meta has answered.
const footer = page.locator("small", { hasText: /^evald \d/ });
await footer.waitFor();
const version = (await footer.textContent()).trim();

async function view(key) {
  await page.locator(`button.nav-item[data-view="${key}"]`).click();
  await page.waitForLoadState("networkidle");
  // No view is shot while it still says it is loading.
  await page.waitForFunction(() => !document.querySelector("main")?.textContent?.match(/Loading…|loading…/), null, { timeout: 15_000 }).catch(() => {});
}
async function shot(name) {
  await page.mouse.move(0, 0);
  await page.evaluate(() => document.activeElement instanceof HTMLElement && document.activeElement.blur());
  await page.waitForTimeout(400);
  const file = join(OUT, `console-${name}.png`);
  // A view taller than the window is taken whole, so the sidebar's footer (at the page's
  // foot) is in the image too.
  await page.screenshot({ path: file, fullPage: true });
  console.log("wrote", file);
}

// Overview: KPI cards, ingest pipeline, eval scores by evaluator, cost by model, recent scores.
await view("overview");
await page.getByText("faithfulness").first().waitFor();
await shot("overview");

// Traces: the support agent's first turn (the late parcel), its answering model call selected,
// so the span detail shows attributes, long values as blocks under their keys, a human label,
// and the input/output payloads.
await view("traces");
await page.locator("button.nav-item", { hasText: "invoke_agent support-agent" }).last().click();
await page.waitForLoadState("networkidle");
await page.locator(".dt-row", { hasText: "chat claude-sonnet-4-5" }).last().click();
// Selecting the oldest trace scrolled the list to it; start the list from the top again.
await page.evaluate(() => document.querySelectorAll("main .card.flush > div[style*='overflow']").forEach((el) => (el.scrollTop = 0)));
await page.getByText("Scores on span").waitFor();
await shot("traces");

// Sessions: the three agent sessions with their trajectory columns; the flagged one opened,
// its turn and that turn's span tree below.
await view("sessions");
await page.locator(".dt-row", { hasText: "sess-c37d5e88" }).first().click();
await page.getByText("turn 1").waitFor();
await page.waitForLoadState("networkidle");
await shot("sessions");

// Cost: grouped by model.
await view("cost");
await page.getByText("claude-sonnet-4-5").first().waitFor();
await shot("cost");

// SQL console: the saved "scores-by-model" join, run.
await view("sql");
await page.locator("button.link-btn", { hasText: "scores-by-model" }).click();
await page.locator("button.btn.primary", { hasText: "Run" }).click();
await page.getByText(/\d+ rows/).waitFor();
await shot("sql");

// Scores: every score, eval / human / api.
await view("scores");
await page.getByText("tool_call_accuracy").first().waitFor();
await shot("scores");

await browser.close();
if (errors.length) {
  console.error("page errors:\n" + errors.join("\n"));
  process.exit(1);
}
console.log(`${version}, ${DPR}x, into ${OUT}`);
