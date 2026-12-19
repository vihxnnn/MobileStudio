import type { VercelRequest, VercelResponse } from '@vercel/node';
import { dispatch, envelope, RelayError } from '../../lib/direct';
import { setCorsHeaders } from '../../lib/store';
export default async function handler(req: VercelRequest,res: VercelResponse) {
  setCorsHeaders(res); res.setHeader('Cache-Control','no-store');
  if (req.method==='OPTIONS') {res.status(204).end();return;}
  if (req.method!=='POST' && req.method!=='DELETE') {res.setHeader('Allow','POST, DELETE, OPTIONS');res.status(405).end();return;}
  let id: string|number|null=null;
  const controller=new AbortController();
  const closed=()=>{if (!res.writableEnded) controller.abort();};
  res.on('close',closed);
  try {
    let body='';
    if (req.method==='POST') {
      body=Buffer.isBuffer(req.body)?req.body.toString('utf8'):typeof req.body==='string'?req.body:JSON.stringify(req.body??null);
      let rpc; try {rpc=JSON.parse(body);} catch {throw new RelayError(400,'Invalid JSON-RPC body.');}
      if (typeof rpc?.id==='number'||typeof rpc?.id==='string') id=rpc.id;
    }
    const reply=await dispatch(req.query.key,envelope(req.method,req.headers,body),controller.signal);
    if (controller.signal.aborted) return;
    for (const [name,value] of Object.entries(reply.headers)) res.setHeader(name,value);
    res.status(reply.status).end(reply.body);
  } catch(e) {
    if (!controller.signal.aborted && !res.headersSent) res.status(e instanceof RelayError?e.status:503).json({jsonrpc:'2.0',id,error:{code:-32001,message:e instanceof RelayError?e.message:'Relay database unavailable; check whether the tool executed before retrying.'}});
  } finally {res.off('close',closed);}
}
