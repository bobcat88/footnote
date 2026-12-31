// Invented sample data, shaped like the engine's real JSON, for browser screenshots only (`?mock=1`). Never shown in the app.
const models = {
  folder: "C:/Users/sample/AppData/Local/footnote/models",
  memory_uses_from_elsewhere: [],
  llama: true,
  gguf_runtime: { available: true, id: "gguf-runtime", installed: true, ready: true, version: "0.17.0", size_bytes: 5_100_000 },
  models: [
    { name: "bekko-a8m", installed: true, bytes: 164462521, download_bytes: 164462521, license: "MIT", role: "default pair, multilingual half", used_by_memory: true },
    { name: "gte-small", installed: true, bytes: 34726087, download_bytes: 34726087, license: "MIT", role: "default pair, English half", used_by_memory: true },
    { name: "e5-small", installed: false, download_bytes: 135390915, license: "MIT", role: "earlier model, tests and comparison", used_by_memory: false },
    { name: "jina-v5-nano", installed: false, download_bytes: 232883776, license: "CC-BY-NC-4.0 (no commercial use)", role: "French or mixed corpora, opt-in", used_by_memory: false },
    { name: "minilm", installed: false, download_bytes: 118000000, license: "Apache-2.0", role: "earlier model, tests and comparison", used_by_memory: false },
    { name: "embeddinggemma-300m-q8_0", installed: true, imported: true, bytes: 328576000, license: null, role: "imported GGUF", used_by_memory: false,
      family: "embeddinggemma", prefixes: true, dimension: 768 },
    { name: "granite-embed-311m-q8_0", installed: true, imported: true, bytes: 331200000, license: "apache-2.0", role: "imported GGUF", used_by_memory: false,
      family: null, prefixes: false, dimension: 768 },
  ],
};

const status = {
  version: "0.1.0-alpha.3",
  models,
  embedding_device: {
    documents: "CPU",
    detail: "the GPU backend is not installed",
    discrete_gpu: true,
    gpu_name: "AMD Radeon RX 6800",
    vulkan_driver: true,
    addon_installed: false,
    gpu_module_built: true,
    enabled: false,
    workers_running: false,
    cpu_forced: false,
    last_run: null,
    queries: "CPU",
  },
  products: {
    code: { built: true, enabled: true, graphs: 2, rust_indexer: true },
    library: { built: true, enabled: true },
    memory: {
      built: true, enabled: true, memories: 318, saved_last_7_days: 41, recalls_last_7_days: 276, daemon_running: true,
      agents: [
        { agent: "claude-code", hooks: true, mcp_server: true },
        { agent: "codex", hooks: true, hooks_untrusted: true, mcp_server: true },
        { agent: "deepseek-harness", hooks: false, mcp_server: true },
      ],
    },
  },
};

const today = new Date();
const iso = (back) => {
  const d = new Date(today);
  d.setDate(today.getDate() - back);
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;
};

const projects = {
  projects: [
    { name: "atlas-api", path: "D:/work/atlas-api", exists: true, first_seen: iso(20), last_seen: iso(0), memories: 96, code_graph: true, git: { uncommitted: 0, unpushed: 0 }, ask_taken: { kind: "commit", agent: "claude", session: "8c41d07e-2a9f", meant_for: "8c41d07e-2a9f", via: "prompt", taken_at: Math.floor(Date.now() / 1000) - 3 * 3600 } },
    { name: "harbor-web", path: "D:/work/harbor-web", exists: true, first_seen: iso(12), last_seen: iso(1), memories: 31, code_graph: false, git: { uncommitted: 12, unpushed: 3 }, ask: { kind: "commit", asked_at: 1763800000, agent: "claude", session: "3f2a1b9c-77aa-4e0b-9d51-0c2e6a1f8b47" } },
    { name: "ledger-sync", path: "D:/work/ledger-sync", exists: true, first_seen: iso(9), last_seen: iso(3), memories: 18, code_graph: true, git: { uncommitted: 4, unpushed: 5 }, ask_taken: { kind: "commit", agent: "codex", session: "019a4c2e-5b1d-7f20", meant_for: "019a4c2e-5b1d-7f20", via: "end of turn", taken_at: Math.floor(Date.now() / 1000) - 25 * 60 } },
    { name: "old-prototype", path: "D:/archive/old-prototype", exists: false, first_seen: iso(30), last_seen: iso(14), memories: 4, code_graph: false, git: null },
  ],
  ignored: ["2026-11-21-scratch", "bare-probe"],
};

const PROFILE = [0.5, 0.3, 0.12, 0.05, 0.04, 0.05, 0.1, 0.4, 0.9, 1.2, 1.4, 1.3, 0.8, 1, 1.4, 1.5, 1.4, 1.2, 0.9, 1, 1.3, 1.4, 1.2, 0.9];
let actSeed = 20261123;
const actRnd = () => ((actSeed = (actSeed * 1664525 + 1013904223) % 4294967296) / 4294967296);
function spreadHours(total, burst) {
  if (!total) return Array.from({ length: 24 }, () => 0);
  const w = PROFILE.map((p) => p * (burst ? (actRnd() < 0.45 ? 0 : 0.4 + actRnd() * 1.8) : 0.55 + actRnd() * 0.9));
  const sum = w.reduce((a, b) => a + b, 0);
  const raw = w.map((x) => (x / sum) * total);
  const out = raw.map(Math.floor);
  raw
    .map((x, i) => [x - Math.floor(x), i])
    .sort((a, b) => b[0] - a[0])
    .slice(0, total - out.reduce((a, b) => a + b, 0))
    .forEach(([, i]) => { out[i] += 1; });
  return out;
}

const activityDays = [6, 5, 4, 3, 2, 1, 0].map((back, i) => {
  const saved = [36, 18, 19, 27, 24, 19, 22][i];
  const prompts_given_memories = [108, 96, 170, 152, 119, 200, 129][i];
  const sessions = [22, 25, 61, 55, 29, 45, 28][i];
  const s = spreadHours(saved, true);
  const r = spreadHours(prompts_given_memories, false);
  const hours = s.map((sv, h) => ({ saved: sv, recalls: r[h] }));
  return { date: iso(back), saved, recalls: prompts_given_memories, prompts_given_memories, sessions, hours };
});

const activity = {
  activity_log: true,
  note: "dates in UTC; saves by the date the agent observed; prompt text is never recorded",
  days: activityDays,
  hours: activityDays,
  recent: [
    { t: Date.parse(`${iso(0)}T09:12:00Z`), event: "recall", project: "atlas-api", memories: [
      { id: 17, kind: "fact", scope: "atlas-api", observed_at: "2026-11-12", text: "The API keeps cursor pagination; offset pagination was dropped after the slow-count incident." },
      { id: 42, kind: "preference", scope: "global", observed_at: "2026-11-10", text: "Prefers small pull requests, one per piece of work, with tests run locally before review." }] },
    { t: Date.parse(`${iso(0)}T08:40:00Z`), event: "pack", project: "harbor-web", memories: [
      { id: 88, kind: "fact", scope: "harbor-web", observed_at: "2026-11-09", text: "harbor-web deploys from the release branch only; main is for review builds." },
      { id: 9, gone: true }] },
  ],
  most_used: [
    { id: 42, times: 31, memory: { kind: "preference", scope: "global", text: "Prefers small pull requests, one per piece of work, with tests run locally before merging." } },
    { id: 17, times: 24, memory: { kind: "decision", scope: "atlas-api", text: "The API keeps cursor pagination; offset pagination was dropped after the slow-page incident in October." } },
    { id: 88, times: 19, memory: { kind: "fact", scope: "harbor-web", text: "harbor-web deploys from the release branch only; main is for review builds." } },
  ],
};

// The impact radius of `save_order` in the fictional atlas-api project.
const codeImpact = {
  symbol: "save_order", depth: 3, origin: "compiler",
  found: [{ kind: "function", path: "crates/store/src/orders.rs" }],
  callers: [
    { level: 1, name: "create_order", kind: "function", path: "crates/http/src/orders.rs", line: 40, call_line: 52, origin: "compiler" },
    { level: 1, name: "retry_failed", kind: "function", path: "crates/jobs/src/retry.rs", line: 12, call_line: 30, origin: "resolved" },
    { level: 2, name: "routes", kind: "function", path: "crates/http/src/lib.rs", line: 8, call_line: 21, origin: "compiler" },
    { level: 3, name: "main", kind: "function", path: "src/main.rs", line: 3, call_line: 9, origin: "compiler" },
  ],
  tests: [{ level: 2, name: "creates_an_order", kind: "function", path: "tests/orders.rs", line: 5, call_line: 11, origin: "compiler" }],
  counts: { callers: 4, tests: 1, files: 5, compiler_links: 4, resolved_links: 1 },
  files: ["crates/http/src/lib.rs", "crates/http/src/orders.rs", "crates/jobs/src/retry.rs", "src/main.rs", "tests/orders.rs"],
  blocks: ["crates/http", "crates/jobs", "src", "tests"],
  memories: [{ id: 63, text: "Migrations ran twice under two replicas; an advisory lock now guards them." }],
};

