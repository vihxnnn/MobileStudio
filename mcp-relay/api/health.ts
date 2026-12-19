import type { VercelRequest, VercelResponse } from '@vercel/node';
import { configured, probeDatabase } from '../lib/direct';
export default async function handler(req: VercelRequest,res: VercelResponse) {
  res.setHeader('Cache-Control','no-store');
  if (req.method!=='GET' && req.method!=='HEAD') {res.status(405).end();return;}
  try {
    if (!configured()) throw new Error('missing configuration');
    if (req.query.probe==='1') await probeDatabase();
    res.status(200).json({ok:true,storage:'turso',transport:'direct-v2',localTunnel:false});
  } catch {res.status(503).json({ok:false,transport:'direct-v2',error:'Check Turso and MCP_ENROLLMENT_TOKEN environment variables.'});}
}
