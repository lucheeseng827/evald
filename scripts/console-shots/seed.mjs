// Seed a fresh evald data-dir with the demo the console screenshots are taken from.
//
//   node seed.mjs [base-url]          (default http://127.0.0.1:4318, or $EVALD_URL)
//
// Everything goes through evald's public HTTP API: OTLP/HTTP JSON on POST /v1/traces, scores
// on POST /v1/scores (docs/API.md). The data is fixed; only the timestamps move, relative to
// "now", so the console's "Xm ago" reads sensibly whenever the kit is run. Trace and span ids
// are derived from names, so they are the same on every run. Seed an empty store.
//
// What it writes:
//   * support-agent: three agent sessions (session.id), of one or two turns of model calls and
//     tool calls on claude-sonnet-4-5 / claude-haiku-4-5, one with a tool that failed and a
//     search repeated three times (a suspected loop);
//   * docs-rag: two RAG traces (embed -> vector search -> answer on gpt-4.1-mini);
//   * ticket-triage: single-call classification traces on gemini-2.5-flash and gpt-4o-mini,
//     and one on a local llama3.1:8b (no price: its cost reads "—");
//   * scores: eval scores (faithfulness, answer_relevance, tool_call_accuracy, exact_match),
//     human labels from a reviewer, and an end-user thumbs-up sent as an api score;
//   * two saved queries (PUT /v1/queries/{name}) for the SQL console.
import { createHash } from "node:crypto";

const BASE = (process.argv[2] || process.env.EVALD_URL || "http://127.0.0.1:4318").replace(/\/$/, "");
const TOKEN = process.env.EVALD_TOKEN || "";

const hex = (seed, bytes) => createHash("sha256").update(seed).digest("hex").slice(0, bytes * 2);
const traceId = (name) => hex("trace:" + name, 16);
const spanId = (trace, name) => hex("span:" + trace + ":" + name, 8);

const NOW_MS = Date.now();
/** Nanoseconds, as a string, for `minAgo` minutes before now plus `ms` milliseconds. */
const at = (minAgo, ms = 0) => String(BigInt(Math.round(NOW_MS - minAgo * 60_000 + ms)) * 1_000_000n);

function attr(key, value) {
  if (typeof value === "number") {
    return Number.isInteger(value) ? { key, value: { intValue: String(value) } } : { key, value: { doubleValue: value } };
  }
  if (typeof value === "boolean") return { key, value: { boolValue: value } };
  return { key, value: { stringValue: String(value) } };
}
const attrs = (o) => Object.entries(o).filter(([, v]) => v !== undefined && v !== null).map(([k, v]) => attr(k, v));

async function call(method, path, body) {
  const headers = { "Content-Type": "application/json" };
  if (TOKEN) headers.Authorization = "Bearer " + TOKEN;
  const r = await fetch(BASE + path, { method, headers, body: body === undefined ? undefined : JSON.stringify(body) });
  const text = await r.text();
  if (!r.ok) throw new Error(`${method} ${path} -> ${r.status} ${text}`);
  return text ? JSON.parse(text) : null;
}

// ---- trace builder ---------------------------------------------------------------------------
// A trace is built as a list of spans; each span is { name, start (ms offset), dur (ms), kind,
// attrs, parent, error }. `begin` is how many minutes ago the trace started.
class Trace {
  constructor(service, key, beginMinAgo) {
    this.service = service;
    this.id = traceId(key);
    this.key = key;
    this.begin = beginMinAgo;
    this.spans = [];
  }
  span(name, { at: off = 0, dur = 100, kind = 1, parent = null, error = null, ...a }) {
    const id = spanId(this.key, name + ":" + this.spans.length);
    this.spans.push({
      traceId: this.id,
      spanId: id,
      ...(parent ? { parentSpanId: parent } : {}),
      name,
      kind,
      startTimeUnixNano: at(this.begin, off),
      endTimeUnixNano: at(this.begin, off + dur),
      attributes: attrs(a),
      status: error ? { code: 2, message: error } : { code: 1 },
    });
    return id;
  }
}