const codeMap = {
  root: "D:/work/atlas-api", origin: "compiler", depth: 2,
  blocks: [
    { name: "src", files: 14, symbols: 212, entry: true, memories: { count: 2, recent: [
      { id: 51, kind: "fix", observed_at: "2026-11-14", text: "Requests hung on shutdown because the job queue was dropped first; the server now drains it before exit." },
      { id: 48, kind: "fact", observed_at: "2026-11-09", text: "Every route returns problem+json errors; the old plain-text errors were removed in v2." }] } },
    { name: "crates/http", files: 6, symbols: 96, entry: false, memories: { count: 1, recent: [
      { id: 17, kind: "fact", observed_at: "2026-11-12", text: "The API keeps cursor pagination; offset pagination was dropped after the slow-count incident." }] } },
    { name: "crates/store", files: 5, symbols: 74, entry: false, memories: { count: 3, recent: [
      { id: 63, kind: "fix", observed_at: "2026-11-15", text: "Migrations ran twice under two replicas; an advisory lock now guards them." },
      { id: 60, kind: "fact", observed_at: "2026-11-13", text: "Orders are soft-deleted; reports must filter deleted_at." }] } },
    { name: "crates/jobs", files: 4, symbols: 58, entry: false },
    { name: "crates/common", files: 4, symbols: 41, entry: false },
    { name: "tests", files: 11, symbols: 63, entry: true },
  ],
  links: [
    { from: "src", to: "crates/http", references: 64 },
    { from: "crates/http", to: "crates/store", references: 48 },
    { from: "crates/store", to: "crates/common", references: 22 },
    { from: "src", to: "crates/jobs", references: 18 },
    { from: "crates/jobs", to: "crates/store", references: 15 },
    { from: "crates/http", to: "crates/common", references: 12 },
    { from: "tests", to: "crates/http", references: 30 },
  ],
  outside: [
    { package: "serde_json", version: "1.0.140", references: 310, class: null, used_by: ["src", "crates/http", "crates/store"] },
    { package: "axum", version: "0.8.4", references: 120, class: "server", used_by: ["src", "crates/http"] },
    { package: "sqlx", version: "0.8.6", references: 96, class: "database", used_by: ["crates/store"] },
    { package: "redis", version: "0.32.4", references: 31, class: "database", used_by: ["crates/jobs"] },
    { package: "reqwest", version: "0.12.22", references: 27, class: "network", used_by: ["crates/jobs"] },
    { package: "async-openai", version: "0.29.0", references: 14, class: "model", used_by: ["crates/jobs"] },
    { package: "walkdir", version: "2.5.0", references: 6, class: "system", used_by: ["src"] },
    { package: "anyhow", version: "1.0.98", references: 88, class: null, used_by: ["src", "crates/common"] },
  ],
};

// `code-map --block src`: the files of one block, with a hub (`src/app.rs` on most links).
const f = (from, to, references, names, other = 0) => ({ from: `src/${from}`, to: `src/${to}`, references,
  symbols: names.map((name, i) => ({ name, references: Math.max(1, references - i * 3) })), other_symbols: other });
const codeMapSrc = {
  root: "D:/work/atlas-api", origin: "compiler", depth: 2, block: "src",
  blocks: [
    { name: "src/app.rs", files: 1, symbols: 64, entry: false },
    { name: "src/main.rs", files: 1, symbols: 6, entry: true },
    { name: "src/routes/orders.rs", files: 1, symbols: 31, entry: false },
    { name: "src/routes/invoices.rs", files: 1, symbols: 22, entry: false },
    { name: "src/jobs/export.rs", files: 1, symbols: 18, entry: false },
    { name: "src/config.rs", files: 1, symbols: 14, entry: false },
    { name: "src/errors.rs", files: 1, symbols: 9, entry: false },
  ],
  links: [
    f("main.rs", "app.rs", 12, ["run", "Args"]),
    f("app.rs", "routes/orders.rs", 9, ["list_orders", "create_order", "OrderQuery"], 4),
    f("app.rs", "routes/invoices.rs", 7, ["list_invoices", "InvoiceQuery"]),
    f("app.rs", "jobs/export.rs", 5, ["export_all"]),
    f("app.rs", "config.rs", 14, ["state_dir", "Settings", "load"], 2),
    f("routes/orders.rs", "app.rs", 6, ["AppState"]),
    f("routes/invoices.rs", "app.rs", 4, ["AppState"]),
    f("routes/orders.rs", "errors.rs", 8, ["ApiError", "not_found"]),
    f("routes/invoices.rs", "errors.rs", 5, ["ApiError"]),
    f("jobs/export.rs", "config.rs", 3, ["state_dir"]),
  ],
  outside: [
    { package: "axum", version: "0.8.4", references: 40, class: "server", used_by: ["src/app.rs", "src/routes/orders.rs"] },
    { package: "walkdir", version: "2.5.0", references: 6, class: "system", used_by: ["src/jobs/export.rs"] },
  ],
};

// `code-map --root D:/work/atlas-api --depth 0`: on-demand Inputs & Outputs map (#16).
const codeIo = {
  root: "D:/work/atlas-api",
  indexed: true,
  target: null,
  limit: 50,
  files_scanned: 44,
  files_total: 44,
  files_skipped: 0,
  truncated: false,
  counts: { files: 2, config: 3, env_vars: 3, tables: 3, routes: 4, total: 15 },
  files: [
    { name: "data/orders-export.csv", direction: "output", detail: "write", occurrences: 1,
      evidence: [{ path: "src/jobs/export.rs", line: 48, cite: "src/jobs/export.rs:48", direction: "output" }] },
    { name: "templates/invoice.html", direction: "input", detail: "read", occurrences: 1,
      evidence: [{ path: "src/routes/invoices.rs", line: 29, cite: "src/routes/invoices.rs:29", direction: "input" }] },
  ],
  config: [
    { name: "Cargo.toml", direction: "input", detail: "config_file", occurrences: 1,
      evidence: [{ path: "Cargo.toml", line: 1, cite: "Cargo.toml:1", direction: "input" }] },
    { name: "config/atlas.toml", direction: "input", detail: "config_file", occurrences: 2,
      evidence: [{ path: "config/atlas.toml", line: 1, cite: "config/atlas.toml:1", direction: "input" },
        { path: "src/config.rs", line: 14, cite: "src/config.rs:14", direction: "input" }] },
    { name: "pagination.page_size", direction: "input", detail: "config_key", occurrences: 1,
      evidence: [{ path: "src/config.rs", line: 33, cite: "src/config.rs:33", direction: "input" }] },
  ],
  env_vars: [
    { name: "ATLAS_BIND_ADDR", direction: "input", detail: "env", occurrences: 1,
      evidence: [{ path: "src/main.rs", line: 12, cite: "src/main.rs:12", direction: "input" }] },
    { name: "DATABASE_URL", direction: "input", detail: "env", occurrences: 2,
      evidence: [{ path: "crates/store/src/orders.rs", line: 19, cite: "crates/store/src/orders.rs:19", direction: "input" },
        { path: "src/config.rs", line: 21, cite: "src/config.rs:21", direction: "input" }] },
    { name: "REDIS_URL", direction: "input", detail: "env", occurrences: 1,
      evidence: [{ path: "crates/jobs/src/retry.rs", line: 8, cite: "crates/jobs/src/retry.rs:8", direction: "input" }] },
  ],
  tables: [
    { name: "active_orders", direction: "both", detail: "view", occurrences: 2,
      evidence: [{ path: "crates/store/src/orders.rs", line: 44, cite: "crates/store/src/orders.rs:44", direction: "input" },
        { path: "crates/store/src/schema.sql", line: 18, cite: "crates/store/src/schema.sql:18", direction: "output" }] },
    { name: "invoices", direction: "input", detail: "table", occurrences: 1,
      evidence: [{ path: "src/routes/invoices.rs", line: 41, cite: "src/routes/invoices.rs:41", direction: "input" }] },
    { name: "orders", direction: "both", detail: "table", occurrences: 3,
      evidence: [{ path: "crates/store/src/orders.rs", line: 25, cite: "crates/store/src/orders.rs:25", direction: "output" },
        { path: "crates/store/src/orders.rs", line: 61, cite: "crates/store/src/orders.rs:61", direction: "input" }] },
  ],
  routes: [
    { name: "GET /v1/invoices", direction: "input", detail: "http:GET", occurrences: 1,
      evidence: [{ path: "src/routes/invoices.rs", line: 14, cite: "src/routes/invoices.rs:14", direction: "input" }] },
    { name: "GET /v1/orders", direction: "input", detail: "http:GET", occurrences: 1,
      evidence: [{ path: "src/routes/orders.rs", line: 18, cite: "src/routes/orders.rs:18", direction: "input" }] },
    { name: "POST /v1/orders", direction: "input", detail: "http:POST", occurrences: 1,
      evidence: [{ path: "src/routes/orders.rs", line: 34, cite: "src/routes/orders.rs:34", direction: "input" }] },
    { name: "cli:export-orders", direction: "input", detail: "cli", occurrences: 1,
      evidence: [{ path: "src/app.rs", line: 27, cite: "src/app.rs:27", direction: "input" }] },
  ],
};

