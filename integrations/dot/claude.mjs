// Claude 自定义连接器（claude.ai 设置里加一次，普通聊天、Cowork、Duet 都能用）。
// 和 ChatGPT 那边同一个服务、同一套配对办法：授权页给编号，运行主机上 `bridge.mjs approve 编号` 核准后才发令牌。
// 令牌和 ChatGPT 的分开存（claude- 前缀），互相不能用。
import {origin,db,get,put,del,secret,digest,equal,json,requireValue,body} from './storage.mjs';

const base=origin+'/claude';
export const claudeResource=base+'/mcp';
const scope='ling.messages';
const redirects=['https://claude.ai/api/mcp/auth_callback','https://claude.com/api/mcp/auth_callback'];
const tenMinutes=600000;
const challenge='Bearer resource_metadata="'+origin+'/.well-known/oauth-protected-resource/claude/mcp"';
const sources={chat:'claude_chat',cowork:'claude_cowork',duet:'claude_duet'};

function authorized(req) {
    const header=req.headers.authorization || '';
    return header.startsWith('Bearer ') && !!get('claude-access:'+digest(header.slice(7)));
}
function form(res,code,cookie) {
    res.writeHead(200,{'Content-Type':'text/html;charset=utf-8','Cache-Control':'no-store',
        'Content-Security-Policy':"default-src 'none'; form-action 'self' https://claude.ai https://claude.com; frame-ancestors 'none'",
        'Referrer-Policy':'strict-origin','Set-Cookie':'__Host-ling_claude='+cookie+'; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age=600'});
    res.end('<html lang="zh"><meta charset="utf-8"><title>LING 配对</title><h1>把 Claude 连到私人 LING</h1><p>本次配对编号 <b>'+code+'</b>。在运行主机核准此编号后，点击下方按钮。</p><form method="post" action="/claude/confirm"><input type="hidden" name="pair" value="'+code+'"><button>完成配对</button></form></html>');
}
function token(res) {
    const access=secret(), refresh=secret();
    put('claude-access:'+digest(access),true,3600000);
    put('claude-refresh:'+digest(refresh),true,90*86400000);
    json(res,200,{access_token:access,refresh_token:refresh,token_type:'Bearer',expires_in:3600,scope});
}
const client=id=>typeof id==='string' && !!get('claude-client:'+id);

