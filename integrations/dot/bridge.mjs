import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';
import {home,dir,origin,secret,digest,get,put,body,json,requireValue} from './storage.mjs';
import {oauth,authorized,challenge,scope} from './auth.mjs';
import {subscription,eventName,eventSchema,send} from './events.mjs';
import {claudeRoute} from './claude.mjs';

const serverInfo = {name:'ling-dot',version:'1.2.0'};
const profile={type:'oauth2',scopes:[scope]};
const tools=[
    {name:'ling_channel',description:'只给 Dot用：配对并取得订阅 ling.message 所需的 channel。普通 ChatGPT 对话和 Work 不用调，直接用 send_to_ling。',inputSchema:{type:'object',properties:{},additionalProperties:false}},
    {name:'send_to_ling',description:'给用户的私人助理 LING 发文字。普通 ChatGPT 对话 from 填 chat，ChatGPT Work 填 work，会等 LING 回答最多约 40 秒，回答在 reply 里；没等到就稍后用 ling_reply 和同一个 message_id 取。已配对的 Dot不用填 from，LING 会主动推送回信；Dot 的任务回信必须同时填原 task_id 和 phase（progress 或 final）。重试沿用消息 UUID。',inputSchema:{type:'object',properties:{from:{type:'string',enum:['chat','work'],description:'chat：普通 ChatGPT 对话；work：ChatGPT Work'},task_id:{type:'string',format:'uuid'},phase:{type:'string',enum:['progress','final']},message_id:{type:'string',format:'uuid'},text:{type:'string',minLength:1,maxLength:4000}},required:['message_id','text'],additionalProperties:false}},
    {name:'ling_reply',description:'取 LING 对某条来信的回答（普通 ChatGPT 对话和 Work 用）。done 为 false 表示 LING 还在处理，过一会儿再取。',inputSchema:{type:'object',properties:{message_id:{type:'string',format:'uuid',description:'send_to_ling 用的那个 message_id'}},required:['message_id'],additionalProperties:false}}
].map(t=>({...t,securitySchemes:[profile],annotations:{readOnlyHint:false,destructiveHint:false,openWorldHint:false}}));
function context(p) {
    const meta=p._meta||{};
    const id=meta['openai/session'], who=meta['openai/subject'];
    requireValue(typeof id==='string'&&id.length>0,'缺少会话标识，无法确认是已配对的 Dot');
    return digest((who||'')+'|'+id);
}
function channel(p) {
    const caller=context(p), dot=get('dot');
    if(dot){requireValue(dot.caller===caller,'此会话未配对');return {channel:dot.channel,event:eventName};}
    const ticket=digest('dot:'+caller).slice(0,16);
    put('bind:'+ticket,caller,600000);
    return {pairing:ticket,instruction:'请把配对编号告诉主人。运行主机确认后再次调用，取得 channel。'};
}
const uuid=v=>typeof v==='string'&&/^[\da-f]{8}-(?:[\da-f]{4}-){3}[\da-f]{12}$/i.test(v);
async function inbox(args,from) {
    requireValue(uuid(args.message_id) && typeof args.text==='string' && args.text.trim() && [...args.text].length<=4000,'消息编号或正文无效');
    requireValue(from==='dot' || (args.task_id==null && args.phase==null),'只有 Dot 能回任务');
    const r=await ling('dot_message',{message_id:args.message_id.toLowerCase(),task_id:args.task_id,phase:args.phase,text:args.text.trim(),from});
    return {received:true,record:r.seq,message_id:args.message_id};
}
// 普通对话和 Work 收不到推送：等 LING 这一轮答完（最多约 40 秒）
async function waitReply(id,ms) {
    const until=Date.now()+ms;
    for(;;) {
        const r=await ling('dot_reply',{message_id:id.toLowerCase()});
        if(r.done||Date.now()>until)return r;
        await new Promise(ok=>setTimeout(ok,2000));
    }
}
// 本机 LING 后台的一次 JSON-RPC 调用
async function ling(method,params) {
    const info=JSON.parse(fs.readFileSync(path.join(home,'daemon.json'),'utf8'));
    return new Promise((resolve,reject)=>{
        const ws=new WebSocket('ws://127.0.0.1:'+info.port);
        const timer=setTimeout(()=>{ws.close();reject(new Error('LING 暂未签收，请用原编号重试'));},10000);
        const rpc=(id,method,params)=>ws.send(JSON.stringify({jsonrpc:'2.0',id,method,params}));
        ws.onopen=()=>rpc(1,'hello',{token:info.token,client:'ling-dot'});
        ws.onmessage=e=>{
            const m=JSON.parse(e.data);
            if(m.error){ws.close();reject(new Error(m.error.message || 'LING 拒绝收件'));return;}
            if(m.id===1 && m.result)rpc(2,method,params);
            if(m.id===2 && m.result){resolve(m.result);ws.close();}
        };
        ws.onerror=()=>reject(new Error('LING 连接失败'));
        ws.onclose=()=>{clearTimeout(timer);reject(new Error('LING 连接已结束'));};
    });
}
// 日志里只写会话摘要的前 8 位，不写令牌和原始会话标识
function who(p,full) { try { const c=context(p); return full?c:c.slice(0,8); } catch { return full?'':'无会话标识'; } }
const content=value=>({content:[{type:'text',text:JSON.stringify(value)}]});
async function mcp(req,res) {
    if(req.method!=='POST'){res.writeHead(405,{Allow:'POST'});res.end();return;}
    const msg=JSON.parse(await body(req)), p=msg.params||{};
    const finish=(k,v)=>json(res,200,{jsonrpc:'2.0',id:msg.id,[k]:v});
    if(msg.jsonrpc!=='2.0'){finish('error',{code:-32600,message:'Invalid request'});return;}
    const method=msg.method;
    if(method?.startsWith('notifications/')){res.writeHead(202);res.end();return;}
    const cap={tools:{},events:{}};
    if(method==='initialize'){
        const versions=['2025-03-26','2025-06-18','2025-11-25'];
        finish('result',{protocolVersion:versions.includes(p.protocolVersion)?p.protocolVersion:versions.at(-1),capabilities:cap,serverInfo});return;
    }
    if(method==='server/discover'){finish('result',{resultType:'complete',supportedVersions:['2026-07-28'],capabilities:cap,serverInfo});return;}
    if(method==='tools/list'){finish('result',{tools});return;}
    if(method==='events/list'){finish('result',{events:[eventSchema]});return;}
    if(method==='ping'){finish('result',{});return;}
    if(method!=='tools/call')console.error('Dot 请求：'+method);
    if(!authorized(req)){console.error('Dot 请求未授权：'+method);json(res,401,{error:'invalid_token'},{'WWW-Authenticate':challenge});return;}
    try {
        if(method==='events/subscribe'||method==='events/unsubscribe'){
            finish('result',await subscription(method,p));return;
        }
        if(method==='tools/call')console.error('Dot 调用：'+p.name+'，会话 '+who(p)+(get('dot')?.caller===who(p,true)?'（已配对）':'（不是已配对的会话）'));
        if(method==='tools/call'&&p.name==='ling_channel'){finish('result',content(channel(p)));return;}
        if(method==='tools/call'&&p.name==='send_to_ling'){
            // 授权要运行主机核准，持有令牌的都是用户自己的 ChatGPT；已配对的 Dot 会话算 dot，其他按 from（默认 chat）
            const a=p.arguments||{}, dot=get('dot')?.caller===who(p,true);
            const from=dot?'dot':(a.from==='work'?'work':'chat');
            const r=await inbox(a,from);console.error('ChatGPT（'+from+'）来信已交给 LING：#'+r.record);
            if(from!=='dot')r.reply=await waitReply(a.message_id,40000);
            finish('result',content(r));return;
        }
        if(method==='tools/call'&&p.name==='ling_reply'){
            requireValue(uuid(p.arguments?.message_id),'消息编号无效');
            finish('result',content(await ling('dot_reply',{message_id:p.arguments.message_id.toLowerCase()})));return;
        }
        finish('error',{code:-32601,message:'Method not found'});
    } catch(e) {
        const message=String(e.message).slice(0,160);
        if(method==='tools/call'){console.error('Dot 调用失败：'+p.name+'：'+message);finish('result',{isError:true,...content({error:message})});}
        else {
            // 只记录阶段或网络错误码，回调地址和签名材料仅存入私有状态库。
            const safe=['订阅配对或事件无效','回调地址须属于 OpenAI','签名密钥格式无效','订阅时长无效','回调验证失败','回调解析到非公网地址','已有有效订阅，请先取消原订阅'];
            const reason=safe.includes(message)?message:(/^[A-Z_0-9]+$/.test(e.code||' ')?e.code:'callback_failed');
            console.error('Dot 订阅：'+reason);
            finish('error',{code:-32015,message:'订阅操作失败',data:{reason:'challenge_failed'}});
        }
    }
}
const [action,id]=process.argv.slice(2);
if(action==='approve') {
    // ChatGPT 和 Claude 的配对编号各存一处，哪边有就核准哪边
    const key=get('approve:'+id)?'approve:'+id:'claude-approve:'+id;
    const g=get(key);requireValue(g,'配对请求不存在或已过期');
    put(key,{...g,ok:true},120000);console.log('已核准本次'+(key.startsWith('claude')?' Claude ':' ChatGPT ')+'账号授权');process.exit(0);
}
if(action==='bind') {
    const caller=get('bind:'+id);requireValue(caller&&!get('dot'),'待配对会话不存在或已有绑定');
    put('dot',{caller,channel:secret()});console.log('已绑定指定 Dot 会话');process.exit(0);
}
if(action==='status'){
    console.log(JSON.stringify({paired:!!get('dot'),subscribed:!!get('subscription')}));process.exit(0);
}
function server(handle) {
    const app=http.createServer({requestTimeout:15000,headersTimeout:10000},(req,res)=>{
        Promise.resolve().then(()=>handle(req,res)).catch(()=>{if(!res.headersSent)json(res,400,{error:'请求未完成或尚未授权'});else res.end();});
    });
    app.maxConnections=48;return app;
}
server(async(req,res)=>{
    const url=new URL(req.url,origin);
    if(await claudeRoute(req,res,url,{ling,waitReply}))return;
    if(url.pathname==='/dot/mcp')await mcp(req,res);
    else if(!await oauth(req,res,url))json(res,404,{error:'not_found'});
}).listen(47837,'127.0.0.1');
const sock=path.join(dir,'send.sock');
if(fs.existsSync(sock)&&fs.lstatSync(sock).isSocket())fs.unlinkSync(sock);
server(async(req,res)=>{
    if(req.method!=='POST'||req.url!=='/send'){json(res,404,{});return;}
    try {const args=JSON.parse(await body(req));const r=await send(args.text,args.task_id);console.error('LING → Dot：'+r.state);json(res,200,r);}
    catch(e){console.error('LING → Dot 失败：'+e.message);json(res,503,{error:e.message});}
}).listen(sock,()=>fs.chmodSync(sock,0o600));