const code = {
  root: "D:/work/atlas-api", origin: "compiler", stale: [],
  symbols: [{
    name: "fetch_page", kind: "function", path: "crates/store/src/pages.rs", lines: [41, 88], references: 3,
    signature: "pub async fn fetch_page(db: &Pool, cursor: Option<Cursor>, limit: u32) -> Result<Page>",
    callers: [
      { name: "list_orders", kind: "function", path: "src/routes/orders.rs", lines: [57] },
      { name: "list_invoices", kind: "function", path: "src/routes/invoices.rs", lines: [33] },
      { name: "export_all", kind: "function", path: "src/jobs/export.rs", lines: [120] },
    ],
    callees: [
      { name: "decode_cursor", kind: "function", path: "crates/common/src/cursor.rs", lines: [52] },
      { name: "Page", kind: "type", path: "crates/store/src/pages.rs", lines: [80] },
    ],
  }],
};

const day = (back, requests, output, read, price) => ({
  date: iso(back), requests, output, cache_read: read, input: requests * 40, cache_write_5m: 0,
  cache_write_1h: requests * 900, api_price_usd: price, unpriced_requests: 0,
});
const usageDays = [day(6, 410, 380000, 61e6, 21.4), day(5, 980, 910000, 140e6, 52.9), day(4, 0, 0, 0, 0),
  day(3, 640, 600000, 95e6, 33.1), day(2, 1210, 1150000, 188e6, 71.6), day(1, 870, 790000, 133e6, 49.2),
  day(0, 520, 470000, 79e6, 28.8)];
const sum = (k) => usageDays.reduce((s, d) => s + d[k], 0);
// Bucket costs as `footnote usage` sends them (#248), split from the fixture's price in fixed shares.
for (const d of usageDays) Object.assign(d, { cost_cache_read: d.api_price_usd * 0.6, cost_cache_write: d.api_price_usd * 0.25, cost_input: d.api_price_usd * 0.01, cost_output: d.api_price_usd * 0.14 });
const usage = {
  days: 7, prices: "2026-11-16", note: "",
  totals: Object.fromEntries(["requests", "output", "cache_read", "input", "cache_write_5m", "cache_write_1h", "api_price_usd",
    "unpriced_requests", "cost_cache_read", "cost_cache_write", "cost_input", "cost_output"].map((k) => [k, sum(k)])),
  limits: { current: [
    { agent: "codex", window: "5h", used_percent: 42, resets_at: 0, resets_in_minutes: 138 },
    { agent: "codex", window: "weekly", used_percent: 93, resets_at: 0, resets_in_minutes: 4100 }] },
  by_day: usageDays.filter((d) => d.requests > 0),
  by_model: [
    { model: "claude-opus-5-5", requests: 2600, input: 104_000, output: 2_420_000, cache_read: 392_000_000, cache_write_5m: 0, cache_write_1h: 2_340_000, api_price_usd: 171.2 },
    { model: "claude-sonnet-5-5", requests: 1450, input: 58_000, output: 1_340_000, cache_read: 217_000_000, cache_write_5m: 0, cache_write_1h: 1_305_000, api_price_usd: 63.4 },
    { model: "gpt-6.1-terra", requests: 580, input: 23_200, output: 540_000, cache_read: 87_000_000, cache_write_5m: 0, cache_write_1h: 522_000, api_price_usd: 22.4 },
  ],
  by_agent: [
    { agent: "claude-code", requests: 4050, input: 162_000, output: 3_760_000, cache_read: 609_000_000, cache_write_5m: 0, cache_write_1h: 3_645_000, api_price_usd: 234.6 },
    { agent: "codex", requests: 580, input: 23_200, output: 540_000, cache_read: 87_000_000, cache_write_5m: 0, cache_write_1h: 522_000, api_price_usd: 22.4 },
  ],
  unpriced_models: [],
  measured_savings: {
    source: "Footnote Lean (usage/lean.jsonl)",
    total_saved_bytes: 3_516_000,
    total_saved_tokens_estimate: 879_000,
    shell: { commands: 640, before_bytes: 2_998_000, after_bytes: 1_322_000, saved_bytes: 1_676_000, saved_tokens_estimate: 419_000, saved_share: 0.559, handles_stored: 512, handles_retrieved: 11, miss_rate: 0.021, by_family: [], by_day: [] },
    footnote: { calls: 412, saved_bytes: 1_840_000, saved_tokens_estimate: 460_000 },
  },
};

// `footnote options`, only the entries the window reads. Gain and cost are the engine catalogue's text for this option.
const rewrite = {
  key: "memory.skill_rewrite", default: false, value: false, locked: false, reason: null, source: "default", range: null,
  gain: "Agents may change the skills you reuse to fit your projects: they get `footnote_skill_edit`, and after a skill's script fails they are asked once whether the skill itself was wrong. Worth it when the same skills come back session after session",
  cost: "Each change request costs one more agent turn, about as much as sending a third of the session's context once as fresh input (see `BENCHMARKS.md`). Later sessions read a changed skill again, and a change that does worse is rolled back. Changes to a skill's scripts wait for your review",
};
const leanRulesOpt = {
  key: "memory.lean_rules", default: false, value: false, locked: false, reason: null, source: "default",
  gain: "Injects Footnote's Lean B write-less rules (code ladder, never-cut list, diff-sized edits, prose level) once at SessionStart",
  cost: "Adds ~500 tokens to the cached session prefix; opt-in and off by default (BENCHMARKS.md)",
};
const leanProseOpt = {
  key: "memory.lean_prose", default: "lite", value: "lite", locked: false, reason: null, source: "default",
  choices: ["off", "lite", "full", "ultra"],
  gain: "Reply prose level when memory.lean_rules is on (off = code rules only; lite, full or ultra for chat replies; always off for docs, commits, PR bodies and user-facing text)",
  cost: "Stronger compression shortens chat replies only (output is a small share of billed cost); never applied to durable text",
};
const skillsOpt = {
  key: "memory.skills", default: false, value: false, locked: false, reason: null, source: "default", range: null,
  gain: "Each prompt may get up to 2 skills from the themes you indexed (`footnote skills index`), extracting the task sentence (skipping pasted logs and code) and matching by meaning (`dense_cosine >= 0.65` when resident models are loaded) or 40% topic-word coverage otherwise",
  cost: "Held-out at 100 skills: 88.9% right lexical / 94.4% right hybrid, 2.8% wrong, 0% on plain prompts (BENCHMARKS.md); a few ms per theme per prompt",
};
const crawlerOpt = {
  key: "library.crawler_enabled",
  default: true,
  value: true,
  locked: false,
  reason: null,
  source: "default",
  gain: "Allow Footnote to crawl documentation websites and refresh cached web docs",
  cost: "Off: blocks all outbound doc crawling, refreshes and auto-docs network fetches; local folder indexing, search and Footnote corpus/bundle imports keep working offline",
};
const corporaDirOpt = {
  key: "library.corpora_dir",
  default: "",
  value: "",
  locked: false,
  reason: null,
  source: "default",
  gain: "Store locally indexed folder corpora in a chosen directory (empty uses <state>/corpora/)",
  cost: "Must be an absolute directory path without .. or symlinks/reparse points; company policy can lock this folder",
};
// Memory health (#312): the two lifetimes as `footnote options` sends them, and the last check as `memory health --last`.
const handoffTtlOpt = {
  key: "memory.handoff_ttl_hours", default: 48, value: 48, range: [1, 8760], locked: false, reason: null, source: "default",
  gain: "Shorter: a handoff leaves recall sooner, so a new session is not steered by old work. Counted from the moment it was saved",
  cost: "Shorter: a handoff nobody picked up within this many hours is no longer offered; it stays as history and `footnote memory-restore` brings it back",
};
const sessionTtlOpt = {
  key: "memory.session_ttl_days", default: 14, value: 14, range: [1, 365], locked: false, reason: null, source: "default",
  gain: "Shorter: session notes leave recall sooner, so current memories are not crowded out",
  cost: "Shorter: older session notes are retired; they stay as history and `footnote memory-restore` brings them back",
};
const healthLast = (over = {}) => ({
  last: { ran_at: Math.floor(Date.now() / 1000) - 3 * 3600, trigger: "daemon", handoffs: 1, sessions: 4, handoff_ttl_hours: 48, session_ttl_days: 14, error: null, ...over },
  handoff_ttl_hours: 48, session_ttl_days: 14,
});
const healthRun = { dry_run: false, handoff_ttl_hours: 48, session_ttl_days: 14, handoffs: 2, sessions: 3, retired: [], _delayMs: 900 };
const options = (o = {}, gpu = {}, lean = {}, sk = {}, cr = {}, cd = {}) => ({ options: [{ key: "memory.enabled", value: true }, { ...skillsOpt, ...sk }, { ...rewrite, ...o },
  handoffTtlOpt, sessionTtlOpt,
  { key: "memory.resident", value: true, locked: false }, { key: "memory.idle_seconds", value: 1800, locked: false },
  { key: "library.embed_paused", value: false, locked: false }, { key: "library.embed_effort", value: "medium", locked: false, choices: ["low", "medium", "high"] }, { key: "library.auto_docs", value: true, locked: false }, { ...crawlerOpt, ...cr }, { ...corporaDirOpt, ...cd },
  { key: "library.embed_gpu", default: false, value: false, locked: false, reason: null, source: "default", ...gpu },
  { ...leanRulesOpt, ...(lean.rules ?? lean) },
  { ...leanProseOpt, ...(lean.prose ?? {}) },
  { key: "launcher.quick_palette_hotkey", default: false, value: false, locked: false, reason: null, source: "default" },
  { key: "launcher.update_check", default: true, value: true, locked: false, reason: null, source: "default" }] });
