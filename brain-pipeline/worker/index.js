// brain-pipeline/worker/index.js — Buzón del Data Flywheel de Kitsune Power (Cloudflare Worker).
// Secretos: `HF_TOKEN` (obligatorio) y `FLYWHEEL_TOKEN` (recomendado). Var: `HF_DATASET_REPO`.
const ROLES = new Set(["system", "user", "assistant", "tool"]);
const MAX_BYTES = 2_000_000;
const MAX_MSG = 120_000;

const b64 = (text) => {
  const bytes = new TextEncoder().encode(text);
  let bin = "";
  for (let i = 0; i < bytes.length; i += 0x8000) bin += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  return btoa(bin);
};

function limpiar(linea) {
  try {
    const o = JSON.parse(linea);
    if (!o || !Array.isArray(o.messages) || o.messages.length < 2 || o.messages.length > 64) return null;
    const messages = [];
    for (const m of o.messages) {
      if (!m || !ROLES.has(m.role) || typeof m.content !== "string" || m.content.length > MAX_MSG) return null;
      messages.push({ role: m.role, content: m.content });
    }
    return { messages };
  } catch {
    return null;
  }
}

export default {
  async fetch(req, env) {
    if (req.method !== "POST") return new Response("Method Not Allowed", { status: 405 });
    if (env.FLYWHEEL_TOKEN && req.headers.get("authorization") !== `Bearer ${env.FLYWHEEL_TOKEN}`) {
      return new Response("Unauthorized", { status: 401 });
    }
    if (!env.HF_TOKEN || !env.HF_DATASET_REPO) return new Response("Worker mal configurado", { status: 500 });
    const raw = await req.text();
    if (raw.length > MAX_BYTES) return new Response("Payload Too Large", { status: 413 });
    const samples = raw.split(/\r?\n/).map(limpiar).filter(Boolean);
    if (!samples.length) return Response.json({ ok: false, accepted: 0 }, { status: 422 });
    const path = `inbox/${new Date().toISOString().slice(0, 10)}/${crypto.randomUUID()}.jsonl`;
    const content = samples.map((s) => JSON.stringify(s)).join("\n") + "\n";
    const ndjson = [
      { key: "header", value: { summary: `flywheel: +${samples.length} trayectorias`, description: "Aporte anónimo sanitizado por Kitsune" } },
      { key: "file", value: { content: b64(content), path, encoding: "base64" } },
    ].map((x) => JSON.stringify(x)).join("\n") + "\n";
    const r = await fetch(`https://huggingface.co/api/datasets/${env.HF_DATASET_REPO}/commit/main`, {
      method: "POST",
      headers: { authorization: `Bearer ${env.HF_TOKEN}`, "content-type": "application/x-ndjson" },
      body: ndjson,
    });
    if (!r.ok) return Response.json({ ok: false, accepted: 0, error: `hf ${r.status}`, detail: (await r.text()).slice(0, 300) }, { status: 502 });
    const j = await r.json();
    return Response.json({ ok: true, accepted: samples.length, path, commit: j.commitOid });
  },
};
