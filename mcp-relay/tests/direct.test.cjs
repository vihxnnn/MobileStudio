// Real SQLite state transitions with a mock Hrana HTTP transport. No network,
// production data, or credentials are used. Node 22+ and npm install required.
const {test}=require('node:test');
const assert=require('node:assert/strict');
const {DatabaseSync}=require('node:sqlite');
const ts=require('typescript');const fs=require('node:fs');
require.extensions['.ts']=(mod,file)=>mod._compile(ts.transpileModule(fs.readFileSync(file,'utf8'),{compilerOptions:{module:ts.ModuleKind.CommonJS,target:ts.ScriptTarget.ES2022}}).outputText,file);
process.env.TURSO_DATABASE_URL='https://example.test';process.env.TURSO_AUTH_TOKEN='test';process.env.MCP_ENROLLMENT_TOKEN='e'.repeat(64);
const db=new DatabaseSync(':memory:');
global.fetch=async (_url,opt)=>{
  const {requests}=JSON.parse(opt.body);
  const results=requests.map(r=>{
    if(r.type==='close')return {type:'ok',response:{type:'close'}};
    try {
      const stmt=db.prepare(r.stmt.sql);stmt.setReturnArrays(true);
      const params=(r.stmt.args??[]).map(a=>a.type==='integer'?Number(a.value):a.type==='null'?null:a.value);
      const rows=stmt.all(...params).map(row=>row.map(v=>v===null?{type:'null'}:{type:typeof v==='number'?'integer':'text',value:String(v)}));
      return {type:'ok',response:{type:'execute',result:{rows}}};
    }catch(e){return {type:'error',error:{message:e.message}};}
  });
  return new Response(JSON.stringify({results}),{status:200});
};
const {device,dispatch,envelope,probeDatabase}=require('../lib/direct.ts');
const key='rs_'+'a'.repeat(97), secret='b'.repeat(64), worker='c'.repeat(32), auth='Bearer '+'e'.repeat(64);
const req=envelope('POST',{'mcp-session-id':'test-session','authorization':'DO NOT FORWARD'},JSON.stringify({jsonrpc:'2.0',id:1,method:'tools/list'}));
const poll=(extra={})=>device(auth,{key,secret,worker,action:'poll',claim:true,...extra});
const wait=ms=>new Promise(r=>setTimeout(r,ms));
const queued=async()=>{for(let i=0;i<100;i++){const r=await poll();if(r.job)return r.job;await wait(10);}throw Error('job not queued');};
test('authenticated durable relay, single claim, result delivery, reconnect and cancellation',async()=>{
  await probeDatabase();
  assert.equal(req.headers.authorization,undefined);
  await assert.rejects(()=>device('Bearer bad',{key,secret,worker,action:'poll'}),e=>e.status===401);
  await assert.rejects(()=>dispatch(key,req),e=>e.status===503);
  assert.equal((await poll()).job,null);
  await assert.rejects(()=>poll({secret:'d'.repeat(64)}),e=>e.status===409);
  await assert.rejects(()=>poll({worker:'f'.repeat(32)}),e=>e.status===409);
  const pending=dispatch(key,req);const job=await queued();
  assert.equal(job.request.headers['mcp-session-id'],'test-session');
  assert.equal((await poll()).job,null,'claimed jobs must never replay');
  const reply={status:200,headers:{'mcp-session-id':'new','authorization':'no'},body:'{"jsonrpc":"2.0","id":1,"result":{}}'};
  await device(auth,{key,secret,worker,action:'finish',id:job.id,reply});
  await device(auth,{key,secret,worker,action:'finish',id:job.id,reply});
  const result=await pending;assert.equal(result.status,200);assert.equal(result.headers['mcp-session-id'],'new');assert.equal(result.headers.authorization,undefined);
  assert.equal(db.prepare('SELECT count(*) AS n FROM ms_jobs_v2').get().n,0);
  const ac=new AbortController();const canceled=dispatch(key,req,ac.signal);const rejection=assert.rejects(canceled,e=>e.status===504||e.status===499);await wait(50);ac.abort();await rejection;assert.equal((await poll()).job,null);
  await device(auth,{key,secret,worker,action:'stop'});await assert.rejects(()=>dispatch(key,req),e=>e.status===503);
  assert.equal((await poll({worker:'f'.repeat(32)})).job,null);
  await assert.rejects(()=>poll(),e=>e.status===409);
});
test('bounded queue and old jobs cannot run on a replacement worker',async()=>{
  const key2='rs_'+'z'.repeat(97), old='1'.repeat(32), replacement='2'.repeat(32);
  const p=(w=old,claim=true)=>device(auth,{key:key2,secret,worker:w,action:'poll',claim});
  await p(old,false);
  const controllers=Array.from({length:4},()=>new AbortController());
  const pending=controllers.map(c=>dispatch(key2,req,c.signal));
  const rejected=pending.map(x=>assert.rejects(x,e=>e.status===504||e.status===499));
  await wait(50);
  await assert.rejects(()=>dispatch(key2,req),e=>e.status===503);
  const one=await p();assert.ok(one.job);
  await device(auth,{key:key2,secret,worker:old,action:'stop'});
  assert.equal((await p(replacement)).job,null);
  await assert.rejects(()=>p(),e=>e.status===409);
  controllers.forEach(c=>c.abort());await Promise.all(rejected);
  assert.throws(()=>envelope('POST',{},'x'.repeat(1_500_001)),e=>e.status===413);
  assert.equal(db.prepare('SELECT count(*) AS n FROM ms_jobs_v2').get().n,0);
});