const history = "C:\\Users\\maya\\AppData\\Local\\footnote\\skills\\agent\\.history";
const review = (skills_pending) => ({ pending: skills_pending.length ? [
  { id: 88, kind: "preference", scope: "global", observed_at: "2026-11-21", text: "Prefers one pull request per issue, merged only after CI passes." }] : [], duplicates: [], old_sessions: [], unused: [], counts: {}, skills_pending });
const pending = [
  { name: "css-transitions", scope: "global", revision: 3, changed: ["scripts/check.mjs"], at: "2026-11-21T16:42:10Z", by: "agent",
    agent: "claude-code", model: "claude-opus-5-5", session: "8c41d07e-2a9f-4c11-9b04-2d9f81c3e6a1",
    reason: "The check flagged transitions on prefers-reduced-motion users as missing; it now reads the media query before failing.",
    files: `${history}\\global\\css-transitions\\3\\files` },
  { name: "release-checklist", scope: "atlas-api", revision: 2, changed: ["scripts/verify.sh", "SKILL.md"], at: "2026-11-20T09:15:00Z", by: "agent",
    agent: "codex", model: "gpt-6.1-terra", session: "019a4c2e-5b1d-7f20-8a33-6e4c9f12b7d0",
    reason: "This repo publishes from the release branch, not main; the verify step checked out the wrong branch and failed every time.",
    files: `${history}\\project-atlas-api\\release-checklist\\2\\files` },
  { name: "postgres-zero-downtime-migrations", scope: "harbor-web", revision: 5, changed: ["scripts/lint_migrations.py"], at: "2026-11-18T13:02:44Z", by: "agent",
    agent: "claude-code", model: "claude-sonnet-5-5", session: "3f2a1b9c-77aa-4e0b-9d51-0c2e6a1f8b47",
    reason: "Added a guard for the advisory lock the deploy uses, so the lint no longer reports the lock statement as an unsafe migration.",
    files: `${history}\\project-harbor-web\\postgres-zero-downtime-migrations\\5\\files` },
];
// `footnote skills diff <name>`: the line diff the review shows (#472), with each side's line number.
const line = (op, text, old, nw) => ({ op, text, old: op === "+" ? null : old, new: op === "-" ? null : nw });
// A folded run with its lines, as the engine sends it (runs over 500 lines come without them).
const fold = (fromOld, fromNew, texts) => ({ op: "…", text: `${texts.length} unchanged line${texts.length === 1 ? "" : "s"}`,
  lines: texts.map((t, k) => line(" ", t, fromOld + k, fromNew + k)) });
const diff = {
  name: "css-transitions", scope: "global", revision: 3, base_revision: 2, folder: pending[0].files,
  files: [{ file: "scripts/check.mjs", status: "changed", lines: [
    fold(1, 1, ["// Fails when a CSS transition has no reduced-motion fallback.", "import { readFileSync } from \"node:fs\";", "import { parse } from \"./css.mjs\";", "", "const file = process.argv[2];", "if (!file) {", "  console.error(\"usage: check.mjs <file.css>\");", "  process.exit(2);", "}", "const sheet = parse(readFileSync(file, \"utf8\"));", "let failed = 0;", "const fail = (rule, why) => {", "  failed += 1;", "  console.log(`${rule.selectorText}: ${why}`);", "};", "const hasReducedMotion = (rule) =>", "  sheet.reducedMotion.has(rule.selectorText);", ""]),
    line(" ", "for (const rule of sheet.cssRules) {", 19, 19),
    line(" ", "  if (!rule.style?.transition) continue;", 20, 20),
    line("-", "  if (!hasReducedMotion(rule)) fail(rule, \"no reduced-motion fallback\");", 21),
    line("+", "  const guarded = rule.parentRule?.media?.mediaText.includes(\"prefers-reduced-motion\")", null, 21),
    line("+", "    || hasReducedMotion(rule);", null, 22),
    line("+", "  if (!guarded) fail(rule, \"no reduced-motion fallback\");", null, 23),
    line(" ", "}", 22, 24),
    { op: "…", text: "612 unchanged lines (open the folder to read them)" }, // over 500: counted only
  ] }],
};
// Two files: a script and a prose step.
const diff2 = {
  name: "release-checklist", scope: "atlas-api", revision: 2, base_revision: 1, folder: pending[1].files,
  files: [
    { file: "scripts/verify.sh", status: "changed", lines: [
      line(" ", "set -euo pipefail", 1, 1),
      line("-", "git checkout main", 2),
      line("+", "git checkout \"${RELEASE_BRANCH:-release}\"", null, 2),
      line(" ", "cargo test --locked", 3, 3),
      fold(4, 4, ["cargo clippy --locked -- -D warnings", "", "branch=$(git rev-parse --abbrev-ref HEAD)", "echo \"verified $branch\"", "", "if [ -n \"${CI:-}\" ]; then", "  echo \"::notice::release verified\"", "fi", "", "git checkout -", "", "exit 0"]),
    ] },
    { file: "SKILL.md", status: "changed", lines: [
      fold(1, 1, ["---", "name: release-checklist", "description: Steps to cut and verify a release of this repo.", "---", "# Release checklist", "", "1. Update CHANGELOG.md.", "2. Bump the version in Cargo.toml.", ""]),
      line(" ", "## Verify", 10, 10),
      line("-", "Run `scripts/verify.sh` from main.", 11),
      line("+", "Run `scripts/verify.sh`; it checks out the release branch (`RELEASE_BRANCH`, default `release`).", null, 11),
    ] },
  ],
};
const diff3 = {
  name: "postgres-zero-downtime-migrations", scope: "harbor-web", revision: 5, base_revision: 4, folder: pending[2].files,
  files: [{ file: "scripts/lint_migrations.py", status: "changed", lines: [
    fold(1, 1, ["#!/usr/bin/env python3", "import re, sys", "from pathlib import Path", "", "LOCK_RE = re.compile(r\"\\bLOCK\\s+TABLE\\b\", re.IGNORECASE)"]),
    line(" ", "def check_statement(sql: str) -> list[str]:", 6, 6),
    line(" ", "    errors = []", 7, 7),
    line("-", "    if \"lock\" in sql.lower():", 8),
    line("+", "    if LOCK_RE.search(sql) and \"pg_advisory_lock\" not in sql.lower():", null, 8),
    line(" ", "        errors.append(\"explicit table lock blocks concurrent writes\")", 9, 9),
    line(" ", "    return errors", 10, 10),
  ] }],
};

