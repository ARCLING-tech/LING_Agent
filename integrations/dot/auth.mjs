import {origin,resource,db,get,put,del,secret,digest,equal,json,requireValue,body} from './storage.mjs';

const scope='ling.messages';
const client='ling-dot';
const redirect='https://chatgpt.com/connector_platform_oauth_redirect';
const tenMinutes=600000;
const challenge='Bearer resource_metadata="'+origin+'/.well-known/oauth-protected-resource/dot/mcp"';
export {challenge,scope};
export function authorized(req) {
    const header=req.headers.authorization || '';
    return header.startsWith('Bearer ') && !!get('access:'+digest(header.slice(7)));
}
function form(res, code, cookie) {
    res.writeHead(200,{'Content-Type':'text/html;charset=utf-8','Cache-Control':'no-store',
        'Content-Security-Policy':"default-src 'none'; form-action 'self' https://chatgpt.com; frame-ancestors 'none'",
        'Referrer-Policy':'strict-origin','Set-Cookie':'__Host-ling_dot='+cookie+'; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age=600'});
    res.end('<html lang="zh"><meta charset="utf-8"><title>LING 配对</title><h1>连接私人 LING</h1><p>本次配对编号 <b>'+code+'</b>。在运行主机核准此编号后，点击下方按钮。</p><form method="post" action="/dot/confirm"><input type="hidden" name="pair" value="'+code+'"><button>完成配对</button></form></html>');
}
function token(res) {
    const access=secret(), refresh=secret();
    put('access:'+digest(access),true,3600000);
    put('refresh:'+digest(refresh),true,90*86400000);
    json(res,200,{access_token:access,refresh_token:refresh,token_type:'Bearer',expires_in:3600,scope});
}
export async function oauth(req,res,url) {
    const path=url.pathname;
    if(path.startsWith('/.well-known/oauth-protected-resource')) {
        json(res,200,{resource,authorization_servers:[origin],scopes_supported:[scope,'offline_access']});
    } else if(path==='/.well-known/oauth-authorization-server') {
        json(res,200,{issuer:origin,authorization_endpoint:origin+'/dot/authorize',token_endpoint:origin+'/dot/token',
            response_types_supported:['code'],grant_types_supported:['authorization_code','refresh_token'],
            token_endpoint_auth_methods_supported:['none'],code_challenge_methods_supported:['S256'],
            authorization_response_iss_parameter_supported:true,scopes_supported:[scope,'offline_access']});
    } else if(path==='/dot/authorize' && req.method==='GET') {
        const q=url.searchParams;
        requireValue(q.get('client_id')===client && q.get('redirect_uri')===redirect &&
            q.get('response_type')==='code' && q.get('code_challenge_method')==='S256' &&
            /^[A-Za-z0-9_-]{43}$/.test(q.get('code_challenge')||'') && q.get('resource')===resource &&
            (q.get('scope')||scope).split(' ').every(v=>[scope,'offline_access'].includes(v)),'授权请求参数不匹配');
        db.prepare('DELETE FROM state WHERE exp<=?').run(Date.now());
        const cookie=secret(), code=secret().slice(0,16);
        const count=db.prepare("SELECT count(*) AS n FROM state WHERE id LIKE 'approve:%'").get().n;
        requireValue(count<128,'待授权请求过多');
        put('approve:'+code,{cookie:digest(cookie),state:q.get('state'),pkce:q.get('code_challenge'),ok:false},tenMinutes);
        put('browser:'+digest(cookie),code,tenMinutes);
        form(res,code,cookie);
    } else if(path==='/dot/confirm' && req.method==='POST') {
        const pair=new URLSearchParams(await body(req)).get('pair');
        const cookie=(req.headers.cookie||'').match(/(?:^|;\s*)__Host-ling_dot=([\w-]+)/)?.[1];
        const browser='browser:'+digest(cookie||'');
        const id=get(browser), grant=get('approve:'+id);
        requireValue(grant?.ok && equal(id,pair) && equal(grant.cookie,digest(cookie||'')),'尚未在运行主机核准此请求，请返回重试');
        del(browser); del('approve:'+id);
        const code=secret();put('code:'+digest(code),grant.pkce,60000);
        const u=new URL(redirect);
        u.searchParams.set('code',code);u.searchParams.set('iss',origin);
        if(grant.state)u.searchParams.set('state',grant.state);
        res.writeHead(303,{Location:u.href,'Cache-Control':'no-store','Referrer-Policy':'no-referrer'});res.end();
    } else if(path==='/dot/token' && req.method==='POST') {
        const q=new URLSearchParams(await body(req));
        if(q.get('client_id')!==client || (q.has('resource') && q.get('resource')!==resource)) {
            json(res,400,{error:'invalid_client'});return true;
        }
        const refresh=q.get('grant_type')==='refresh_token';
        const k=(refresh?'refresh:':'code:')+digest(q.get(refresh?'refresh_token':'code')||'');
        const value=get(k);
        if(!value || (!refresh && (q.get('grant_type')!=='authorization_code' || q.get('redirect_uri')!==redirect ||
            !/^[A-Za-z0-9._~-]{43,128}$/.test(q.get('code_verifier')||'') || !equal(value,digest(q.get('code_verifier')))))) {
            json(res,400,{error:'invalid_grant'});return true;
        }
        del(k);token(res);
    } else return false;
    return true;
}
