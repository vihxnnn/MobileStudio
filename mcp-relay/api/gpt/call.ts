import type { VercelRequest, VercelResponse } from '@vercel/node';
import { dispatch, envelope, RelayError } from '../../lib/direct';
import { setCorsHeaders } from '../../lib/store';
// The local server supports stateless tools/list and tools/call, so the GPT
// wrapper uses the same queue without wasting two additional device roundtrips.
export default async function handler(req: VercelRequest,res: VercelResponse) {
  setCorsHeaders(res);res.setHeader('Cache-Control','no-store');
  if(req.method==='OPTIONS'){res.status(204).end();return;}
  if(req.method!=='POST'){res.status(405).json({ok:false,error:'Use POST.'});return;}
  const controller=new AbortController();const closed=()=>{if(!res.writableEnded)controller.abort();};res.on('close',closed);
  try {
    const b=typeof req.body==='string'?JSON.parse(req.body):req.body??{};
    const action=b.action??(req.url?.includes('/api/gpt/tools')?'list_tools':undefined);
    let message;
    if(action==='list_tools')message={jsonrpc:'2.0',id:1,method:'tools/list',params:{}};
    else if(action==='call_tool' && typeof b.toolName==='string' && b.toolName.trim() && (b.arguments===undefined||(b.arguments&&typeof b.arguments==='object'&&!Array.isArray(b.arguments))))message={jsonrpc:'2.0',id:1,method:'tools/call',params:{name:b.toolName,arguments:b.arguments??{}}};
    else throw new RelayError(400,'Invalid action or arguments.');
    const reply=await dispatch(b.connectCode,envelope('POST',{'content-type':'application/json'},JSON.stringify(message)),controller.signal);
    if(controller.signal.aborted)return;
    const rpc=JSON.parse(reply.body);
    if(reply.status>=400||rpc.error||!rpc.result)throw new RelayError(502,rpc.error?.message??'Invalid MCP response.');
    res.status(200).json(action==='list_tools'?{ok:true,tools:rpc.result.tools??[]}:{ok:true,toolName:b.toolName,isError:Boolean(rpc.result.isError),content:rpc.result.content??[],...(rpc.result.structuredContent!==undefined?{structuredContent:rpc.result.structuredContent}:{})});
  }catch(e){if(!controller.signal.aborted&&!res.headersSent)res.status(e instanceof RelayError?e.status:503).json({ok:false,error:e instanceof RelayError?e.message:'Relay unavailable; verify tool outcome before retrying.'});}
  finally{res.off('close',closed);}
}