async function send(traces) {
  const byService = new Map();
  for (const t of traces) {
    if (!byService.has(t.service)) byService.set(t.service, []);
    byService.get(t.service).push(...t.spans);
  }
  const resourceSpans = [...byService.entries()].map(([service, spans]) => ({
    resource: { attributes: attrs({ "service.name": service, "service.version": "2.4.1", "deployment.environment": "staging" }) },
    scopeSpans: [{ scope: { name: "demo-seed", version: "1" }, spans }],
  }));
  await call("POST", "/v1/traces", { resourceSpans });
  return [...byService.values()].reduce((n, s) => n + s.length, 0);
}

// ---- the demo --------------------------------------------------------------------------------
const SUPPORT_SYSTEM =
  "You are the support agent for Northwind Outfitters. Resolve order, shipping and refund " +
  "questions using the tools provided. Never promise a refund above the order total, and " +
  "confirm with the customer before sending any email on their behalf.";

const llmParams = (model, extra = {}) =>
  JSON.stringify({ model, temperature: 0.2, max_tokens: 1024, tool_choice: "auto", ...extra });

/** One model call inside an agent turn. */
function llm(t, parent, name, { at: off, dur, model, provider = "anthropic", input, output, inTok, outTok, cacheRead, session, user, finish = "tool_use" }) {
  return t.span(name, {
    at: off, dur, kind: 3, parent,
    "openinference.span.kind": "LLM",
    "gen_ai.operation.name": "chat",
    "gen_ai.system": provider,
    "gen_ai.request.model": model,
    "gen_ai.response.model": model,
    "gen_ai.usage.input_tokens": inTok,
    "gen_ai.usage.output_tokens": outTok,
    "gen_ai.usage.cache_read.input_tokens": cacheRead,
    "gen_ai.response.finish_reasons": finish,
    "llm.invocation_parameters": llmParams(model),
    "input.value": input,
    "output.value": output,
    "session.id": session,
    "user.id": user,
  });
}

/** One tool call inside an agent turn. */
function tool(t, parent, toolName, { at: off, dur, args, result, callId, session, user, error }) {
  return t.span("execute_tool " + toolName, {
    at: off, dur, kind: 1, parent, error,
    "openinference.span.kind": "TOOL",
    "gen_ai.operation.name": "execute_tool",
    "gen_ai.tool.name": toolName,
    "gen_ai.tool.call.id": callId,
    "gen_ai.tool.call.arguments": JSON.stringify(args),
    "output.value": result,
    "error.type": error ? "ToolError" : undefined,
    "session.id": session,
    "user.id": user,
  });
}

/** An agent turn: a root invoke_agent span; `body(trace, rootId, session, user)` adds the rest. */
function agentTurn(key, minAgo, durMs, session, user, question, body) {
  const t = new Trace("support-agent", key, minAgo);
  const root = t.span("invoke_agent support-agent", {
    at: 0, dur: durMs, kind: 2,
    "openinference.span.kind": "AGENT",
    "gen_ai.operation.name": "invoke_agent",
    "gen_ai.agent.name": "support-agent",
    "input.value": question,
    "session.id": session,
    "user.id": user,
  });
  body(t, root, session, user);
  return t;
}

