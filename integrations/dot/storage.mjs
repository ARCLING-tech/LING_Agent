import {DatabaseSync} from 'node:sqlite';
import {createHash, randomBytes, timingSafeEqual} from 'node:crypto';
import {mkdirSync, readFileSync} from 'node:fs';
import {join} from 'node:path';
import {homedir} from 'node:os';

process.umask(0o077);
export const home = process.env.LING_HOME || join(homedir(), '.ling');
export const dir = join(home, 'dot');
mkdirSync(dir, {recursive:true, mode:0o700});
export const db = new DatabaseSync(join(dir,'connection.sqlite'));
db.exec('CREATE TABLE IF NOT EXISTS state (id TEXT PRIMARY KEY, value TEXT NOT NULL, exp INTEGER NOT NULL)');
export const secret = () => randomBytes(32).toString('base64url');
export const digest = s => createHash('sha256').update(s).digest('base64url');
export const equal = (a,b) => typeof a==='string' && typeof b==='string' &&
    timingSafeEqual(createHash('sha256').update(a).digest(),createHash('sha256').update(b).digest());
export function get(k) {
    const row = db.prepare('SELECT value FROM state WHERE id=? AND exp>?').get(k,Date.now());
    return row && JSON.parse(row.value);
}
export function put(k,v,ttl=3650*86400000) {
    db.prepare('INSERT OR REPLACE INTO state VALUES(?,?,?)').run(k,JSON.stringify(v),Date.now()+ttl);
}
export function del(k) { db.prepare('DELETE FROM state WHERE id=?').run(k); }
// 与守护进程共用 [remote] public_host。
function publicHost() {
    let remote = false;
    try {
        for (const line of readFileSync(join(home, 'config.toml'), 'utf8').split(/\r?\n/)) {
            if (/^\s*\[/.test(line)) remote = /^\s*\[\s*remote\s*\]/.test(line);
            const match = remote && line.match(/^\s*public_host\s*=\s*["']([a-zA-Z0-9.-]+)["']/);
            if (match) return match[1];
        }
    } catch (error) {
        if (error.code !== 'ENOENT') throw error;
    }
    return '';
}
const host = publicHost();
export const origin = host ? 'https://'+host : 'https://localhost';
export const resource = origin+'/dot/mcp';
export function json(res,status,value,headers={}) {
    res.writeHead(status,{'Content-Type':'application/json','Cache-Control':'no-store',...headers});
    res.end(JSON.stringify(value));
}
export function requireValue(pass,message) {
    if (!pass) throw new Error(message);
}
export async function body(req) {
    const chunks=[]; let size=0;
    for await (const chunk of req) {
        size+=chunk.length;
        requireValue(size<=32768,'请求过大');
        chunks.push(chunk);
    }
    return Buffer.concat(chunks).toString();
}
