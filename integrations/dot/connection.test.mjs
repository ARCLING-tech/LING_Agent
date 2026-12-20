import assert from 'node:assert/strict';
import {test,after} from 'node:test';
import {mkdtempSync,rmSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {Readable} from 'node:stream';

process.env.LING_HOME=mkdtempSync(join(tmpdir(),'ling-dot-check-'));
const {db,get,put,origin,resource,digest}=await import('./storage.mjs');
const {oauth,authorized}=await import('./auth.mjs');
const {send,subscription}=await import('./events.mjs');
after(()=>{db.close();rmSync(process.env.LING_HOME,{recursive:true});});

async function request(path,method='GET',fields={},headers={}) {
    const req=Readable.from([Buffer.from(new URLSearchParams(fields).toString())]);
    Object.assign(req,{method,headers});
    const res={writeHead(status,headers){Object.assign(this,{status,headers});},end(body){this.body=body;}};
    await oauth(req,res,new URL(path,origin));
    return res;
}
test('只有经本机核准的配对和原 PKCE verifier 能换取 Dot 令牌',async()=>{
    const verifier='a'.repeat(50);
    const redirect_uri='https://chatgpt.com/connector_platform_oauth_redirect';
    const fields={client_id:'ling-dot',redirect_uri,resource,response_type:'code',code_challenge_method:'S256',code_challenge:digest(verifier)};
    const form=await request('/dot/authorize?'+new URLSearchParams(fields));
    const cookie=form.headers['Set-Cookie'].split(';')[0];
    const pair=form.body.match(/name="pair" value="([^"]+)"/)[1];
    await assert.rejects(request('/dot/confirm','POST',{pair},{cookie}));
    put('approve:'+pair,{...get('approve:'+pair),ok:true},60000);
    const result=await request('/dot/confirm','POST',{pair},{cookie});
    const code=new URL(result.headers.Location).searchParams.get('code');
    const exchange={client_id:'ling-dot',redirect_uri,resource,grant_type:'authorization_code',code};
    assert.equal((await request('/dot/token','POST',{...exchange,code_verifier:'b'.repeat(50)})).status,400);
    const token=await request('/dot/token','POST',{...exchange,code_verifier:verifier});
    assert.equal(token.status,200);
    assert.equal(authorized({headers:{authorization:'Bearer '+JSON.parse(token.body).access_token}}),true);
    assert.equal((await request('/dot/token','POST',{...exchange,code_verifier:verifier})).status,400);
});
test('未绑定会话不可订阅，未建立订阅不可发件',async()=>{
    await assert.rejects(subscription('events/subscribe',{arguments:{},delivery:{}}));
    await assert.rejects(send('本地验证'),/尚未建立有效订阅/);
});