// 返回 true 表示这个请求由 Claude 部分处理了
export async function claudeRoute(req,res,url,{ling,waitReply}) {
    const path=url.pathname;
    if(path==='/.well-known/oauth-protected-resource/claude/mcp') {
        json(res,200,{resource:claudeResource,authorization_servers:[base],scopes_supported:[scope],bearer_methods_supported:['header']});
    } else if(path==='/.well-known/oauth-authorization-server/claude') {
        json(res,200,{issuer:base,authorization_endpoint:base+'/authorize',token_endpoint:base+'/token',registration_endpoint:base+'/register',
            response_types_supported:['code'],grant_types_supported:['authorization_code','refresh_token'],
            token_endpoint_auth_methods_supported:['none'],code_challenge_methods_supported:['S256'],scopes_supported:[scope]});
    } else if(path==='/claude/register' && req.method==='POST') {
        // 自动注册：只认 Claude 的回调地址。注册本身不给任何权限，拿令牌还要运行主机核准
        const m=JSON.parse(await body(req)||'{}');
        const uris=Array.isArray(m.redirect_uris)?m.redirect_uris:[];
        if(!uris.length || !uris.every(u=>redirects.includes(u))){json(res,400,{error:'invalid_redirect_uri'});return true;}
        const count=db.prepare("SELECT count(*) AS n FROM state WHERE id LIKE 'claude-client:%'").get().n;
        if(count>=32){json(res,400,{error:'invalid_client_metadata',error_description:'注册过多'});return true;}
        const id='ling-claude-'+secret().slice(0,16);
        put('claude-client:'+id,{redirect_uris:uris},365*86400000);
        json(res,201,{client_id:id,client_id_issued_at:Math.floor(Date.now()/1000),redirect_uris:uris,
            token_endpoint_auth_method:'none',grant_types:['authorization_code','refresh_token'],response_types:['code'],client_name:m.client_name||'Claude'});
    } else if(path==='/claude/authorize' && req.method==='GET') {
        const q=url.searchParams, id=q.get('client_id');
        requireValue(client(id) && get('claude-client:'+id).redirect_uris.includes(q.get('redirect_uri')) &&
            q.get('response_type')==='code' && q.get('code_challenge_method')==='S256' &&
            /^[A-Za-z0-9_-]{43}$/.test(q.get('code_challenge')||'') && (!q.has('resource') || q.get('resource')===claudeResource) &&
            (q.get('scope')||scope).split(' ').every(v=>[scope,'offline_access'].includes(v)),'授权请求参数不匹配');
        db.prepare('DELETE FROM state WHERE exp<=?').run(Date.now());
        const cookie=secret(), code=secret().slice(0,16);
        const count=db.prepare("SELECT count(*) AS n FROM state WHERE id LIKE 'claude-approve:%'").get().n;
        requireValue(count<32,'待授权请求过多');
        put('claude-approve:'+code,{cookie:digest(cookie),state:q.get('state'),pkce:q.get('code_challenge'),client:id,redirect:q.get('redirect_uri'),ok:false},tenMinutes);
        put('claude-browser:'+digest(cookie),code,tenMinutes);
        form(res,code,cookie);
    } else if(path==='/claude/confirm' && req.method==='POST') {
        const pair=new URLSearchParams(await body(req)).get('pair');
        const cookie=(req.headers.cookie||'').match(/(?:^|;\s*)__Host-ling_claude=([\w-]+)/)?.[1];
        const browser='claude-browser:'+digest(cookie||'');
        const id=get(browser), grant=get('claude-approve:'+id);
        requireValue(grant?.ok && equal(id,pair) && equal(grant.cookie,digest(cookie||'')),'尚未在运行主机核准此请求，请返回重试');
        del(browser); del('claude-approve:'+id);
        const code=secret();put('claude-code:'+digest(code),{pkce:grant.pkce,client:grant.client,redirect:grant.redirect},60000);
        const u=new URL(grant.redirect);
        u.searchParams.set('code',code);
        if(grant.state)u.searchParams.set('state',grant.state);
        res.writeHead(303,{Location:u.href,'Cache-Control':'no-store','Referrer-Policy':'no-referrer'});res.end();
    } else if(path==='/claude/token' && req.method==='POST') {
        const q=new URLSearchParams(await body(req));
        if(!client(q.get('client_id')) || (q.has('resource') && q.get('resource')!==claudeResource)){json(res,400,{error:'invalid_client'});return true;}
        const refresh=q.get('grant_type')==='refresh_token';
        const k=(refresh?'claude-refresh:':'claude-code:')+digest(q.get(refresh?'refresh_token':'code')||'');
        const value=get(k);
        if(!value || (!refresh && (q.get('grant_type')!=='authorization_code' || value.client!==q.get('client_id') || q.get('redirect_uri')!==value.redirect ||
            !/^[A-Za-z0-9._~-]{43,128}$/.test(q.get('code_verifier')||'') || !equal(value.pkce,digest(q.get('code_verifier')))))) {
            json(res,400,{error:'invalid_grant'});return true;
        }
        del(k);token(res);
    } else if(path==='/claude/mcp') {
        await mcp(req,res,{ling,waitReply});
    } else return false;
    return true;
}

