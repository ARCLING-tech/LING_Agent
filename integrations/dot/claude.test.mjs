import assert from 'node:assert/strict';
import {test,after} from 'node:test';
import {mkdtempSync,rmSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {Readable} from 'node:stream';

process.env.LING_HOME=mkdtempSync(join(tmpdir(),'ling-claude-check-'));
const {db,get,put,origin,digest}=await import('./storage.mjs');
const {claudeRoute,claudeResource}=await import('./claude.mjs');
after(()=>{db.close();rmSync(process.env.LING_HOME,{recursive:true});});
const calls=[];
const deps={ling:async(m,p)=>{calls.push([m,p]);return {seq:7};},waitReply:async()=>({done:true,text:'今天晴'})};
async function request(path,method='GET',raw='',headers={}) {
    const req=Readable.from([Buffer.from(raw)]);
    Object.assign(req,{method,headers});
    const res={writeHead(status,headers){Object.assign(this,{status,headers});},end(body){this.body=body;}};
    const handled=await claudeRoute(req,res,new URL(path,origin),deps);
    return {...res,handled};
}
const form=f=>new URLSearchParams(f).toString();
test('Claude：注册、运行主机核准、PKCE 换令牌，令牌才能发消息',async()=>{
    assert.equal((await request('/claude/mcp','POST','{}')).status,401);
    const redirect_uri='https://claude.ai/api/mcp/auth_callback';
    assert.equal((await request('/claude/register','POST',JSON.stringify({redirect_uris:['https://evil.example/cb']}))).status,400);
    const reg=await request('/claude/register','POST',JSON.stringify({redirect_uris:[redirect_uri],client_name:'Claude'}));
    assert.equal(reg.status,201);
    const client_id=JSON.parse(reg.body).client_id;
    const verifier='a'.repeat(50);
    const page=await request('/claude/authorize?'+form({client_id,redirect_uri,response_type:'code',code_challenge_method:'S256',code_challenge:digest(verifier),state:'s1',resource:claudeResource}));
    const cookie=page.headers['Set-Cookie'].split(';')[0];
    const pair=page.body.match(/name="pair" value="([^"]+)"/)[1];
    await assert.rejects(request('/claude/confirm','POST',form({pair}),{cookie}));
    put('claude-approve:'+pair,{...get('claude-approve:'+pair),ok:true},60000);
    const back=await request('/claude/confirm','POST',form({pair}),{cookie});
    const loc=new URL(back.headers.Location);
    assert.equal(loc.origin+loc.pathname,redirect_uri);assert.equal(loc.searchParams.get('state'),'s1');
    const ex={client_id,redirect_uri,grant_type:'authorization_code',code:loc.searchParams.get('code')};
    assert.equal((await request('/claude/token','POST',form({...ex,code_verifier:'b'.repeat(50)}))).status,400);
    const tok=await request('/claude/token','POST',form({...ex,code_verifier:verifier}));
    assert.equal(tok.status,200);
    const {access_token,refresh_token}=JSON.parse(tok.body);
    const auth={authorization:'Bearer '+access_token};
    const call=await request('/claude/mcp','POST',JSON.stringify({jsonrpc:'2.0',id:3,method:'tools/call',params:{name:'send_to_ling',arguments:{from:'cowork',message_id:'0f8fad5b-d9cb-469f-a165-70867728950e',text:'你好'}}}),auth);
    const out=JSON.parse(JSON.parse(call.body).result.content[0].text);
    assert.equal(out.reply.text,'今天晴');
    assert.equal(calls[0][1].from,'claude_cowork');
    const re=await request('/claude/token','POST',form({client_id,grant_type:'refresh_token',refresh_token}));
    assert.equal(re.status,200);
    // ChatGPT 的令牌名字空间不认 Claude 令牌
    assert.equal(get('access:'+digest(access_token)),undefined);
});