/** The Add project browser's sample tree. */
const tree = {
  "D:/": ["work", "archive", "docs"],
  "D:/work": ["atlas-api", "harbor-web", "ledger-sync", "shop-api", "notes"],
  "D:/archive": ["old-prototype"],
  "C:/Users/sample": ["Desktop", "Documents", "Downloads", "source"],
  "C:/Users/sample/source": ["playground", "tools"],
};
const repos = new Set(["atlas-api", "harbor-web", "ledger-sync", "shop-api", "playground"]);
const sampleFiles = (opts, key) => {
  const exts = Array.isArray(opts) ? opts.map((x) => x.toLowerCase()) : opts ? ["gguf"] : [];
  if (!exts.length) return [];
  const all = {
    "C:/Users/sample": [
      { name: "embeddinggemma-300m-Q8_0.gguf", path: "C:/Users/sample/embeddinggemma-300m-Q8_0.gguf", bytes: 328_576_000 },
      { name: "team-handbook.db", path: "C:/Users/sample/team-handbook.db", bytes: 6_400_000 },
      { name: "sqlite-guide-3.47.fnbundle", path: "C:/Users/sample/sqlite-guide-3.47.fnbundle", bytes: 4_800_000 },
      { name: "third-party-app.db", path: "C:/Users/sample/third-party-app.db", bytes: 920_000 },
      { name: "ggml-vulkan.dll", path: "C:/Users/sample/ggml-vulkan.dll", bytes: 43_912_704 },
      { name: "ggml-vulkan.dll.sig", path: "C:/Users/sample/ggml-vulkan.dll.sig", bytes: 64 },
    ],
    "D:/docs": [
      { name: "team-handbook.db", path: "D:/docs/team-handbook.db", bytes: 6_400_000 },
    ],
  }[key] ?? [];
  return all.filter((f) => exts.some((e) => f.name.toLowerCase().endsWith(`.${e}`)));
};
export function mockFolders(path, opts) {
  const drives = ["C:/", "D:/"];
  if (!path) return { path: null, parent: null, drives, home: "C:/Users/sample", folders: [] };
  const key = path.replace(/\/+$/, "") || path;
  const names = tree[key] ?? tree[`${key}/`] ?? [];
  const base = key.endsWith(":") ? `${key}/` : `${key}/`;
  return { path: key, parent: key.includes("/") ? key.slice(0, key.lastIndexOf("/")) || null : null, git: repos.has(key.split("/").pop()),
    drives, folders: names.map((name) => ({ name, path: `${base}${name}`.replace("//", "/"), git: repos.has(name) })),
    files: sampleFiles(opts, key) };
}

const corpora = {
  corpora_dir: "C:/Users/sample/AppData/Local/footnote/corpora",
  corpora_dir_locked: false,
  corpora_dir_reason: null,
  corpora: [
  // `index` (#425): folder corpora only; doc sites report theirs in `docs list`.
  { path: "D:/docs/atlas.db", exists: true, index: "missing" },
  { path: "C:/Users/sample/AppData/Local/footnote/corpora/handbook.db", exists: true, index: "built" },
  { path: "C:/Users/sample/AppData/Local/footnote/docs/rust-perf-book/latest.db", exists: true, index: null },
  { path: "C:/Users/sample/AppData/Local/footnote/docs/jiff-guide/1.0.db", exists: true, index: null },
  { path: "C:/Users/sample/.t3/worktrees/footnote/wt-1/bench/work/run-1/ens/k.db", exists: false },
  // On a drive or share that is away: the engine cannot tell, so it is shown as unreadable and kept by the clear.
  { path: "Z:/library/specs.db", exists: null },
  { path: "E:/old/handbook.db", exists: false }],
};

const docsList = { docs: [
  ["react", "19", "npm", ["harbor-web", "docs-portal"], 412, 38],
  ["nextjs", "15", "npm", ["harbor-web"], 371, 9, [576, 2775]],
  ["tailwindcss", "3.4", "npm", ["harbor-web"], 120, 6],
  ["pandas", "3.1", "pypi", ["data-pipeline"], 1879, 39, [448, 7097]],
  ["pydantic", "2.14", "pypi", ["atlas-api", "data-pipeline"], 93, 7],
  ["python", "3.13", "pypi", ["atlas-api", "data-pipeline"], 540, 65],
  ["pyo3-guide", "0.22.6", "cargo", ["ledger-sync"], 41, 5],
  ["rust-perf-book", "latest", "cargo", ["ledger-sync", "infra"], 28, 7],
  ["jiff-guide", "1.0", "cargo", ["ledger-sync"], 1, 0],
  ["docsrs-numpy", "0.22.1", "cargo", [], 319, 12, [1576, 3621], "keyword-only"],
  ["duckdb", "1.5", null, [], 441, 18]].map(([site, version, ecosystem, used_by, pages, mbs, prog, idle]) => ({
  site, version, ecosystem, used_by, pages, bytes: mbs * 1e6, modified_unix: 1763683200,
  // The keyword index (#425): one of each state.
  index: { pandas: "stale", "docsrs-numpy": "missing", duckdb: "missing", nextjs: "building" }[site] ?? "built",
  db: `C:/Users/sample/AppData/Local/footnote/docs/${site}/${version}.db`,
  ...(prog ? { state: idle ?? "embedding", done: prog[0], total: prog[1] } : { state: "ready" }) })), paused: false, effort: "medium" };

