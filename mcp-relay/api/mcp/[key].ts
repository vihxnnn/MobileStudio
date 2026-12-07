import type { VercelRequest, VercelResponse } from "@vercel/node";
import { getTunnel, setCorsHeaders, validateKey } from "../../lib/store";

export const config = {
  api: {
    bodyParser: false,
  },
};

async function readRawBody(req: VercelRequest): Promise<Buffer | undefined> {
  if (req.method === "GET" || req.method === "HEAD" || req.method === "OPTIONS") {
    return undefined;
  }

  // Handle cases where a runtime/test harness pre-populates req.body
  if (Buffer.isBuffer(req.body)) {
    return req.body;
  }
  if (typeof req.body === "string") {
    return Buffer.from(req.body, "utf8");
  }
  if (req.body && typeof req.body === "object") {
    return Buffer.from(JSON.stringify(req.body), "utf8");
  }

  const chunks: Buffer[] = [];
  for await (const chunk of req) {
    chunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk));
  }
  if (chunks.length === 0) {
    return undefined;
  }
  return Buffer.concat(chunks);
}

function extractJsonRpcId(rawBody?: Buffer): string | number | null {
  if (!rawBody || rawBody.length === 0) return null;
  try {
    const parsed = JSON.parse(rawBody.toString("utf8")) as { id?: unknown };
    if (typeof parsed?.id === "string" || typeof parsed?.id === "number") {
      return parsed.id;
    }
  } catch {
    // Ignore non-JSON bodies
  }
  return null;
}

function getHeaderValue(
  value: string | string[] | undefined
): string | undefined {
  if (!value) return undefined;
  return Array.isArray(value) ? value.join(", ") : value;
}

function buildUpstreamUrl(tunnelUrl: string, req: VercelRequest): string {
  const upstream = new URL(tunnelUrl);
  if (req.url) {
    const incoming = new URL(req.url, "http://localhost");
    incoming.searchParams.forEach((value, param) => {
      if (param !== "key") {
        upstream.searchParams.append(param, value);
      }
    });
  }
  return upstream.toString();
}

export default async function handler(
  req: VercelRequest,
  res: VercelResponse
): Promise<void> {
  setCorsHeaders(res);

  if (req.method === "OPTIONS") {
    res.status(204).end();
    return;
  }

  if (
    req.method !== "POST" &&
    req.method !== "GET" &&
    req.method !== "DELETE"
  ) {
    res.status(405).json({
      jsonrpc: "2.0",
      id: null,
      error: {
        code: -32600,
        message: "Method not allowed. MCP endpoint accepts POST, GET, DELETE, or OPTIONS.",
      },
    });
    return;
  }

  const rawKey = Array.isArray(req.query.key) ? req.query.key[0] : req.query.key;
  const keyCheck = validateKey(rawKey);
  if (!keyCheck.ok) {
    res.status(400).json({
      jsonrpc: "2.0",
      id: null,
      error: {
        code: -32602,
        message: `Invalid MCP key: ${keyCheck.error}`,
      },
    });
    return;
  }

  const rawBody = await readRawBody(req);
  const rpcId = extractJsonRpcId(rawBody);

  let record;
  try {
    record = await getTunnel(keyCheck.key);
  } catch (err) {
    const message = err instanceof Error ? err.message : "Relay store error.";
    res.status(500).json({
      jsonrpc: "2.0",
      id: rpcId,
      error: {
        code: -32603,
        message: `MCP relay storage error: ${message}`,
      },
    });
    return;
  }

  if (!record) {
    res.status(503).json({
      jsonrpc: "2.0",
      id: rpcId,
      error: {
        code: -32001,
        message:
          "Rustudio is offline. Open Rustudio on your Android device and toggle MCP ON to reconnect.",
      },
    });
    return;
  }

  const upstreamHeaders = new Headers();
  upstreamHeaders.set("bypass-tunnel-reminder", "true");

  const forwardHeaderNames = [
    "content-type",
    "accept",
    "mcp-session-id",
    "last-event-id",
    "mcp-protocol-version",
  ] as const;

  for (const name of forwardHeaderNames) {
    const val = getHeaderValue(req.headers[name]);
    if (val) {
      upstreamHeaders.set(name, val);
    }
  }

  const incomingAuth = getHeaderValue(req.headers.authorization);
  if (incomingAuth) {
    upstreamHeaders.set("authorization", incomingAuth);
  } else if (record.token) {
    upstreamHeaders.set("authorization", `Bearer ${record.token}`);
  }

  const targetUrl = buildUpstreamUrl(record.tunnelUrl, req);
  const controller = new AbortController();
  const onClose = () => controller.abort();
  req.on("close", onClose);

  try {
    const upstream = await fetch(targetUrl, {
      method: req.method,
      headers: upstreamHeaders,
      body: rawBody,
      redirect: "follow",
      signal: controller.signal,
    });

    const contentType = upstream.headers.get("content-type");
    const sessionId = upstream.headers.get("mcp-session-id");
    const protocolVersion = upstream.headers.get("mcp-protocol-version");
    const cacheControl = upstream.headers.get("cache-control");

    if (contentType) {
      res.setHeader("Content-Type", contentType);
    }
    if (sessionId) {
      res.setHeader("Mcp-Session-Id", sessionId);
    }
    if (protocolVersion) {
      res.setHeader("MCP-Protocol-Version", protocolVersion);
    }

    const isSse = contentType?.toLowerCase().includes("text/event-stream") ?? false;
    if (isSse) {
      res.setHeader("Cache-Control", "no-cache, no-transform");
      res.setHeader("Connection", "keep-alive");
      res.setHeader("X-Accel-Buffering", "no");
    } else if (cacheControl) {
      res.setHeader("Cache-Control", cacheControl);
    }

    res.status(upstream.status);
    res.flushHeaders?.();

    if (!upstream.body) {
      res.end();
      return;
    }

    const reader = upstream.body.getReader();
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      if (value && value.byteLength > 0) {
        res.write(Buffer.from(value));
      }
    }
    res.end();
  } catch (err) {
    if (controller.signal.aborted && res.writableEnded) {
      return;
    }
    const detail = err instanceof Error ? err.message : "Upstream tunnel unreachable.";
    if (!res.headersSent) {
      res.status(503).json({
        jsonrpc: "2.0",
        id: rpcId,
        error: {
          code: -32002,
          message: `Could not reach your Rustudio device (${detail}). Toggle MCP OFF and ON in Rustudio to refresh the tunnel.`,
        },
      });
    } else {
      res.end();
    }
  } finally {
    req.off("close", onClose);
  }
}
