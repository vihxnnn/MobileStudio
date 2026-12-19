import type { VercelRequest, VercelResponse } from '@vercel/node';
import { device, RelayError } from '../lib/direct';
export default async function handler(req: VercelRequest,res: VercelResponse) {
  res.setHeader('Cache-Control','no-store');
  if (req.method!=='POST') {res.status(405).json({ok:false,error:'Use POST.'});return;}
  try {
    const body=typeof req.body==='string'?JSON.parse(req.body):req.body;
    if (!body || typeof body!=='object' || Array.isArray(body)) throw new RelayError(400,'Invalid body.');
    res.status(200).json(await device(req.headers.authorization,body));
  } catch(e) {res.status(e instanceof RelayError?e.status:503).json({ok:false,error:e instanceof RelayError?e.message:'Relay database unavailable.'});}
}