function supportSessions() {
  const out = [];

  // Session 1: a late parcel, resolved with a partial refund (three turns).
  const s1 = "sess-4f1c9a72", u1 = "cust-1042";
  out.push(agentTurn("s1-t1", 52, 9_400, s1, u1, "Where is my order NW-58213? It was due on Monday.", (t, root, s, u) => {
    llm(t, root, "chat claude-sonnet-4-5", {
      at: 120, dur: 2_300, model: "claude-sonnet-4-5", inTok: 10_130, outTok: 96, cacheRead: 8_448, session: s, user: u,
      input: SUPPORT_SYSTEM + "\n\nuser: Where is my order NW-58213? It was due on Monday.",
      output: 'tool_use lookup_order {"order_id":"NW-58213"}',
    });
    tool(t, root, "lookup_order", { at: 2_480, dur: 210, callId: "toolu_01", session: s, user: u,
      args: { order_id: "NW-58213" }, result: '{"status":"shipped","carrier":"DHL","total":"84.00 USD"}' });
    tool(t, root, "get_shipping_status", { at: 2_720, dur: 640, callId: "toolu_02", session: s, user: u,
      args: { carrier: "DHL", tracking: "JD014600006281" }, result: '{"state":"delayed","eta":"Thursday","reason":"weather"}' });
    llm(t, root, "chat claude-sonnet-4-5", {
      at: 3_420, dur: 5_800, model: "claude-sonnet-4-5", inTok: 12_710, outTok: 214, cacheRead: 8_448, session: s, user: u, finish: "end_turn",
      input: SUPPORT_SYSTEM + "\n\nuser: Where is my order NW-58213? It was due on Monday.\n\n" +
        "tool_result lookup_order: {\"status\":\"shipped\",\"carrier\":\"DHL\",\"total\":\"84.00 USD\"}\n" +
        "tool_result get_shipping_status: {\"state\":\"delayed\",\"eta\":\"Thursday\",\"reason\":\"weather\"}",
      output: "Your order NW-58213 shipped with DHL and is delayed by weather; the new delivery estimate is Thursday. Would you like me to keep an eye on it, or look at a refund of the shipping charge?",
    });
  }));
  out.push(agentTurn("s1-t2", 49, 7_100, s1, u1, "Yes please, refund the shipping. It was $9.", (t, root, s, u) => {
    llm(t, root, "chat claude-sonnet-4-5", {
      at: 90, dur: 2_100, model: "claude-sonnet-4-5", inTok: 14_320, outTok: 88, cacheRead: 11_264, session: s, user: u,
      input: "user: Yes please, refund the shipping. It was $9.",
      output: 'tool_use issue_refund {"order_id":"NW-58213","amount":"9.00","reason":"carrier delay"}',
    });
    tool(t, root, "issue_refund", { at: 2_240, dur: 880, callId: "toolu_03", session: s, user: u,
      args: { order_id: "NW-58213", amount: "9.00", reason: "carrier delay" }, result: '{"refund_id":"rf_7Q2","state":"approved"}' });
    llm(t, root, "chat claude-haiku-4-5", {
      at: 3_180, dur: 3_700, model: "claude-haiku-4-5", inTok: 6_710, outTok: 142, session: s, user: u, finish: "end_turn",
      input: "Summarise the refund for the customer in two sentences.",
      output: "Done: $9.00 shipping refunded to your original payment method (ref rf_7Q2). It will show within 3-5 business days.",
    });
  }));

  // Session 2: a return question answered from the knowledge base (two turns).
  const s2 = "sess-9b2e0d14", u2 = "cust-2177";
  out.push(agentTurn("s2-t1", 31, 8_200, s2, u2, "Can I return hiking boots I've worn once?", (t, root, s, u) => {
    llm(t, root, "chat claude-sonnet-4-5", {
      at: 100, dur: 1_900, model: "claude-sonnet-4-5", inTok: 9_850, outTok: 74, cacheRead: 8_448, session: s, user: u,
      input: SUPPORT_SYSTEM + "\n\nuser: Can I return hiking boots I've worn once?",
      output: 'tool_use search_kb {"query":"return policy worn footwear"}',
    });
    tool(t, root, "search_kb", { at: 2_060, dur: 420, callId: "toolu_11", session: s, user: u,
      args: { query: "return policy worn footwear" }, result: "Footwear may be returned within 30 days if worn indoors only..." });
    llm(t, root, "chat claude-sonnet-4-5", {
      at: 2_540, dur: 5_500, model: "claude-sonnet-4-5", inTok: 13_500, outTok: 188, cacheRead: 8_448, session: s, user: u, finish: "end_turn",
      input: "tool_result search_kb: Footwear may be returned within 30 days if worn indoors only.",
      output: "Boots can come back within 30 days if they've only been worn indoors. If they've been worn on a trail, our 1-year trail guarantee covers defects instead. Shall I start a return?",
    });
  }));
  out.push(agentTurn("s2-t2", 27, 4_600, s2, u2, "They were worn outside. Never mind, thanks!", (t, root, s, u) => {
    llm(t, root, "chat claude-haiku-4-5", {
      at: 80, dur: 4_400, model: "claude-haiku-4-5", inTok: 7_710, outTok: 61, session: s, user: u, finish: "end_turn",
      input: "user: They were worn outside. Never mind, thanks!",
      output: "No problem. If anything goes wrong with them in the first year, the trail guarantee has you covered.",
    });
  }));

  // Session 3: a warranty claim where the agent searched the same thing three times and a tool
  // failed — the session the Sessions view flags.
  const s3 = "sess-c37d5e88", u3 = "cust-3310";
  out.push(agentTurn("s3-t1", 14, 15_800, s3, u3, "My tent pole snapped on the second trip. Warranty?", (t, root, s, u) => {
    llm(t, root, "chat claude-sonnet-4-5", {
      at: 110, dur: 2_000, model: "claude-sonnet-4-5", inTok: 9_970, outTok: 70, cacheRead: 8_448, session: s, user: u,
      input: SUPPORT_SYSTEM + "\n\nuser: My tent pole snapped on the second trip. Warranty?",
      output: 'tool_use search_kb {"query":"tent pole warranty"}',
    });
    for (let i = 0; i < 3; i++) {
      tool(t, root, "search_kb", { at: 2_200 + i * 2_300, dur: 380, callId: `toolu_2${i}`, session: s, user: u,
        args: { query: "tent pole warranty" }, result: "No matching article." });
      if (i < 2) {
        llm(t, root, "chat claude-sonnet-4-5", {
          at: 2_620 + i * 2_300, dur: 1_800, model: "claude-sonnet-4-5", inTok: 11_060 + i * 900, outTok: 58, cacheRead: 8_448, session: s, user: u,
          input: "tool_result search_kb: No matching article.",
          output: 'tool_use search_kb {"query":"tent pole warranty"}',
        });
      }
    }
    tool(t, root, "create_ticket", { at: 9_300, dur: 1_200, callId: "toolu_24", session: s, user: u,
      args: { queue: "warranty", product: "Ridgeline 2P tent", summary: "pole snapped" }, result: "503 Service Unavailable",
      error: "ticketing API returned 503" });
    llm(t, root, "chat claude-sonnet-4-5", {
      at: 10_600, dur: 5_000, model: "claude-sonnet-4-5", inTok: 14_520, outTok: 176, cacheRead: 8_448, session: s, user: u, finish: "end_turn",
      input: "tool_result create_ticket: error 503.",
      output: "I'm sorry, I couldn't open the warranty ticket just now. Tent poles are covered for two years; please reply with a photo of the break and I'll pass it to the warranty team as soon as the system is back.",
    });
  }));
  return out;
}