export const fixtures = {
  ok: { status, projects, activity, "models list": models, "models import": { imported: true, name: "embeddinggemma-300m-q8_0", note: "`footnote models use embeddinggemma-300m-q8_0` makes Footnote Memory use it; its vectors are computed at the next session start. It uses the embeddinggemma family's query and passage prefixes. Its licence is unknown: check the model card before use at work." }, "code-map": codeMap, "code-map --root D:/work/atlas-api --block src": codeMapSrc, "code-map --root D:/work/atlas-api --depth 0": codeIo, "code-map --root D:/work/ledger-sync --depth 0": { ...codeIo, root: "D:/work/ledger-sync" }, "code-impact": codeImpact, code, usage, "config set": {},
    options: options(), "memory health --last": healthLast(), "memory health": healthRun, "agent-ask": { queued: true, agent: "claude", session: "3f2a1b9c-77aa-4e0b-9d51-0c2e6a1f8b47", delivery: "next-turn" }, "agent-commit": { agent: "claude", before: 4, uncommitted: 0, unpushed: 0, said: "Committed 2 commits (feat: sync retries; docs: README). Pushed main to origin. Left nothing." }, "projects add": { added: true, name: "shop-api", path: "D:/work/shop-api" }, "projects ignore": { ignored: true }, "projects unignore": { ignored: false }, "install --memory": { installed: true },
    "update --check": { installed: "0.1.0-alpha.3", latest: "0.1.0-alpha.4", newer: true, installer: "Footnote-Setup-0.1.0-alpha.4-x64.exe",
      published_at: new Date(Date.now() - 51 * 60000).toISOString(),
      notes: "## Release Notes\n\nSecond alpha. The headline is a Windows installer that brings the desktop launcher, in the tray. Expect rough edges and\nbreaking changes between versions.\n\n### New\n\n- **Windows installer** (`Footnote-Setup-0.1.0-alpha.3-x64.exe`, #125): the engine and the desktop launcher in one step, for\n  your user, with no administrator rights.\n  - **Always added:** a Start menu shortcut.\n  - **On by default:** Footnote starts in the tray (notification area) when you sign in, and goes on PATH. Both can be\n    unchecked.\n  - **Off by default:** a desktop shortcut, and connecting the coding agents found now (`footnote install`).\n  - It carries the Visual C++ runtime the engine needs, so it runs on a fresh Windows.\n  - **Upgrades:** safe while your agents use Footnote. The old binary is set aside, and their MCP servers keep running.\n  - **Uninstall:** takes Footnote out of your agents first, and keeps your data.\n- **Launcher:**\n  - It starts in the tray without opening a window, and runs once: opening it again shows the window that is already open.\n  - A new **Skills** screen: the skill-rewrite switch with its cost, and your review of pending skill changes (#461).\n- **Agent skill layer, opt-in** (#453, #455, #458, #459, #460):\n  - Agents can propose edits to the skills they use, through `footnote_skill_edit`. Each edit passes check gates, and you\n    review it.\n  - An edit that does worse in trials is rolled back.\n  - Skills that are never read stop being suggested.\n  - Off until you turn on `memory.skill_rewrite`.\n- **Curated skills:** 23 agent skills rewritten, each with a check script (#439).\n- **Library:** search hits carry the crawled page's URL (#438). A refresh re-indexes a page whose words were only reordered\n  (#431).\n- **Memory:** a project's handoffs retire once delivered (#436).\n- **Code:** a Rust project in a subfolder (a Tauri app's `src-tauri`, `backend/`) now gets its compiler indexer (#428).\n\n### Before you install\n\n- **Nothing is code-signed.** Windows SmartScreen asks once: **More info**, then **Run anyway**. Check the file against its\n  `.sha256` first.\n- **Windows 11 hides new tray icons.** It puts them behind the `^` arrow next to the clock. To keep Footnote visible:\n  Settings > Personalization > Taskbar > Other system tray icons > Footnote.\n- **Linux needs glibc 2.38 or newer** (Ubuntu 24.04, Debian 13, Fedora 39 or later). The launcher is Windows-only for now.\n- Encrypted memory (`--features encryption`) is experimental and not in these binaries.\n\n### Install\n\n- **Windows, with the launcher:** download `Footnote-Setup-0.1.0-alpha.3-x64.exe` below and run it.\n- **Windows, command line only:**\n  `powershell -ExecutionPolicy Bypass -c \"irm https://gitlab.com/johanproust/footnote/-/releases/v0.1.0-alpha.3/downloads/footnote-installer.ps1 | iex\"`\n- **Linux x64:**\n  `curl --proto '=https' --tlsv1.2 -LsSf https://gitlab.com/johanproust/footnote/-/releases/v0.1.0-alpha.3/downloads/footnote-installer.sh | sh`\n\nThen follow [HOW-TO.md](https:/" },
    "update --download": { installer: "C:/Users/sample/AppData/Local/footnote/updates/Footnote-Setup-0.1.0-alpha.4-x64.exe", version: "0.1.0-alpha.4" },
    "gpu enable": { enabled: true, cached: false },
    "gpu disable": { enabled: false, removed: true, restart_required: false },
    "gpu restart": { stopped: 0, removed_pending_addon: false, resumed_docs: false, live_worker_blocks_restart: false },
    jobs: { jobs: [], total: 0, hidden: 0 },
    "memory-review": review(pending), "skills list": { themes: [{ theme: "agents", skills: 25 }, { theme: "claude-codex", skills: 18 }], agent: [], detected: [{ theme: "agents", skills: 25, indexed: true, folders: [] }] },
    "skills sync": { themes: [{ theme: "agents", skills: 25 }, { theme: "claude-codex", skills: 18 }], synced: [], skipped_themes: [], agent: [], detected: [] },
    "skills approve": {}, "skills reject": {}, "memory-restore": {}, forget: {}, "corpora remove": { removed: 1 }, "code-index": { indexed: true },
    "code-index --preview": { canonical_root: "D:/work/shop-api", files: 342, bytes: 1_840_000, truncated: false, large_repo: false, elapsed_ms: 14 },
    "code-index-offer later": { version: 1, canonical_root: "D:/work/shop-api", choice: "later", updated_at_unix: 1_764_000_000, expires_at_unix: 1_764_604_800 },
    "code-index-offer ignore": { version: 1, canonical_root: "D:/work/shop-api", choice: "ignore", updated_at_unix: 1_764_000_000 },
    "code-index-offer status": { suppressed: false, pref: null },
    "code-index-offer revoke": { removed: true },
    "docs auto": {
      enabled: true,
      crawler_enabled: true,
      projects: [
        { name: "harbor-web", root: "D:/work/harbor-web", consent: "pending", libraries: [{ name: "vite", version: "6.0" }, { name: "lucide-react", version: "0.460" }], hosts: ["github.com"] },
        { name: "atlas-api", root: "D:/work/atlas-api", consent: "yes", libraries: [{ name: "axum", version: "0.8" }, { name: "tokio", version: "1.42" }], hosts: ["docs.rs"] },
      ],
    },
    "docs auto --yes": { ok: true },
    "docs auto --no": { ok: true },
    corpora,
    "memory-list": { total: 6, scopes: [{ scope: "atlas-api", memories: 3 }, { scope: "global", memories: 2 }, { scope: "harbor-web", memories: 1 },
      ...["ledger-sync", "old-prototype", "design-notes", "site", "infra", "mobile-app", "data-pipeline", "billing", "docs-portal",
        "2026-11-21-research-scratch"].map((scope) => ({ scope, memories: 1 }))], memories: [
      { id: 17, kind: "fact", scope: "atlas-api", observed_at: "2026-11-12", text: "The API keeps cursor pagination; offset pagination was dropped after the slow-count incident. Pages hold 50 items; the cursor is opaque and signed.", tags: [] },
      { id: 42, kind: "preference", scope: "global", observed_at: "2026-11-10", text: "Prefers small pull requests with tests run locally before review.", tags: ["review"] },
      { id: 51, kind: "fix", scope: "atlas-api", observed_at: "2026-11-15", text: "Migrations ran twice under two replicas; an advisory lock now guards them. Run them from the release job only.", tags: ["db"], origin: "claude-code" },
      { id: 63, kind: "session", scope: "harbor-web", observed_at: "2026-11-18", text: "Session: moved the checkout form to server actions, kept the old route behind a flag until Friday.", tags: [] },
      { id: 70, kind: "preference", scope: "global", observed_at: "2026-11-19", text: "Wants dates written as 22 Nov 2026 in every user-facing text, never 11/22.", tags: [] },
      { id: 74, kind: "fact", scope: "atlas-api", observed_at: "2026-11-21", text: "The staging database is reset every Monday at 06:00 UTC.", tags: ["ops"] }] },
    "docs list": docsList, "skills diff release-checklist": diff2, "skills diff postgres-zero-downtime-migrations": diff3, "skills diff": diff,
    "find -- fetch_page": { query: "fetch_page", products: [
      { product: "memory", state: "ok", results: [
        { id: 17, title: "The API keeps cursor pagination; offset pagination was dropped after the slow-count incident.", detail: "fact · atlas-api · 2026-11-12" }] },
      { product: "library", state: "ok", corpora: 1, problems: [], results: [
        { id: 311, title: "Pagination", detail: "docs/api/guide.md:84", snippet: "Pass the cursor from the previous page; pages hold 50 items by default.", source: "D:/docs/atlas.db" }] },
      { product: "code", state: "ok", results: [
        { title: "function fetch_page", detail: "crates/store/src/pages.rs:41", snippet: "pub async fn fetch_page(db: &Pool, cursor: Option<Cursor>, limit: u32) -> Result<Page>", source: "D:/work/atlas-api", references: 3 }] }] },
    "find --": { query: "pagination", products: [
      { product: "memory", state: "ok", results: [
        { id: 17, title: "The API keeps cursor pagination; offset pagination was dropped after the slow-count incident.", detail: "fact · atlas-api · 2026-11-12" },
        { id: 42, title: "Prefers small pull requests, one per piece of work, with tests run locally before review.", detail: "preference · global · 2026-11-10" }] },
      { product: "library", state: "ok", corpora: 1, problems: [], results: [
        { id: 311, title: "Pagination", detail: "docs/api/guide.md:84", snippet: "Pass the cursor from the previous page; pages hold 50 items by default.", source: "D:/docs/atlas.db" }] },
      { product: "code", state: "not_a_symbol", results: [] }] } },
  // A download in progress: the install never answers and `jobs` reports its bytes.
  installing: {
    status, projects, activity, "models list": models,
    jobs: { jobs: [{ kind: "models.install", label: "jina-v5-nano model.gguf", state: "running", unit: "bytes", done: 97_000_000, total: 232_883_776 }], total: 1, hidden: 0 },
  },
  // GPU add-on downloading and verifying (#677).
  gpu_downloading: {
    status, projects, activity, corpora,
    "docs list": docsList,
    options: options(),
    jobs: { jobs: [{ kind: "gpu.download", label: "ggml-vulkan.dll", state: "running", unit: "bytes", done: 18_400_000, total: 42_500_000 }], total: 1, hidden: 0 },
  },
  // GPU add-on installed and active (#677).
  gpu_active: {
    status: {
      ...status,
      embedding_device: {
        ...status.embedding_device,
        addon_installed: true,
        enabled: true,
        workers_running: true,
        documents: "GPU when one is found, else CPU",
        detail: null,
        last_run: "GPU AMD Radeon RX 6800 (Vulkan)",
      },
    },
    projects, activity, corpora,
    "docs list": docsList,
    options: options({}, { value: true, source: "user" }),
    jobs: { jobs: [], total: 0, hidden: 0 },
    "gpu disable": { enabled: false, removed: true, restart_required: false },
    "gpu restart": { stopped: 1, removed_pending_addon: false, resumed_docs: false, live_worker_blocks_restart: false },
  },
  // Discrete GPU detected, but no OS Vulkan loader (`vulkan-1.dll`) present (#677).
  gpu_no_driver: {
    status: {
      ...status,
      embedding_device: {
        ...status.embedding_device,
        vulkan_driver: false,
        detail: "no Vulkan driver (vulkan-1.dll) found; install your GPU vendor's graphics driver (no Vulkan SDK needed)",
      },
    },
    projects, activity, corpora,
    "docs list": docsList,
    options: options(),
    jobs: { jobs: [], total: 0, hidden: 0 },
  },
  // GPU add-on download/SHA-256 verification error (#677).
  gpu_error: {
    status, projects, activity, corpora,
    "docs list": docsList,
    options: options(),
    jobs: { jobs: [], total: 0, hidden: 0 },
    "gpu enable": { error: "the GPU add-on's SHA-256 does not match the release checksum; nothing was kept" },
  },
  // A build without llama.cpp (#556): GGUF cards say so and their actions are off.
  nollama: { status, projects, activity, options: options(), "config set": {}, "models list": { ...models, llama: false } },
  // One product switched off and one left out of the build: the switch's two other states.
  off: {
    status: { ...status, products: { ...status.products, code: { built: false }, library: { built: true, enabled: false } } },
    projects, activity, usage, "docs list": docsList, "docs auto": { enabled: false, crawler_enabled: true, projects: [] }, "config set": {},
    corpora: {
      ...corpora,
      corpora_dir: "C:/ProgramData/footnote/company-corpora",
      corpora_dir_locked: true,
      corpora_dir_reason: "managed laptops store local corpora on the encrypted company volume",
    },
    // A company policy forces skill rewriting, GPU embedding, Lean B, and corpora dir: each control shows the policy's reason instead.
    options: options(
      { locked: true, source: "policy", reason: "agents may not write instructions for other agents on managed laptops" },
      { locked: true, source: "policy", reason: "managed laptops keep the GPU free" },
      { locked: true, source: "policy", reason: "managed laptops keep experimental Lean B rules off" },
      { locked: true, source: "policy", reason: "managed laptops disable skill suggestions" },
      { value: false, locked: true, source: "policy", reason: "managed laptops run offline without web crawling" },
      { value: "C:/ProgramData/footnote/company-corpora", locked: true, source: "policy", reason: "managed laptops store local corpora on the encrypted company volume" },
    ),
    "skills list": { themes: [], agent: [], detected: [] },
    "memory-review": review([]),
    "find --": { query: "zebra", products: [
      { product: "memory", state: "nothing_found", results: [] },
      { product: "library", state: "off", results: [] },
      { product: "code", state: "not_built", results: [] }] },
  },
  lean_error: {
    ...{ status, projects, activity, usage, corpora, "docs list": docsList, "docs auto": { enabled: true, crawler_enabled: true, projects: [] }, options: options() },
    "config set": { error: "could not save memory.json (permission denied)" },
  },
  empty: {
    "memory health --last": { last: null, handoff_ttl_hours: 48, session_ttl_days: 14 },
    "memory health": { ...healthRun, handoffs: 0, sessions: 0 },
    "memory-list": { total: 0, scopes: [], memories: [] },
    status: {
      ...status,
      embedding_device: {
        ...status.embedding_device,
        discrete_gpu: false,
        gpu_name: null,
        vulkan_driver: false,
      },
      products: {
        code: { built: true, graphs: 0, rust_indexer: false },
        library: { built: true },
        memory: { built: true, enabled: true, memories: 0, saved_last_7_days: 0, recalls_last_7_days: 0, agents: [] },
      },
      models: { ...models, models: models.models.filter((m) => !m.imported).map((m) => ({ ...m, installed: false, used_by_memory: false, bytes: undefined })) },
    },
    projects: { projects: [] },
    activity: { activity_log: false, days: [], most_used: [] },
    usage: { ...usage, totals: Object.fromEntries(Object.keys(usage.totals).map((k) => [k, 0])), by_day: [], by_model: [], by_agent: [],
      measured_savings: { source: "Footnote Lean (usage/lean.jsonl)", total_saved_bytes: 0, total_saved_tokens_estimate: 0, shell: { commands: 0, before_bytes: 0, after_bytes: 0, saved_bytes: 0, saved_tokens_estimate: 0, saved_share: 0, handles_stored: 0, handles_retrieved: 0, miss_rate: 0, by_family: [], by_day: [] }, footnote: { calls: 0, saved_bytes: 0, saved_tokens_estimate: 0 } } },
    "models list": { ...models, models: models.models.filter((m) => !m.imported).map((m) => ({ ...m, installed: false, used_by_memory: false, bytes: undefined })) },
    options: options({ value: true, source: "user" }), "memory-review": review([]), "skills list": { themes: [], agent: [], detected: [{ theme: "agents", skills: 12, indexed: false, folders: [] }] }, "skills sync": { themes: [{ theme: "agents", skills: 12 }], synced: [{ theme: "agents", skills: 12 }], skipped_themes: [], agent: [], detected: [] }, "config set": {},
    corpora: { corpora: [] }, "docs list": { docs: [] }, "docs auto": { enabled: true, crawler_enabled: true, projects: [] }, jobs: { jobs: [], total: 0, hidden: 0 },
    "find --": { query: "pagination", products: [
      { product: "memory", state: "empty", results: [] },
      { product: "library", state: "empty", results: [] },
      { product: "code", state: "empty", results: [] }] },
  },
};

