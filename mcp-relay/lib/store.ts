import type { VercelRequest, VercelResponse } from "@vercel/node";

export interface TunnelRecord {
  tunnelUrl: string;
  token?: string;
  updatedAt: number;
}

export const TTL_SECONDS = 86_400; // 24 hours
const REDIS_PREFIX = "rustudio:mcp:";
const KEY_REGEX = /^[A-Za-z0-9_-]{32,128}$/;

// Persist fallback Map across warm serverless invocations / dev reloads.
const globalForStore = globalThis as typeof globalThis & {
  __rustudioMcpMemoryStore?: Map<string, TunnelRecord>;
};

const memoryStore: Map<string, TunnelRecord> =
  globalForStore.__rustudioMcpMemoryStore ?? new Map<string, TunnelRecord>();
globalForStore.__rustudioMcpMemoryStore = memoryStore;

function getUpstashConfig(): { url: string; token: string } | null {
  const url = (process.env.UPSTASH_REDIS_REST_URL || process.env.KV_REST_API_URL)?.trim();
  const token = (process.env.UPSTASH_REDIS_REST_TOKEN || process.env.KV_REST_API_TOKEN)?.trim();
  if (!url || !token) {
    return null;
  }
  return { url: url.replace(/\/+$/, ""), token };
}

export function isUsingUpstash(): boolean {
  return getUpstashConfig() !== null;
}

async function upstashCommand<T = unknown>(
  command: (string | number)[]
): Promise<T> {
  const cfg = getUpstashConfig();
  if (!cfg) {
    throw new Error("Upstash Redis environment variables are not configured");
  }

  const response = await fetch(cfg.url, {
    method: "POST",
    headers: {
      Authorization: `Bearer ${cfg.token}`,
      "Content-Type": "application/json",
    },
    body: JSON.stringify(command),
  });

  if (!response.ok) {
    const text = await response.text().catch(() => "");
    throw new Error(
      `Upstash REST error (${response.status}): ${text.slice(0, 200)}`
    );
  }

  const data = (await response.json()) as { result?: T; error?: string };
  if (data.error) {
    throw new Error(`Upstash command failed: ${data.error}`);
  }
  return data.result as T;
}

export function validateKey(key: unknown): { ok: true; key: string } | { ok: false; error: string } {
  if (typeof key !== "string") {
    return { ok: false, error: "key must be a string." };
  }
  const trimmed = key.trim();
  if (!KEY_REGEX.test(trimmed)) {
    return {
      ok: false,
      error:
        "key must be 32-128 URL-safe characters (letters, digits, '_' or '-').",
    };
  }
  return { ok: true, key: trimmed };
}

function isPrivateOrReservedIpv4(octets: number[]): boolean {
  const [a, b] = octets;
  if (a === 0) return true; // 0.0.0.0/8
  if (a === 10) return true; // 10.0.0.0/8
  if (a === 100 && b >= 64 && b <= 127) return true; // 100.64.0.0/10 (CGNAT)
  if (a === 127) return true; // 127.0.0.0/8 (loopback)
  if (a === 169 && b === 254) return true; // 169.254.0.0/16 (link-local / metadata)
  if (a === 172 && b >= 16 && b <= 31) return true; // 172.16.0.0/12
  if (a === 192 && b === 0 && octets[2] === 0) return true; // 192.0.0.0/24
  if (a === 192 && b === 0 && octets[2] === 2) return true; // 192.0.2.0/24
  if (a === 192 && b === 168) return true; // 192.168.0.0/16
  if (a === 198 && (b === 18 || b === 19)) return true; // 198.18.0.0/15
  if (a >= 224) return true; // multicast & reserved (224.0.0.0/4, 240.0.0.0/4)
  return false;
}