function ragTraces() {
  const out = [];
  const qs = [
    { key: "rag-1", min: 22, user: "staff-ana", q: "What is the battery life of the Summit headlamp on the high setting?",
      docs: ["summit-headlamp/spec.md#battery", "summit-headlamp/faq.md#modes"],
      a: "On high (400 lm) the Summit headlamp runs for about 4.5 hours on a full charge; on low it lasts up to 60 hours." },
    { key: "rag-2", min: 6, user: "staff-raj", q: "Which of our sleeping bags are rated below -10 °C, and do any of them come in a long size?",
      docs: ["sleep/arete-minus15.md", "sleep/arete-minus15.md#sizes", "sleep/comparison-table.md"],
      a: "Only the Arete -15 is rated below -10 °C (comfort -9, limit -15). It comes in regular and long; the long fits sleepers up to 198 cm." },
  ];
  for (const { key, min, user, q, docs, a } of qs) {
    const t = new Trace("docs-rag", key, min);
    const root = t.span("rag.answer", { at: 0, dur: 3_900, kind: 2, "openinference.span.kind": "CHAIN", "input.value": q, "output.value": a, "user.id": user });
    t.span("embeddings text-embedding-3-small", {
      at: 20, dur: 160, kind: 3, parent: root, "openinference.span.kind": "EMBEDDING", "gen_ai.operation.name": "embeddings",
      "gen_ai.system": "openai", "gen_ai.request.model": "text-embedding-3-small", "gen_ai.usage.input_tokens": 24, "gen_ai.usage.total_tokens": 24, "user.id": user,
    });
    t.span("vector.search", {
      at: 200, dur: 85, kind: 1, parent: root, "openinference.span.kind": "RETRIEVER", "db.system": "qdrant",
      "retrieval.top_k": 4, "retrieval.documents": docs.join(", "), "user.id": user,
    });
    t.span("chat gpt-4.1-mini", {
      at: 300, dur: 3_550, kind: 3, parent: root, "openinference.span.kind": "LLM", "gen_ai.operation.name": "chat",
      "gen_ai.system": "openai", "gen_ai.request.model": "gpt-4.1-mini", "gen_ai.usage.input_tokens": 6_840,
      "gen_ai.usage.output_tokens": 112, "llm.invocation_parameters": llmParams("gpt-4.1-mini", { tool_choice: "none" }),
      "input.value": "Answer from the context only.\n\ncontext: " + docs.join("; ") + "\n\nquestion: " + q,
      "output.value": a, "user.id": user,
    });
    out.push(t);
  }
  return out;
}