// Engine plugins (#388): the exact shapes of `footnote plugins list | install | verify | remove | upgrade` (src/plugins.rs).
const PLUGIN_RELEASE = "https://gitlab.com/johanproust/footnote/-/releases/v0.17.0";
const PLUGIN_RELEASE_NEXT = "https://gitlab.com/johanproust/footnote/-/releases/v0.18.0";
const PLUGIN_KEY_ID = "7c4e1a9b3f20d6e8";
const PLUGIN_VERIFICATION = `the file's SHA-256 and its Ed25519 signature by a pinned Footnote release key (key id ${PLUGIN_KEY_ID}) are checked before the file is placed; the recorded SHA-256, engine version, ABI and company policy are checked again before each load or use; SHA-256 pinned in this engine`;
const GPU_PATH = "C:/Users/sample/AppData/Local/footnote/gpu/ggml-vulkan.dll";
const GPU_SHA = "9f2c41d07be35a8e6c1f0d94b7a2e58c3d6f10a4b9e72c85d0f3a6e1b4c79d22";
const hoursAgo = (h) => Math.floor(Date.now() / 1000) - Math.round(h * 3600);
/** One `plugins list` row; defaults to the installed and verified GPU add-on. */
const pluginRow = (over = {}) => ({
  id: "gpu-vulkan", name: "Vulkan GPU acceleration",
  purpose: "Accelerate Library document embeddings on a discrete Vulkan GPU (~6x faster bulk indexing)",
  trigger: "Discrete GPU with Vulkan driver present", platform: "windows-x64", version: "0.17.0",
  installed_version: "0.17.0", abi_version: 1, required_abi_version: 1, estimated_bytes: 44_000_000, size_bytes: 43_912_704,
  source: PLUGIN_RELEASE, installed: true, enabled: true, verified: true, last_verified: hoursAgo(2), path: GPU_PATH,
  policy: { action: "allow", reason: null }, needs_upgrade: false, abi_mismatch: false, job_kind: "gpu.download", ...over,
});
/** A plugin before it is installed: no receipt, so every installed field is null. */
const notInstalled = (over = {}) => pluginRow({ installed_version: null, abi_version: null, size_bytes: null, installed: false,
  enabled: false, verified: false, last_verified: null, path: null, ...over });