function isBlockedHost(hostname: string): boolean {
  const normalized = hostname.toLowerCase().replace(/\.$/, "");
  if (!normalized) return true;

  // Reject localhost and internal DNS suffixes
  if (
    normalized === "localhost" ||
    normalized.endsWith(".localhost") ||
    normalized.endsWith(".local") ||
    normalized.endsWith(".internal") ||
    normalized.endsWith(".home.arpa")
  ) {
    return true;
  }

  // IPv6 literal (URL.hostname wraps IPv6 in brackets in Node)
  if (normalized.startsWith("[") && normalized.endsWith("]")) {
    const ipv6 = normalized.slice(1, -1);
    if (
      ipv6 === "::1" ||
      ipv6 === "::" ||
      ipv6.startsWith("fc") ||
      ipv6.startsWith("fd") ||
      ipv6.startsWith("fe8") ||
      ipv6.startsWith("fe9") ||
      ipv6.startsWith("fea") ||
      ipv6.startsWith("feb") ||
      ipv6.startsWith("ff") ||
      ipv6.startsWith("::ffff:") ||
      ipv6.startsWith("0:0:0:0:0:ffff:")
    ) {
      return true;
    }
    return false;
  }

  // Dotted IPv4 literal
  const ipv4Match = normalized.match(/^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/);
  if (ipv4Match) {
    const octets = ipv4Match.slice(1).map((part) => Number(part));
    if (octets.some((n) => n < 0 || n > 255)) return true;
    return isPrivateOrReservedIpv4(octets);
  }

  // Reject numeric-only / hex / octal IP shorthand or single-label internal hostnames
  if (/^(0x[0-9a-f]+|\d+)$/i.test(normalized) || !normalized.includes(".")) {
    return true;
  }

  return false;
}

export function validateTunnelUrl(
  rawUrl: unknown
): { ok: true; tunnelUrl: string } | { ok: false; error: string } {
  if (typeof rawUrl !== "string") {
    return { ok: false, error: "tunnelUrl must be a string." };
  }
  const trimmed = rawUrl.trim();
  if (!trimmed || trimmed.length > 2048) {
    return { ok: false, error: "tunnelUrl must be a non-empty HTTPS URL." };
  }

  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return { ok: false, error: "tunnelUrl is not a valid URL." };
  }

  if (parsed.protocol !== "https:") {
    return { ok: false, error: "tunnelUrl must use the https:// protocol." };
  }

  if (parsed.username || parsed.password) {
    return { ok: false, error: "tunnelUrl must not include embedded credentials." };
  }

  if (isBlockedHost(parsed.hostname)) {
    return {
      ok: false,
      error: "tunnelUrl cannot target localhost, private, or internal network addresses.",
    };
  }

  return { ok: true, tunnelUrl: parsed.toString() };
}

export async function saveTunnel(
  key: string,
  record: TunnelRecord
): Promise<void> {
  if (isUsingUpstash()) {
    await upstashCommand([
      "SETEX",
      `${REDIS_PREFIX}${key}`,
      TTL_SECONDS,
      JSON.stringify(record),
    ]);
    return;
  }

  memoryStore.set(key, record);
}

export async function getTunnel(key: string): Promise<TunnelRecord | null> {
  if (isUsingUpstash()) {
    const raw = await upstashCommand<string | null>([
      "GET",
      `${REDIS_PREFIX}${key}`,
    ]);
    if (!raw) return null;
    try {
      const parsed = JSON.parse(raw) as TunnelRecord;
      if (typeof parsed?.tunnelUrl === "string") {
        return parsed;
      }
      return null;
    } catch {
      return null;
    }
  }

  const record = memoryStore.get(key);
  if (!record) return null;
  if (Date.now() - record.updatedAt > TTL_SECONDS * 1000) {
    memoryStore.delete(key);
    return null;
  }
  return record;
}

export async function deleteTunnel(key: string): Promise<boolean> {
  if (isUsingUpstash()) {
    const deleted = await upstashCommand<number>([
      "DEL",
      `${REDIS_PREFIX}${key}`,
    ]);
    return Number(deleted) > 0;
  }

  return memoryStore.delete(key);
}

export function setCorsHeaders(res: VercelResponse): void {
  res.setHeader("Access-Control-Allow-Origin", "*");
  res.setHeader("Access-Control-Allow-Methods", "GET, POST, DELETE, OPTIONS");
  res.setHeader(
    "Access-Control-Allow-Headers",
    "Content-Type, Authorization, Accept, Mcp-Session-Id, Last-Event-ID, MCP-Protocol-Version"
  );
  res.setHeader(
    "Access-Control-Expose-Headers",
    "Mcp-Session-Id, Content-Type, MCP-Protocol-Version"
  );
}

export function getBaseUrl(req: VercelRequest): string {
  const protoHeader = req.headers["x-forwarded-proto"];
  const proto =
    (Array.isArray(protoHeader) ? protoHeader[0] : protoHeader)
      ?.split(",")[0]
      ?.trim() || "https";
  const hostHeader = req.headers["x-forwarded-host"] ?? req.headers.host;
  const host =
    (Array.isArray(hostHeader) ? hostHeader[0] : hostHeader)
      ?.split(",")[0]
      ?.trim() || "localhost:3000";
  return `${proto}://${host}`;
}