const TRIAGE = [
  { min: 44, model: "gemini-2.5-flash", provider: "gcp.gemini", in: 2_448, out: 9, label: "shipping", text: "Package says delivered but nothing at my door." },
  { min: 38, model: "gemini-2.5-flash", provider: "gcp.gemini", in: 2_352, out: 8, label: "billing", text: "I was charged twice for the same order." },
  { min: 33, model: "gpt-4o-mini", provider: "openai", in: 2_560, out: 9, label: "returns", text: "How do I send back a jacket that doesn't fit?" },
  { min: 19, model: "gemini-2.5-flash", provider: "gcp.gemini", in: 2_404, out: 8, label: "shipping", text: "Can you ship to a PO box in Alaska?", expected: "shipping" },
  { min: 11, model: "llama3.1:8b", provider: "ollama", in: 2_620, out: 11, label: "product", text: "Is the Ridgeline tent waterproof without the fly?" },
  { min: 3, model: "gpt-4o-mini", provider: "openai", in: 2_508, out: 8, label: "billing", text: "My promo code was not applied at checkout.", expected: "billing" },
];

function triageTraces() {
  return TRIAGE.map((c, i) => {
    const t = new Trace("ticket-triage", "triage-" + i, c.min);
    c.trace = t.id;
    c.span = t.span("chat " + c.model, {
      at: 0, dur: 450 + i * 70, kind: 3, "openinference.span.kind": "LLM", "gen_ai.operation.name": "chat",
      "gen_ai.system": c.provider, "gen_ai.request.model": c.model, "gen_ai.usage.input_tokens": c.in,
      "gen_ai.usage.output_tokens": c.out, "input.value": "Classify the ticket as one of: shipping, billing, returns, product.\n\nticket: " + c.text,
      "output.value": c.label,
    });
    return t;
  });
}