const tools=[
    {name:'send_to_ling',description:'给用户的私人助理 LING 发文字，并等它回答。from 填你在哪：chat（Claude 普通聊天）、cowork（Claude Cowork）、duet（Claude Duet）。最多等约 40 秒，回答在 reply.text 里；reply.done 为 false 就稍后用 ling_reply 和同一个 message_id 再取。message_id 用新的 UUID，重试沿用同一个。',
        inputSchema:{type:'object',properties:{from:{type:'string',enum:['chat','cowork','duet']},message_id:{type:'string',format:'uuid'},text:{type:'string',minLength:1,maxLength:4000}},required:['from','message_id','text'],additionalProperties:false},
        annotations:{title:'发消息给 LING',readOnlyHint:false,destructiveHint:false,openWorldHint:false}},
    {name:'ling_reply',description:'取 LING 对某条消息的回答。done 为 false 表示 LING 还在处理，过一会儿再取。',
        inputSchema:{type:'object',properties:{message_id:{type:'string',format:'uuid',description:'send_to_ling 用的那个 message_id'}},required:['message_id'],additionalProperties:false},
        annotations:{title:'取 LING 的回答',readOnlyHint:true,destructiveHint:false,openWorldHint:false}}
];
const serverInfo={name:'ling',title:'LING',version:'1.0.0'};
const uuid=v=>typeof v==='string'&&/^[\da-f]{8}-(?:[\da-f]{4}-){3}[\da-f]{12}$/i.test(v);
const content=value=>({content:[{type:'text',text:JSON.stringify(value)}]});

async function mcp(req,res,{ling,waitReply}) {
    if(req.method!=='POST'){res.writeHead(405,{Allow:'POST'});res.end();return;}
    // Claude 一律先带令牌：没令牌就回 401，它才会走授权
    if(!authorized(req)){json(res,401,{error:'invalid_token'},{'WWW-Authenticate':challenge});return;}
    const msg=JSON.parse(await body(req)), p=msg.params||{};
    const finish=(k,v)=>json(res,200,{jsonrpc:'2.0',id:msg.id,[k]:v});
    if(msg.jsonrpc!=='2.0'){finish('error',{code:-32600,message:'Invalid request'});return;}
    const method=msg.method;
    if(method?.startsWith('notifications/')){res.writeHead(202);res.end();return;}
    if(method==='initialize'){
        const versions=['2025-03-26','2025-06-18','2025-11-25'];
        finish('result',{protocolVersion:versions.includes(p.protocolVersion)?p.protocolVersion:versions.at(-1),capabilities:{tools:{}},serverInfo,
            instructions:'LING 是用户的私人 AI 助理。用户让你问 LING、让 LING 做事时用 send_to_ling。'});return;
    }
    if(method==='tools/list'){finish('result',{tools});return;}
    if(method==='ping'){finish('result',{});return;}
    try {
        if(method==='tools/call'&&p.name==='send_to_ling'){
            const a=p.arguments||{}, from=sources[a.from]||'claude_chat';
            requireValue(uuid(a.message_id) && typeof a.text==='string' && a.text.trim() && [...a.text].length<=4000,'消息编号或正文无效');
            const r=await ling('dot_message',{message_id:a.message_id.toLowerCase(),text:a.text.trim(),from});
            console.error('Claude（'+from+'）来信已交给 LING：#'+r.seq);
            finish('result',content({received:true,record:r.seq,message_id:a.message_id,reply:await waitReply(a.message_id,40000)}));return;
        }
        if(method==='tools/call'&&p.name==='ling_reply'){
            requireValue(uuid(p.arguments?.message_id),'消息编号无效');
            finish('result',content(await ling('dot_reply',{message_id:p.arguments.message_id.toLowerCase()})));return;
        }
        finish('error',{code:-32601,message:'Method not found'});
    } catch(e) {
        const message=String(e.message).slice(0,160);
        console.error('Claude 调用失败：'+(p.name||method)+'：'+message);
        if(method==='tools/call')finish('result',{isError:true,...content({error:message})});
        else finish('error',{code:-32603,message});
    }
}
