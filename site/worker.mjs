// Cookieless, IP-free aggregated page view counter for Footnote One static site.
// Only HTML and Markdown/llms page routes run through this Worker (see wrangler.jsonc run_worker_first).
// Static assets (/assets/*, images, fonts) bypass the Worker completely.

// `Referer` is set by the visitor's browser and is untrusted: only a plain http(s) URL with a short hostname is counted,
// anything else is one fixed bucket. The site's own `Referrer-Policy: no-referrer` (src/_headers) governs what leaves
// this site, not what arrives, so inbound referrers from other sites still reach this counter.
const MAX_REFERER = 2048;
const MAX_HOST = 253;
const HOST = /^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?(\.[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?)*$/;

export function referrerBucket(ref, ownHost) {
  if (!ref) return "direct";
  if (ref.length > MAX_REFERER) return "invalid";
  let parsed;
  try {
    parsed = new URL(ref);
  } catch {
    return "invalid";
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return "invalid";
  const host = parsed.hostname.toLowerCase();
  if (!host || host.length > MAX_HOST || !HOST.test(host)) return "invalid";
  return host === ownHost ? "internal" : host;
}

export default {
  async fetch(request, env, ctx) {
    const response = await env.ASSETS.fetch(request);

    if (request.method === "GET" && response.status >= 200 && response.status < 400 && env.DB) {
      const url = new URL(request.url);
      const referrerHost = referrerBucket(request.headers.get("referer"), url.hostname.toLowerCase());
      const day = new Date().toISOString().slice(0, 10);
      const country = request.cf?.country || "XX";

      ctx.waitUntil(
        env.DB.prepare(
          "INSERT INTO page_views (day, path, referrer, country, count) VALUES (?, ?, ?, ?, 1) ON CONFLICT(day, path, referrer, country) DO UPDATE SET count = count + 1"
        )
          .bind(day, url.pathname, referrerHost, country)
          .run()
          .catch(() => {})
      );
    }

    return response;
  },
};
