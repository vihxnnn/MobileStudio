// Outbound-only MCP relay. All ownership and job transitions are durable SQL
// operations; no warm-instance memory queue, upstream URL or proxy is trusted.
import { createHash, randomUUID, timingSafeEqual } from 'node:crypto';

const LEASE_MS = 30_000;
const WAIT_MS = 45_000;
const RETAIN_MS = 120_000;
const MAX_PAYLOAD = 1_500_000;
const MAX_PENDING = 4;
const schema = [
  `CREATE TABLE IF NOT EXISTS ms_devices_v2 (k TEXT PRIMARY KEY, secret TEXT NOT NULL, worker TEXT NOT NULL, lease INTEGER NOT NULL)`,
  `CREATE TABLE IF NOT EXISTS ms_jobs_v2 (id TEXT PRIMARY KEY, k TEXT NOT NULL, worker TEXT NOT NULL, state TEXT NOT NULL, request TEXT NOT NULL, response TEXT, deadline INTEGER NOT NULL, expires INTEGER NOT NULL)`,
  `CREATE INDEX IF NOT EXISTS ms_jobs_v2_queue ON ms_jobs_v2(k,worker,state,deadline)`,
  `CREATE INDEX IF NOT EXISTS ms_jobs_v2_expiry ON ms_jobs_v2(expires)`,
];
let ready: Promise<void> | undefined;
type Arg = string | number | null;
type Cell = {type: string; value?: string};
const hash = (s: string) => createHash('sha256').update(s).digest('hex');
const codeOk = (s: unknown): s is string => typeof s === 'string' && /^rs_[A-Za-z0-9]{97}$/.test(s);
const secretOk = (s: unknown): s is string => typeof s === 'string' && /^[A-Za-z0-9_-]{32,128}$/.test(s);
const workerOk = (s: unknown): s is string => typeof s === 'string' && /^[a-f0-9]{32}$/.test(s);
const idOk = (s: unknown): s is string => typeof s === 'string' && /^[a-f0-9-]{36}$/.test(s);
export class RelayError extends Error { constructor(public status: number, message: string) { super(message); } }
export function configured() { return !!(process.env.TURSO_DATABASE_URL && process.env.TURSO_AUTH_TOKEN && (process.env.MCP_ENROLLMENT_TOKEN?.length ?? 0) >= 32); }
function enrollmentOk(auth: unknown) {
  const expected = process.env.MCP_ENROLLMENT_TOKEN;
  return !!expected && expected.length >= 32 && typeof auth === 'string' && auth.startsWith('Bearer ') && timingSafeEqual(Buffer.from(hash(auth.slice(7)), 'hex'), Buffer.from(hash(expected), 'hex'));
}
async function execute(sql: string, args: Arg[] = []): Promise<Cell[][]> {
  const url = process.env.TURSO_DATABASE_URL, token = process.env.TURSO_AUTH_TOKEN;
  if (!url || !token) throw new RelayError(503, 'Configure TURSO_DATABASE_URL and TURSO_AUTH_TOKEN.');
  const base = url.replace(/^(libsql|turso):\/\//i, 'https://').replace(/\/+$/, '');
  if (!base.startsWith('https://')) throw new RelayError(503, 'Turso must use HTTPS.');
  const res = await fetch(`${base}/v2/pipeline`, {method:'POST', redirect:'error', signal: AbortSignal.timeout(5000), headers:{Authorization:`Bearer ${token}`, 'Content-Type':'application/json'}, body:JSON.stringify({requests:[{type:'execute',stmt:{sql,args:args.map(value => value===null ? {type:'null'} : typeof value==='number' ? {type:'integer',value:String(value)} : {type:'text',value})}},{type:'close'}]})});
  if (!res.ok) throw new RelayError(503, `Database HTTP ${res.status}.`);
  const data = await res.json() as {results?: {type:string; response?: {result?: {rows?: Cell[][]}}}[]};
  const item = data.results?.[0];
  if (item?.type !== 'ok' || !item.response?.result) throw new RelayError(503, 'Database operation failed.');
  return item.response.result.rows ?? [];
}
export async function ensureSchema() {
  if (!configured()) throw new RelayError(503, 'Set TURSO_DATABASE_URL, TURSO_AUTH_TOKEN and MCP_ENROLLMENT_TOKEN (32+ characters).');
  if (!ready) ready = (async()=>{for (const s of schema) await execute(s);})().catch(e=>{ready=undefined;throw e;});
  await ready;
}
export async function probeDatabase() { await ensureSchema(); await execute("SELECT 1"); }
export type Envelope = {method: 'POST'|'DELETE'; headers: Record<string,string>; body: string};
export type Reply = {status:number; headers:Record<string,string>; body:string};
const headerNames = new Set(['content-type','accept','mcp-session-id','mcp-protocol-version','last-event-id']);
const replyNames = new Set(['content-type','mcp-session-id','mcp-protocol-version','allow']);
function headersOnly(input: unknown, allowed: Set<string>) {
  const out: Record<string,string> = {};
  if (input && typeof input==='object') for (const [k,v] of Object.entries(input)) {
    const name=k.toLowerCase(); if (allowed.has(name) && typeof v==='string' && v.length<=4096 && /^[\x20-\x7e]*$/.test(v)) out[name]=v;
  }
  return out;
}
export function envelope(method: 'POST'|'DELETE', headers: unknown, body: string): Envelope {
  const result={method,headers:headersOnly(headers,headerNames),body};
  if (Buffer.byteLength(JSON.stringify(result))>MAX_PAYLOAD) throw new RelayError(413,'MCP request exceeds relay payload limit.');
  return result;
}
export async function device(auth: unknown, input: Record<string,unknown>) {
  if (!enrollmentOk(auth)) throw new RelayError(401,'Invalid relay enrollment token.');
  if (!codeOk(input.key) || !secretOk(input.secret) || !workerOk(input.worker)) throw new RelayError(400,'Invalid device credentials.');
  await ensureSchema();
  const k=hash(input.key), secret=hash(input.secret), worker=input.worker, now=Date.now();
  if (input.action==='stop') {
    await execute('UPDATE ms_devices_v2 SET lease=0 WHERE k=? AND secret=? AND worker=?',[k,secret,worker]);
    return {ok:true};
  }
  if (input.action==='finish') {
    if (!idOk(input.id) || !input.reply || typeof input.reply!=='object') throw new RelayError(400,'Invalid job reply.');
    const r=input.reply as Partial<Reply>;
    if (!Number.isInteger(r.status) || r.status!<200 || r.status!>599 || typeof r.body!=='string') throw new RelayError(400,'Invalid job reply.');
    const response=JSON.stringify({status:r.status, headers:headersOnly(r.headers,replyNames), body:r.body});
    if (Buffer.byteLength(response)>MAX_PAYLOAD) throw new RelayError(413,'MCP reply exceeds relay payload limit.');
    // A duplicate result submission is safe; a claimed request is never requeued.
    await execute(`UPDATE ms_jobs_v2 SET state='done', response=?, request='' WHERE id=? AND k=? AND worker=? AND state='claimed' AND expires>? AND EXISTS (SELECT 1 FROM ms_devices_v2 WHERE k=? AND secret=?)`,[response,input.id,k,worker,now,k,secret]);
    return {ok:true};
  }
  if (input.action!=='poll') throw new RelayError(400,'Unknown device action.');
  const rows=await execute(`INSERT INTO ms_devices_v2(k,secret,worker,lease) VALUES (?,?,?,?) ON CONFLICT(k) DO UPDATE SET worker=excluded.worker,lease=excluded.lease WHERE ms_devices_v2.secret=excluded.secret AND (ms_devices_v2.worker=excluded.worker OR ms_devices_v2.lease<=?) RETURNING worker`,[k,secret,worker,now+LEASE_MS,now]);
  if (!rows.length) throw new RelayError(409,'Device code is bound to another device or still has an active worker. Wait for its lease or regenerate the Connect Code.');
  // Every poll removes a bounded number of expired records, including abandoned jobs.
  // Do not clean every idle poll: use a deterministic time bucket per worker.
  if (input.cleanup===true) await execute('DELETE FROM ms_jobs_v2 WHERE id IN (SELECT id FROM ms_jobs_v2 WHERE expires<=? LIMIT 256)',[now]);
  if (input.claim!==true) return {ok:true,job:null};
  // Atomic claim, including lease ownership check. A lost claim reply does NOT replay work.
  const job=await execute(`UPDATE ms_jobs_v2 SET state='claimed' WHERE id=(SELECT id FROM ms_jobs_v2 WHERE k=? AND worker=? AND state='queued' AND deadline>? ORDER BY deadline,id LIMIT 1) AND state='queued' AND EXISTS (SELECT 1 FROM ms_devices_v2 WHERE k=? AND secret=? AND worker=? AND lease>?) RETURNING id,request,deadline`,[k,worker,Date.now()+1000,k,secret,worker,Date.now()]);
  if (!job.length) return {ok:true,job:null};
  return {ok:true,job:{id:job[0][0].value, request:JSON.parse(job[0][1].value!), remainingMs:Math.max(0,Number(job[0][2].value)-Date.now())}};
}
export async function dispatch(key: unknown, request: Envelope, signal?: AbortSignal): Promise<Reply> {
  if (!codeOk(key)) throw new RelayError(400,'Invalid Connect Code.');
  const deadline=Date.now()+WAIT_MS;
  await ensureSchema();
  const k=hash(key), id=randomUUID(), now=Date.now();
  if (signal?.aborted || now>=deadline) throw new RelayError(499,"Caller disconnected.");
  const payload=JSON.stringify(request);
  if (Buffer.byteLength(payload)>MAX_PAYLOAD) throw new RelayError(413,'MCP request exceeds relay payload limit.');
  const rows=await execute(`INSERT INTO ms_jobs_v2(id,k,worker,state,request,deadline,expires) SELECT ?,k,worker,'queued',?,?,? FROM ms_devices_v2 d WHERE k=? AND lease>? AND (SELECT count(*) FROM ms_jobs_v2 j WHERE j.k=d.k AND j.worker=d.worker AND j.state IN ('queued','claimed') AND j.deadline>?)<? RETURNING id`,[id,payload,deadline,deadline+RETAIN_MS,k,now,now,MAX_PENDING]);
  if (!rows.length) throw new RelayError(503,'MobileStudio is offline or its relay queue is full.');
  try {
    while (!signal?.aborted && Date.now()<deadline) {
      const found=await execute('SELECT state,response FROM ms_jobs_v2 WHERE k=? AND id=?',[k,id]);
      if (found[0]?.[0]?.value==='done') {
        const response=JSON.parse(found[0][1].value!) as Reply;
        return response;
      }
      // Fast result pickup for short calls, then fall back to a cheaper cadence.
      await new Promise(resolve=>setTimeout(resolve, Date.now() - now < 5000 ? 250 : 1000));
    }
    throw new RelayError(504,'Relay deadline exceeded. The tool may already have executed; inspect the place before retrying.');
  } finally {
    // Delete the payload on completion/cancellation. Claimed operations may
    // already be executing locally; deletion does not cancel or replay them.
    await execute('DELETE FROM ms_jobs_v2 WHERE k=? AND id=?',[k,id]).catch(()=>undefined);
  }
}