// ---- scores ----------------------------------------------------------------------------------
function scores(support, rag, triage) {
  const ts = (minAgo) => Number(BigInt(at(minAgo)));
  const lastLlm = (t) => [...t.spans].reverse().find((s) => s.attributes.some((a) => a.key === "openinference.span.kind" && a.value.stringValue === "LLM"));
  const out = [];
  const add = (o) => out.push({ id: hex("score:" + JSON.stringify([o.name, o.span_id || o.trace_id || o.session_id, o.reviewer || ""]), 16), ...o });

  // RAG: faithfulness + answer relevance on the answering call, from an eval run.
  const ragVals = [[0.94, 0.91], [0.62, 0.88]];
  rag.forEach((t, i) => {
    const llmSpan = lastLlm(t);
    add({ span_id: llmSpan.spanId, trace_id: t.id, name: "faithfulness", value: ragVals[i][0], source: "eval", config_id: "rag-judge@v3",
      comment: i === 1 ? "The comfort rating (-9 °C) is not in the retrieved context." : undefined, ts_unix_nano: ts(t.begin - 1) });
    add({ span_id: llmSpan.spanId, trace_id: t.id, name: "answer_relevance", value: ragVals[i][1], source: "eval", config_id: "rag-judge@v3", ts_unix_nano: ts(t.begin - 1) });
  });

  // Support agent: tool-call accuracy per turn; a reviewer's human label on two answers.
  const tca = [1.0, 1.0, 0.75, 1.0, 0.4];
  support.forEach((t, i) => add({ trace_id: t.id, name: "tool_call_accuracy", value: tca[i], source: "eval", config_id: "agent-trajectory@v1", ts_unix_nano: ts(t.begin - 2) }));
  add({ span_id: lastLlm(support[0]).spanId, trace_id: support[0].id, name: "helpful", value: "pass", data_type: "categorical", source: "human", reviewer: "maya", ts_unix_nano: ts(8) });
  add({ span_id: lastLlm(support[4]).spanId, trace_id: support[4].id, name: "helpful", value: "fail", data_type: "categorical", source: "human", reviewer: "maya",
    comment: "Searched the same query three times before giving up.", ts_unix_nano: ts(7) });
  add({ session_id: "sess-4f1c9a72", name: "user_thumbs_up", value: true, data_type: "boolean", source: "api", ts_unix_nano: ts(46) });

  // Triage: exact match against the label a person filed the ticket under.
  const truth = ["shipping", "billing", "returns", "shipping", "returns", "billing"];
  triage.forEach((t, i) => add({ span_id: TRIAGE[i].span, trace_id: t.id, name: "exact_match", value: TRIAGE[i].label === truth[i] ? 1 : 0, source: "eval", config_id: "triage-labels@2026-11", ts_unix_nano: ts(TRIAGE[i].min - 1) }));
  return out;
}

// ---- main ------------------------------------------------------------------------------------
const meta = await call("GET", "/v1/meta");
const support = supportSessions();
const rag = ragTraces();
const triage = triageTraces();
const spans = await send([...support, ...rag, ...triage]);
const sc = scores(support, rag, triage).map((s) => Object.fromEntries(Object.entries(s).filter(([, v]) => v !== undefined)));
const stored = await call("POST", "/v1/scores", sc);
const SAVED = {
  "cost-by-service": "SELECT service_name, COUNT(*) AS spans, SUM(total_tokens) AS tokens, SUM(cost_usd) AS cost_usd\nFROM spans GROUP BY service_name ORDER BY cost_usd DESC NULLS LAST",
  "scores-by-model": "SELECT s.model, sc.name, ROUND(AVG(sc.num_value), 2) AS mean, COUNT(*) AS n\nFROM spans s JOIN scores sc ON sc.target_id = s.span_id\nWHERE sc.num_value IS NOT NULL\nGROUP BY s.model, sc.name ORDER BY s.model, sc.name",
};
for (const [name, sql] of Object.entries(SAVED)) await call("PUT", "/v1/queries/" + name, { sql });
console.log(`seeded evald ${meta.version} at ${BASE}: ${spans} spans in ${support.length + rag.length + triage.length} traces, ${stored.ids.length} scores, ${Object.keys(SAVED).length} saved queries`);
