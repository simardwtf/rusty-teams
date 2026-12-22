import { createHmac } from 'node:crypto';
const A = 'ABCDEFGHIJKLMNOPQRSTUVWXYZ234567';
export function b32(s) { let bits = ''; for (const c of s.replace(/[\s=]/g, '').toUpperCase()) bits += A.indexOf(c).toString(2).padStart(5, '0'); const out = []; for (let i = 0; i + 8 <= bits.length; i += 8) out.push(parseInt(bits.slice(i, i + 8), 2)); return Buffer.from(out); }
export function totp(secret, t = Date.now()) {
  const c = Buffer.alloc(8); c.writeBigUInt64BE(BigInt(Math.floor(t / 30000)));
  const h = createHmac('sha1', b32(secret)).update(c).digest(); const o = h[19] & 15;
  return String(((h.readUInt32BE(o) & 0x7fffffff) % 1e6)).padStart(6, '0');
}

// The server refuses a code it already accepted, so wait for the next 30 s step if needed.
import { readFileSync, writeFileSync, existsSync } from 'node:fs';
export async function freshCode(secret, stateFile = '/tmp/warden-gate/lastcode') {
  const last = existsSync(stateFile) ? readFileSync(stateFile, 'utf8') : '';
  let c = totp(secret);
  while (c === last) { await new Promise((r) => setTimeout(r, 1000)); c = totp(secret); }
  writeFileSync(stateFile, c);
  return c;
}
