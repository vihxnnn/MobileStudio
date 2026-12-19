import type { VercelRequest, VercelResponse } from "@vercel/node";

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
