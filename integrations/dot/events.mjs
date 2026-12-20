import https from 'node:https';
import {lookup} from 'node:dns/promises';
import {BlockList,isIP} from 'node:net';
import {createHmac,randomUUID} from 'node:crypto';
import {get,put,del,equal,digest,secret,requireValue} from './storage.mjs';

export const eventName='ling.message';
export const eventSchema={name:eventName,description:'LING 主动送给已配对 Dot 的文字消息。',delivery:['webhook'],
    inputSchema:{type:'object',properties:{channel:{type:'string',description:'由本 Dot 的 ling_channel 工具取得'}},required:['channel'],additionalProperties:false},
    payloadSchema:{type:'object',properties:{task_id:{type:'string',format:'uuid'},message_id:{type:'string'},text:{type:'string'}},required:['message_id','text'],additionalProperties:false}};

const denied=new BlockList();
for(const [a,n] of [['0.0.0.0',8],['10.0.0.0',8],['100.64.0.0',10],['127.0.0.0',8],['169.254.0.0',16],['172.16.0.0',12],['192.0.0.0',24],['192.0.2.0',24],['192.168.0.0',16],['198.18.0.0',15],['198.51.100.0',24],['203.0.113.0',24],['224.0.0.0',3]]) denied.addSubnet(a,n,'ipv4');
function destination(raw) {
    const u=new URL(raw);
    requireValue(u.protocol==='https:' && !u.username && !u.password && !u.hash && !u.port &&
        /(^|\.)(openai\.com|chatgpt\.com)$/.test(u.hostname),'回调地址须属于 OpenAI');
    return u;
}
function signed(key,id,time,body) {
    return 'v1,'+createHmac('sha256',Buffer.from(key.slice(6),'base64')).update(id+'.'+time+'.'+body).digest('base64');
}
// 配置 NODE_USE_ENV_PROXY=1 和 HTTPS_PROXY 时，
// 交给 Node 自带的代理支持（代理负责解析），不再本地解析；域名仍只许 OpenAI 的（destination）
const proxy=process.env.NODE_USE_ENV_PROXY==='1' && process.env.HTTPS_PROXY;
async function post(sub,event,id) {
    const u=destination(sub.url);
    let route;
    if(proxy) route={};
    else {
        const parsed=await lookup(u.hostname,{family:4,all:true});
        requireValue(parsed.length && parsed.every(x=>isIP(x.address)===4&&!denied.check(x.address,'ipv4')),'回调解析到非公网地址');
        route={agent:false,autoSelectFamily:false,family:4,lookup:(_h,o,cb)=>o.all?cb(null,[parsed[0]]):cb(null,parsed[0].address,4)};
    }
    const body=JSON.stringify(event), time=Math.floor(Date.now()/1000).toString();
    const sig=[signed(sub.key,id,time,body)];
    if(sub.previous && sub.rotateUntil>Date.now())sig.push(signed(sub.previous,id,time,body));
    return new Promise((resolve,reject)=>{
        const request=https.request(u,{method:'POST',...route,
            signal:AbortSignal.timeout(9000),headers:{'Content-Type':'application/json','webhook-id':id,
                'webhook-timestamp':time,'webhook-signature':sig.join(' '),'X-MCP-Subscription-Id':sub.id}},res=>{
            const chunks=[];let bytes=0;
            res.on('data',b=>{bytes+=b.length;if(bytes>8192)res.destroy(new Error('回调响应过大'));else chunks.push(b);});
            res.on('error',reject);res.on('end',()=>resolve({status:res.statusCode,body:Buffer.concat(chunks).toString()}));
        });
        request.on('error',reject);request.end(body);
    });
}
export async function subscription(method,p) {
    const current=get('subscription'), binding=get('dot');
    requireValue(binding && equal(binding.channel,p.arguments?.channel) && p.name===eventName &&
        Object.keys(p.arguments).length===1 && p.delivery?.mode==='webhook','订阅配对或事件无效');
    const url=destination(p.delivery.url).href;
    if(method==='events/unsubscribe') {
        if(current?.url===url)del('subscription');
        return {};
    }
    const key=p.delivery.secret;
    requireValue(typeof key==='string' && /^whsec_[A-Za-z0-9+/]+=*$/.test(key) &&
        Buffer.from(key.slice(6),'base64').length>=24 && Buffer.from(key.slice(6),'base64').length<=64,'签名密钥格式无效');
    const ttl=p.ttlMs==null?7*86400000:p.ttlMs;
    requireValue(Number.isSafeInteger(ttl)&&ttl>0,'订阅时长无效');
    const expires=Date.now()+Math.min(ttl,7*86400000);
    const sub={id:'sub_'+digest(binding.channel+'|'+url).slice(0,32),url,key,expires};
    const challenge=secret();
    const receipt=await post(sub,{type:'verification',challenge},'verify_'+randomUUID());
    requireValue(receipt.status>=200&&receipt.status<300&&equal(JSON.parse(receipt.body).challenge,challenge),'回调验证失败');
    if(current && current.url===url && current.key!==key){sub.previous=current.key;sub.rotateUntil=Date.now()+60000;}
    requireValue(!current||current.url===url,'已有有效订阅，请先取消原订阅');
    put('subscription',sub,expires-Date.now());
    return {id:sub.id,refreshBefore:new Date(expires).toISOString(),cursor:null,truncated:false};
}
export async function send(text,taskId) {
    requireValue(typeof text==='string' && text.trim() && [...text].length<=4000,'请发送 1 至 4000 字');
    const id=randomUUID(), event={eventId:id,name:eventName,timestamp:new Date().toISOString(),data:{message_id:id,text,...(taskId && {task_id:taskId})},cursor:null};
    let last='';
    for(let attempt=0;attempt<3;attempt++) {
        const sub=get('subscription');requireValue(sub,'Dot 尚未建立有效订阅');
        let response;
        try {response=await post(sub,event,id);} catch(e) {last='网络错误（'+String(e.code||e.message).slice(0,60)+'）';}
        if(response) {
            if(response.status>=200 && response.status<300)return {message_id:id,task_id:taskId,state:'Dot 平台已签收'};
            last='HTTP '+response.status;
            if(response.status===410 && get('subscription')?.id===sub.id)del('subscription');
            if(response.status!==429 && response.status<500)break;
        }
        if(attempt<2)await new Promise(r=>setTimeout(r,500*(2**attempt)));
    }
    throw new Error('Dot 平台未确认收件：'+last);
}