const pluginList = (plugins, over = {}) => ({ platform: "windows-x64", engine_version: "0.17.0", abi_version: 1, plugins, ...over });
/** `plugins install <id>` without `--yes`: the offer, and nothing fetched. */
const pluginOffer = (p) => ({ needs_consent: true, installed: false, plugin: {
  id: p.id, name: p.name, purpose: p.purpose, reason: p.trigger, trigger: p.trigger, platform: p.platform, version: p.version,
  abi_version: p.required_abi_version, size_bytes: p.estimated_bytes, source: PLUGIN_RELEASE, verification: PLUGIN_VERIFICATION,
  command: `footnote plugins install ${p.id} --yes` } });
const pluginInstalled = (p, pre_approved = false) => ({ needs_consent: false, installed: true, pre_approved,
  result: { enabled: true, cached: false }, plugin: pluginRow({ ...p, installed: true, verified: true, last_verified: hoursAgo(0) }) });
const pluginVerified = (id = "gpu-vulkan") => ({ id, verified: true, version: "0.17.0", abi_version: 1, sha256: GPU_SHA, last_verified: hoursAgo(0) });
const noUpgrade = { upgraded: [], pending: [], failed: [], up_to_date: ["gpu-vulkan"] };
const nothingInstalled = { "plugins verify": { verified: true, plugins: [] }, "plugins upgrade": { upgraded: [], pending: [], failed: [], up_to_date: [] } };
/** A second catalog entry the sample states use to show allow and pre-approve side by side (invented sample data). */
const ocrRow = (over = {}) => notInstalled({ id: "pdf-ocr", name: "Scanned PDF text recognition",
  purpose: "Read text from scanned PDF pages and images while a Library indexes them",
  trigger: "A Library folder holds scanned PDFs or images", estimated_bytes: 61_000_000, job_kind: "plugins.pdf-ocr", ...over });
const pluginReads = (list, extra = {}) => ({
  "plugins list": list,
  "plugins install gpu-vulkan": pluginOffer(notInstalled()),
  "plugins install gpu-vulkan --yes": pluginInstalled(notInstalled()),
  "plugins install pdf-ocr": pluginOffer(ocrRow()),
  "plugins install pdf-ocr --yes": pluginInstalled(ocrRow()),
  "plugins verify gpu-vulkan": pluginVerified(),
  "plugins verify": { verified: true, plugins: [pluginVerified()] },
  "plugins remove gpu-vulkan": { enabled: false, removed: true, restart_required: false, live_worker_blocks_removal: false, id: "gpu-vulkan" },
  "plugins upgrade": noUpgrade,
  "plugins upgrade --yes": noUpgrade,
  "gpu restart": { stopped: 1, removed_pending_addon: true, resumed_docs: false, live_worker_blocks_restart: false },
  ...extra,
});
// GGUF runtime providers (#1256): invented sample rows and numbers, for screenshots only.
const ggufProviders = { active: "gguf-runtime", providers: [
  { id: "gguf-runtime", name: "GGUF runtime (llama.cpp)", default: true, active: true, installed: true, license_notice: null, benchmark: null },
  { id: "sample-rocm", name: "Sample ROCm runtime", default: false, active: false, installed: true, trust: "publisher",
    publisher_key: "0f".repeat(32), license_notice: "C:/Users/sample/AppData/Local/footnote/plugins/gguf-providers/sample-rocm/LICENSE.txt",
    benchmark: { hardware: "Sample GPU", os: "Linux", cold_load_ms: 900, warm_texts_per_second: 120, peak_rss_mib: 640, cosine_parity: 0.9999 } },
] };
Object.assign(fixtures.ok, pluginReads(pluginList([pluginRow()], { gguf_providers: ggufProviders }), {
  "plugins select sample-rocm": { active: "sample-rocm", changed: true },
  "plugins reset": { active: "gguf-runtime", changed: true, default_installed: true },
}));
Object.assign(fixtures.empty, pluginReads(pluginList([notInstalled()]), nothingInstalled));
// Company policy (plugins.json): the GPU add-on is forbidden with a reason; the OCR plugin is pre-approved, so asking for it
// installs it at once and the answer says so.
const OCR_PRE = { action: "pre_approve", reason: "approved by IT for the records team" };
fixtures.policy = {
  ...fixtures.ok,
  ...pluginReads(pluginList([
    notInstalled({ policy: { action: "forbid", reason: "managed laptops keep the GPU free for video calls" } }),
    ocrRow({ policy: OCR_PRE }),
  ]), {
    ...nothingInstalled,
    "plugins install gpu-vulkan": { error: "plugin gpu-vulkan is blocked by your organisation's policy: managed laptops keep the GPU free for video calls" },
    "plugins install pdf-ocr": pluginInstalled(ocrRow({ policy: OCR_PRE }), true),
    "plugins install pdf-ocr --yes": pluginInstalled(ocrRow({ policy: OCR_PRE }), true),
  }),
};
// A consented download in progress: the install never answers and `jobs` reports its bytes.
fixtures.plugin_downloading = {
  ...fixtures.empty,
  jobs: { jobs: [{ kind: "gpu.download", label: "ggml-vulkan.dll", state: "running", unit: "bytes", done: 18_400_000, total: 44_000_000 }], total: 1, hidden: 0 },
};
// The engine moved to ABI 2; the installed add-on still speaks ABI 1, so it must be upgraded before it loads again. A live
// worker still holds the file, so removing it needs a worker restart.
const ABI_ERROR = "plugin gpu-vulkan was built for plugin ABI 1 but this engine loads ABI 2; run `footnote plugins upgrade --yes`";
fixtures.plugin_abi_mismatch = {
  ...fixtures.ok,
  ...pluginReads(pluginList([pluginRow({ version: "0.18.0", required_abi_version: 2, verified: false, needs_upgrade: true,
    abi_mismatch: true, last_verified: hoursAgo(26) })], { engine_version: "0.18.0", abi_version: 2 }), {
    "plugins verify gpu-vulkan": { error: ABI_ERROR },
    "plugins verify": { verified: false, plugins: [{ id: "gpu-vulkan", verified: false, error: ABI_ERROR }] },
    "plugins upgrade": { upgraded: [], pending: [{ id: "gpu-vulkan", from: "0.17.0", to: "0.18.0", size_bytes: 44_000_000,
      source: PLUGIN_RELEASE_NEXT, command: "footnote plugins upgrade --yes" }], failed: [], up_to_date: [] },
    "plugins upgrade --yes": { upgraded: [{ id: "gpu-vulkan", to: "0.18.0", result: { id: "gpu-vulkan", path: GPU_PATH, version: "0.18.0",
      sha256: GPU_SHA, cached: false, signature_key_id: PLUGIN_KEY_ID, source: PLUGIN_RELEASE_NEXT } }], pending: [], failed: [], up_to_date: [] },
    "plugins remove gpu-vulkan": { enabled: false, removed: false, restart_required: true, live_worker_blocks_removal: true, id: "gpu-vulkan" },
  }),
};
// The file on disk no longer matches its recorded SHA-256, and a fresh download fails its signature check.
const SHA_ERROR = "plugin gpu-vulkan's SHA-256 no longer matches the one recorded at install; remove it and install it again";
fixtures.plugin_error = {
  ...fixtures.ok,
  ...pluginReads(pluginList([pluginRow({ verified: false, last_verified: hoursAgo(50) })]), {
    "plugins verify gpu-vulkan": { error: SHA_ERROR },
    "plugins verify": { verified: false, plugins: [{ id: "gpu-vulkan", verified: false, error: SHA_ERROR }] },
    "plugins install gpu-vulkan --yes": { error: "ggml-vulkan.dll: the Ed25519 signature does not verify with a pinned Footnote release key; nothing was kept" },
  }),
};

// A failed health check (#312): the last record is an error, and "Run now" fails the same way.
fixtures.health_error = {
  ...fixtures.ok,
  "memory health --last": healthLast({ handoffs: undefined, sessions: undefined, error: "open the memory database C:/Users/maya/AppData/Local/footnote/memory.db: database is locked" }),
  "memory health": { error: "open the memory database C:/Users/maya/AppData/Local/footnote/memory.db: database is locked", _delayMs: 900 },
};

// Slow Approve/Reject mock state (#59) so in-flight busy indicators and disabled controls can be inspected and captured.
fixtures.slow_approve = {
  ...fixtures.ok,
  "skills approve": { _delayMs: 1800, status: "approved" },
  "skills reject": { _delayMs: 1800, status: "rejected" },
};
