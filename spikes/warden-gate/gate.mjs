// The Warden tab gate (spec section 7): drive the real web vault from the local fixture in headless
// Chromium over --remote-debugging-pipe, with screencast frames out and Input.* in.
// Run against a FRESH fixture (scripts/warden-fixture.sh) and node tlsproxy.mjs. Evidence in /tmp/warden-gate/run.
import { Gate, sleep } from './page.mjs';
import { createAccount, login, dismissWelcome, EMAIL, PASS } from './flows.mjs';
import { freshCode, totp } from './totp.mjs';
import { readFileSync, writeFileSync, rmSync, mkdirSync, readdirSync, statSync, readlinkSync } from 'node:fs';
import { createRequire } from 'node:module';

const ROOT = '/tmp/warden-gate/run';
const only = process.env.ONLY ? process.env.ONLY.split(',') : null;
const SCALE = Number(process.env.SCALE || 1);
const RESUME = !!process.env.RESUME;
if (!RESUME) { rmSync(ROOT, { recursive: true, force: true }); rmSync('/tmp/warden-gate/lastcode', { force: true }); }
mkdirSync(ROOT, { recursive: true });
const D = '[role=dialog]';
const results = []; const facts = {};
const att = `${ROOT}/att-up.bin`;
writeFileSync(att, Buffer.from(Array.from({ length: 4096 }, (_, i) => (i * 7 + 3) & 255)));
const ATT = readFileSync(att);
const pct = (a, p) => { const s = [...a].sort((x, y) => x - y); return s[Math.min(s.length - 1, Math.ceil(p / 100 * s.length) - 1)]; };
const stats = (a) => ({ n: a.length, p50: +pct(a, 50).toFixed(1), p95: +pct(a, 95).toFixed(1), max: +Math.max(...a).toFixed(1), min: +Math.min(...a).toFixed(1) });

const g = await Gate.start({ root: ROOT, scale: SCALE, hook: readFileSync(new URL('./hook.js', import.meta.url), 'utf8'), downloads: `${ROOT}/dl` });
await g.startScreencast();
g.b.on('event', (e) => { if (e.method === 'Runtime.exceptionThrown') facts.pageExceptions = (facts.pageExceptions || 0) + 1; });
await g.s('Network.enable');
const failedReqs = new Set();
g.b.on('event', (e) => { if (e.method === 'Network.loadingFailed' && e.sessionId === g.sid) failedReqs.add(e.params.errorText + ' ' + (e.params.blockedReason || '')); });

async function step(name, fn) {
  if (only && !only.some((o) => name.startsWith(o))) return;
  if (!/^0[123]/.test(name)) { await g.press('Escape'); await sleep(250); await g.press('Escape'); await sleep(250); }
  const t0 = performance.now();
  try { const detail = await fn(); results.push({ name, ok: true, detail, ms: Math.round(performance.now() - t0) }); console.log('PASS', name, JSON.stringify(detail ?? '').slice(0, 400)); }
  catch (e) { results.push({ name, ok: false, detail: e.message, ms: Math.round(performance.now() - t0) }); console.log('FAIL', name, e.message); await g.shot('FAIL-' + name.replace(/\W+/g, '_')).catch(() => {}); }
}
const bindings = () => g.events.filter((e) => e.kind === 'binding').map((e) => JSON.parse(e.payload));
async function copyAndCapture(clickQ, expectFn) {
  const before = g.events.length;
  await g.click(clickQ);
  const t0 = performance.now();
  let got = [];
  for (let i = 0; i < 30; i++) {
    await sleep(100);
    got = g.events.slice(before).filter((e) => e.kind === 'binding').map((e) => JSON.parse(e.payload));
    if (got.length) break;
  }
  await sleep(200);
  got = g.events.slice(before).filter((e) => e.kind === 'binding').map((e) => JSON.parse(e.payload));
  if (!got.length) throw new Error('nothing captured');
  const text = got[0].text; const ok = await expectFn(text);
  if (!ok) throw new Error('captured text does not match: ' + JSON.stringify(got.map((x) => [x.path, x.text])));
  const toast = await g.ev(`/copied/i.test(document.body.innerText)`);
  return { paths: [...new Set(got.map((x) => x.path))], len: text.length, vaultToast: toast, ms: Math.round(got[0].t ? 0 : 0) };
}
// Toasts sit on top of the New button; wait until none is under (1100, 35).
async function clear() {
  for (let i = 0; i < 60; i++) {
    const hit = await g.ev(`(() => { let e = document.elementFromPoint(1100, 35); while (e) { if (/copied|saved|added|created|ready to go|updated|deleted/i.test(e.innerText || '') && (e.innerText || '').length < 200 && getComputedStyle(e).position !== 'static' || e?.className?.toString().includes('toast')) return true; e = e.parentElement; if (e === document.body) break; } return false; })()`);
    if (!hit) return; await sleep(250);
  }
}
const dims = (b64) => { const b = Buffer.from(b64, 'base64'); return `${b.readUInt32BE(16)}x${b.readUInt32BE(20)}`; };
async function frameSave(name) { // the picture Teams would get: wait for quiet, save last screencast frame
  await sleep(700);
  const f = g.lastFrame; if (!f) throw new Error('no frame');
  writeFileSync(`${g.shots}/${name}.png`, Buffer.from(f.data, 'base64'));
  return f.data.length;
}

// ---------------- account, second factor
let secret = RESUME ? readFileSync(`${ROOT}/totp.secret`, 'utf8') : undefined;
if (!RESUME) await step('01 register fixture account through the web vault', async () => { await createAccount(g); return { email: EMAIL }; });
if (!RESUME) await step('02 turn on authenticator second factor', async () => {
  await g.goto('https://vault.example.test/#/settings/security/two-factor');
  await g.click({ text: '^Manage$', tag: 'button' });
  await g.fill(`${D} input[type=password]`, PASS);
  await g.click({ text: '^Continue$', tag: 'button', within: D });
  await g.wait({ text: '^Turn on$', tag: 'button' }); await sleep(500);
  secret = (await g.ev(`document.querySelector('${D}').innerText`)).match(/[A-Z2-7]{32}/)[0];
  writeFileSync(`${ROOT}/totp.secret`, secret);
  await g.fill(`${D} input[type=text]`, await freshCode(secret));
  await g.click({ text: '^Turn on$', tag: 'button' });
  for (let i = 0; i < 50 && (await g.rect(D)); i++) await sleep(200);
  if (await g.rect(D)) throw new Error('dialog did not close');
  await sleep(500);
  return { turnedOn: true };
});
if (RESUME) await step('03r sign in with master password + one-time code', async () => { await g.goto('https://vault.example.test/#/login'); await login(g, () => freshCode(secret)); });
if (!RESUME) await step('03 target=_blank link ("Get help") and log out, sign in again with master password + one-time code', async () => {
  await g.click({ text: '^US$', tag: 'button' }); await sleep(300);
  const before = g.events.length;
  await g.click({ text: '^Get help$', within: '.cdk-overlay-container', tag: 'a,button,[role=menuitem]' }); await sleep(1200);
  const created = g.events.slice(before).filter((e) => e.kind === 'Target.targetCreated').map((e) => ({ type: e.params.targetInfo.type, url: e.params.targetInfo.url.slice(0, 60), opener: !!e.params.targetInfo.openerId }));
  const pages = (await g.b.send('Target.getTargets')).targetInfos.filter((t) => t.type === 'page').map((t) => t.url.slice(0, 50));
  facts.blankLink = { created, pagesNow: pages };
  for (const t of (await g.b.send('Target.getTargets')).targetInfos) if (t.type === 'page' && t.targetId !== g.targetId && !/^about:blank$/.test(t.url)) await g.b.send('Target.closeTarget', { targetId: t.targetId });
  await g.click({ text: '^US$', tag: 'button' }); await sleep(300);
  await g.click({ text: '^Log out$', within: '.cdk-overlay-container', tag: 'a,button,[role=menuitem]' }); await sleep(500);
  if (await g.rect({ text: '^Yes$', tag: 'button', within: D })) await g.click({ text: '^Yes$', tag: 'button', within: D });
  await g.wait('input[type=email]', 20000);
  await login(g, () => freshCode(secret));
  const t = await g.text(); if (!/All vaults/.test(t)) throw new Error('not in vault');
  return { codeScreen: true };
});

// ---------------- items, copy
await step('04 create a login with username, password and authenticator key', async () => {
  await g.click('#newItemDropdown'); await sleep(300);
  await g.click({ text: '^Login$', tag: 'a,button,[role=menuitem]', within: '.cdk-overlay-container' }); await sleep(800);
  await g.fill({ label: '^Item name' }, 'Gate Login');
  // Folder: the vault's own drop-down (an overlay list, not a native <select>)
  await g.click({ label: '^Folder' }); await sleep(400);
  facts.folderDropdownVisible = await g.ev(`[...document.querySelectorAll('[role=listbox],[role=option]')].some(e => e.getBoundingClientRect().width > 0)`);
  facts.nativeSelectsInItemDialog = await g.ev(`document.querySelectorAll('${D} select').length`);
  await frameSave('dropdown-folder');
  await g.press('Escape'); await sleep(200);
  await g.fill({ label: '^Username' }, 'alice@example.test');
  await g.fill({ label: '^Password' }, 'Hunter2-gate-pass');
  await g.fill({ label: '^Authenticator key' }, 'JBSWY3DPEHPK3PXP');
  await g.click({ text: '^Save$', tag: 'button', within: D });
  await g.wait({ text: '^Gate Login$', tag: 'a,button' }, 10000);
  return { saved: true };
});
await step('05 copy username, password and one-time code', async () => {
  await g.click({ text: '^Gate Login$', tag: 'a,button' }); await sleep(1000);
  const out = {};
  out.username = await copyAndCapture('[aria-label="Copy username"]', (t) => t === 'alice@example.test');
  out.password = await copyAndCapture('[aria-label="Copy password"]', (t) => t === 'Hunter2-gate-pass');
  out.totp = await copyAndCapture('[aria-label="Copy verification code"]', async (t) => [-30000, 0, 30000].some((d) => totp('JBSWY3DPEHPK3PXP', Date.now() + d) === t));
  facts.copy = out;
  return out;
});
await step('06 generator copy', async () => {
  await g.press('Escape'); await sleep(400);
  await g.goto('https://vault.example.test/#/tools/generator'); await sleep(1500);
  await g.click('[aria-label="Generate password"]'); await sleep(400);
  const r = await copyAndCapture('[aria-label="Copy password"]', async (t) => t.length >= 5 && (await g.text()).includes(t));
  facts.copyGenerator = r; return r;
});

// ---------------- Send
await step('07 create a text Send and copy its link', async () => {
  await g.goto('https://vault.example.test/#/sends'); await sleep(1200); await clear();
  await g.click({ text: '^New$', tag: 'button' }); await sleep(300);
  await g.click({ text: '^Text$', within: '.cdk-overlay-container', tag: 'a,button,[role=menuitem]' }); await sleep(800);
  await frameSave('send-dialog');
  await g.fill({ label: '^Send name' }, 'Gate Send');
  await g.fill({ label: '^Text to share' }, 'send body text');
  await g.click({ label: '^Deletion date' }); await sleep(500); await frameSave('send-dropdown');
  facts.sendDropdownOptions = await g.ev(`[...document.querySelectorAll('[role=option]')].filter(e=>e.getBoundingClientRect().width>0).map(e=>e.innerText.trim())`);
  await g.press('Escape'); await sleep(200);
  await g.click({ text: '^Save$', tag: 'button' }); await sleep(2000);
  await g.wait({ text: 'Gate Send' }, 8000);
  await clear();
  facts.rowButtons = await g.ev(`[...document.querySelectorAll('tbody tr button, tbody tr a')].map(e=>(e.getAttribute('aria-label')||e.title||e.innerText||e.className).toString().trim().slice(0,40))`);
  const row = await g.rect({ css: 'tbody tr button[aria-haspopup], tbody tr button[title*=ption i], tbody tr button[aria-label*=ption i]' });
  if (!row) throw new Error('no row options button: ' + JSON.stringify(facts.rowButtons));
  await g.clickAt(row.x, row.y); await sleep(500); await frameSave('send-menu');
  facts.sendMenuItems = await g.ev(`[...document.querySelectorAll('.cdk-overlay-container [role=menuitem]')].map(e=>e.innerText.trim())`);
  const r = await copyAndCapture({ text: 'Copy Send link', within: '.cdk-overlay-container', tag: '[role=menuitem],button,a' }, (t) => /\/#\/send\//.test(t));
  facts.copySend = r; return { ...r, menu: facts.sendMenuItems };
});

// ---------------- Attachments
await step('08 attachment upload (file chooser + DOM.setFileInputFiles) and download', async () => {
  await g.goto('https://vault.example.test/#/vault'); await sleep(1200); await dismissWelcome(g); await clear();
  await g.click({ text: '^Gate Login$', tag: 'a,button' }); await sleep(900);
  await g.click({ text: '^Edit$', tag: 'button', within: D }); await sleep(900);
  await g.click({ text: '^Attachments$', tag: 'button' }); await sleep(800);
  g.events.length = 0;
  await g.click({ text: '^Choose file$', tag: 'button' });
  for (let i = 0; i < 30 && !g.events.some((e) => e.kind === 'Page.fileChooserOpened'); i++) await sleep(100);
  const fc = g.events.find((e) => e.kind === 'Page.fileChooserOpened'); if (!fc) throw new Error('no fileChooserOpened');
  facts.fileChooser = fc.params;
  await g.s('DOM.setFileInputFiles', { files: [att], backendNodeId: fc.params.backendNodeId });
  await sleep(300);
  await g.click({ text: '^Upload$', tag: 'button' });
  await g.wait({ text: 'Attachment saved' }, 10000).catch(() => {});
  await sleep(1500);
  await g.press('Escape'); await sleep(300); await g.press('Escape'); await sleep(300);
  await g.goto('https://vault.example.test/#/settings/preferences'); await sleep(800); await g.goto('https://vault.example.test/#/vault'); await sleep(1500); await dismissWelcome(g); await clear();
  await g.click({ text: '^Gate Login$', tag: 'a,button' }); await sleep(900);
  g.events.length = 0;
  await g.click('[aria-label="Download att-up.bin"]');
  for (let i = 0; i < 50 && !g.events.some((e) => e.kind === 'Browser.downloadProgress' && e.params.state === 'completed'); i++) await sleep(100);
  const begin = g.events.find((e) => e.kind === 'Browser.downloadWillBegin');
  const done = g.events.find((e) => e.kind === 'Browser.downloadProgress' && e.params.state === 'completed');
  if (!begin || !done) throw new Error('download did not complete: ' + JSON.stringify(g.events.map((e) => e.kind)));
  const file = readdirSync(`${ROOT}/dl`).map((f) => `${ROOT}/dl/${f}`)[0];
  const same = Buffer.compare(readFileSync(file), ATT) === 0;
  if (!same) throw new Error('downloaded bytes differ');
  facts.download = { suggestedFilename: begin.params.suggestedFilename, bytes: statSync(file).size, savedAs: 'guid name (allowAndName)' };
  return facts.download;
});

// ---------------- native select / popups
await step('09 native <select> anywhere in the vault? (route crawl + keyboard choice)', async () => {
  const routes = ['#/vault', '#/sends', '#/tools/generator', '#/tools/import', '#/tools/export', '#/settings/preferences', '#/settings/domain-rules', '#/settings/account', '#/settings/security/security-keys', '#/settings/security/device-management', '#/reports', '#/settings/security/password'];
  const found = {};
  for (const r of routes) {
    await g.goto('https://vault.example.test/' + r); await sleep(1300);
    found[r] = await g.ev(`({ select: document.querySelectorAll('select').length, combobox: document.querySelectorAll('[role=combobox], input[id$=-search]').length, nativeDatalist: document.querySelectorAll('datalist, input[type=date], input[type=time], input[type=datetime-local], input[type=color]').length })`);
  }
  facts.routeCrawl = found;
  // dialogs known to hold selects: invite member (org) and item types are checked in other steps
  const total = Object.values(found).reduce((a, x) => a + x.select, 0);
  facts.nativeSelectsTotal = total;
  const withSelect = Object.entries(found).find(([, x]) => x.select > 0);
  let kb = null;
  if (withSelect) {
    await g.goto('https://vault.example.test/' + withSelect[0]); await sleep(1300);
    const sel = await g.rect('select'); await g.clickAt(sel.x, sel.y); await sleep(600); await frameSave('native-select-open');
    await g.press('Escape');
    await g.ev(`window.__chg = 0; document.querySelector('select').addEventListener('change', () => window.__chg++); document.querySelector('select').focus()`);
    await g.press('ArrowDown'); await sleep(300);
    kb = await g.ev('window.__chg');
  }
  return { nativeSelectsTotal: total, firstRouteWithSelect: withSelect?.[0] ?? null, changeFiredByKeyboard: kb, routes: found };
});
await step('10 paste and accented/dead-key text via Input.insertText / imeSetComposition', async () => {
  await g.goto('https://vault.example.test/#/vault'); await sleep(1200); await dismissWelcome(g); await clear();
  await g.click('#newItemDropdown'); await sleep(300);
  await g.click({ text: '^Login$', tag: 'a,button,[role=menuitem]', within: '.cdk-overlay-container' }); await sleep(700);
  await g.click({ label: '^Item name' });
  await g.s('Input.insertText', { text: 'Pasted Zoë àéü ß ñ' });
  await g.s('Input.imeSetComposition', { text: '^', selectionStart: 1, selectionEnd: 1 });
  await g.s('Input.insertText', { text: 'ê' });
  const v = await g.ev(`document.activeElement.value`);
  if (v !== 'Pasted Zoë àéü ß ñê') throw new Error('value=' + v);
  await g.click({ text: '^Cancel$', tag: 'button', within: D }); await sleep(500);
  return { value: v };
});

// ---------------- organization and Secrets Manager
let orgId;
await step('11 create a company organization (Secrets Manager available)', async () => {
  await g.goto('https://vault.example.test/#/create-organization'); await sleep(1500);
  await g.fill({ label: '^Organization name' }, 'Gate Org');
  await g.fill({ label: '^(Billing )?Email' }, EMAIL);
  await g.click({ text: '^Submit$', tag: 'button' });
  for (let i = 0; i < 60 && !/organizations\/[0-9a-f-]{36}/.test(await g.ev('location.href')); i++) await sleep(300);
  orgId = (await g.ev('location.href')).match(/organizations\/([0-9a-f-]{36})/)?.[1];
  if (!orgId) throw new Error('no org id; url=' + (await g.ev('location.href')));
  return { orgId: 'created' };
});
await step('12 Secrets Manager: project, secret, reveal, copy', async () => {
  await g.goto(`https://vault.example.test/#/sm/${orgId}/projects`); await sleep(2500); await clear();
  await g.click('[data-testid=smNewProject]'); await sleep(700);
  await g.fill(`${D} [data-testid=smProjectName]`, 'Gate project');
  await g.click({ text: '^Save$', tag: 'button', within: D }); await sleep(1500);
  await g.goto(`https://vault.example.test/#/sm/${orgId}/secrets`); await sleep(2000); await clear();
  await g.click('[data-testid=smNewSecret]'); await sleep(800);
  await g.fill(`${D} [data-testid=smSecretKey]`, 'GATE_DB_PASSWORD');
  await g.fill(`${D} [data-testid=smSecretValue]`, 'sm-gate-value-123');
  await g.click(`${D} input[type=checkbox]`); await sleep(200);
  await frameSave('sm-secret-dialog');
  await g.click({ text: '^Save$', tag: 'button', within: D }); await sleep(1800);
  await g.click({ css: '[data-testid=smSecretName]' }); await sleep(900);
  await g.click('[data-testid=smToggleValue]'); await sleep(300);
  const v = await g.ev(`document.querySelector('[data-testid=smSecretValue]').value`);
  if (v !== 'sm-gate-value-123') throw new Error('secret did not decrypt: ' + v);
  await frameSave('sm-secret-revealed');
  const r = await copyAndCapture('[data-testid=smCopyValue]', (t) => t === 'sm-gate-value-123');
  facts.copySM = r; return r;
});

// ---------------- latency
const chromePids = () => readdirSync('/proc').filter((p) => /^\d+$/.test(p)).filter((p) => { try { return readFileSync(`/proc/${p}/cmdline`, 'utf8').includes(`${ROOT}/profile`); } catch { return false; } });
const ticks = () => chromePids().reduce((a, p) => { try { const f = readFileSync(`/proc/${p}/stat`, 'utf8').split(') ')[1].split(' '); return a + +f[11] + +f[12]; } catch { return a; } }, 0);
async function measureKeys(n = 120) {
  await g.goto('https://vault.example.test/#/vault'); await sleep(1200); await dismissWelcome(g); await clear();
  await g.click('#newItemDropdown'); await sleep(300);
  await g.click({ text: '^Login$', tag: 'a,button,[role=menuitem]', within: '.cdk-overlay-container' }); await sleep(800);
  await g.click({ label: '^Item name' });
  await g.ev(`(() => { const s = document.createElement('style'); s.textContent='*{caret-color:transparent !important}'; document.head.append(s); })()`);
  await sleep(1200);
  const lat = []; const chars = 'abcdefghijklmnopqrstuvwxyz0123456789';
  for (let i = 0; i < n; i++) {
    const ch = chars[i % chars.length];
    await sleep(120 + (i * 37) % 90);
    const t0 = performance.now();
    const pDown = g.s('Input.dispatchKeyEvent', { type: 'keyDown', key: ch, code: /\d/.test(ch) ? `Digit${ch}` : `Key${ch.toUpperCase()}`, text: ch, windowsVirtualKeyCode: ch.toUpperCase().charCodeAt(0) });
    const f = await Promise.all([g.nextFrameChanged(t0, 2000), pDown]).then((x) => x[0]);
    g.s('Input.dispatchKeyEvent', { type: 'keyUp', key: ch, code: `Key${ch.toUpperCase()}`, windowsVirtualKeyCode: ch.toUpperCase().charCodeAt(0) });
    if (f) lat.push(f.t - t0);
  }
  return lat;
}
async function measureClicks(n = 40) {
  await g.press('Escape'); await sleep(300);
  await g.goto('https://vault.example.test/#/vault'); await sleep(1500); await dismissWelcome(g);
  const lat = [];
  const nb = await g.rect('#newItemDropdown');
  for (let i = 0; i < n; i++) {
    await sleep(500);
    const t0 = performance.now();
    await g.s('Input.dispatchMouseEvent', { type: 'mousePressed', x: nb.x, y: nb.y, button: 'left', buttons: 1, clickCount: 1 });
    await g.s('Input.dispatchMouseEvent', { type: 'mouseReleased', x: nb.x, y: nb.y, button: 'left', buttons: 0, clickCount: 1 });
    const f = await g.nextFrameChanged(t0, 2000); if (f) lat.push(f.t - t0);
  }
  await g.press('Escape');
  return lat;
}
async function measureHover(n = 30) { // mouse move over sidebar items; hover colour change
  await g.goto('https://vault.example.test/#/vault'); await sleep(1500); await dismissWelcome(g);
  const ys = [117, 157, 197, 237]; const lat = [];
  for (let i = 0; i < n; i++) {
    await sleep(300);
    const t0 = performance.now();
    await g.s('Input.dispatchMouseEvent', { type: 'mouseMoved', x: 100 + (i % 5), y: ys[i % ys.length] });
    const f = await g.nextFrameChanged(t0, 2000); if (f) lat.push(f.t - t0);
  }
  return lat;
}
let sharpMod; try { sharpMod = createRequire(`${process.env.WARDEN_WORKER_DIR}/tests/node_modules/`)('sharp'); } catch {}
{ const scale = SCALE;
  await step(`13 input-to-picture latency at 1280x800 scale ${scale}`, async () => {
    const la0 = readFileSync('/proc/loadavg', 'utf8').split(' ').slice(0, 3).join(' ');
    const c0 = ticks(); const w0 = performance.now(); const f0 = g.frames;
    const keys = await measureKeys(); const clicks = await measureClicks(); const hover = await measureHover();
    if (keys.length !== 120 || clicks.length !== 40 || hover.length !== 30) throw new Error(`samples without a changed frame: keys ${keys.length}/120, clicks ${clicks.length}/40, hover ${hover.length}/30`);
    const secs = (performance.now() - w0) / 1000; const cpu = (ticks() - c0) / 100;
    const la1 = readFileSync('/proc/loadavg', 'utf8').split(' ').slice(0, 3).join(' ');
    // PNG decode cost for the frame Teams would decode
    let decode = null;
    if (sharpMod && g.lastFrame) { const buf = Buffer.from(g.lastFrame.data, 'base64'); const ts = []; for (let i = 0; i < 20; i++) { const t = performance.now(); await sharpMod(buf).raw().toBuffer(); ts.push(performance.now() - t); } decode = { ...stats(ts), bytes: buf.length, size: dims(g.lastFrame.data) }; }
    const r = { scale, keys: stats(keys), clicks: stats(clicks), hover: stats(hover), all: stats([...keys, ...clicks, ...hover]), frames: g.frames - f0, chromeCpuSecPerWallSec: +(cpu / secs).toFixed(2), loadavgBefore: la0, loadavgAfter: la1, nproc: 16, pngDecodeMs: decode };
    facts['latency' + scale] = r;
    if (r.all.p95 > 100) throw new Error('p95 over 100 ms: ' + JSON.stringify(r));
    return r;
  });
}

// ---------------- legibility pictures (screencast frames, what Teams would show)
{ const scale = SCALE;
  await step(`14 legibility frames at scale ${scale}`, async () => {
    await g.goto('https://vault.example.test/#/vault'); await sleep(1500); await dismissWelcome(g);
    const out = {};
    out.vault = await frameSave(`legible-vault-s${scale}`);
    out.frameSizeVault = dims(g.lastFrame.data);
    await g.click({ text: '^Gate Login$', tag: 'a,button' }); await sleep(900);
    out.item = await frameSave(`legible-item-s${scale}`);
    out.frameSize = dims(g.lastFrame.data);
    return out;
  });
}

await step('15 secondary copy path: read the headless browser clipboard after a copy', async () => {
  await g.goto('https://vault.example.test/#/vault'); await sleep(1200); await dismissWelcome(g); await clear();
  await g.b.send('Browser.grantPermissions', { permissions: ['clipboardReadWrite', 'clipboardSanitizedWrite'], origin: 'https://vault.example.test' });
  await g.click({ text: '^Gate Login$', tag: 'a,button' }); await sleep(900);
  await g.click('[aria-label="Copy password"]'); await sleep(500);
  const got = await g.ev(`navigator.clipboard.readText().then(t => ({ ok: true, t }), e => ({ ok: false, e: String(e) }))`);
  facts.readTextAfterCopy = got.ok ? { equal: got.t === 'Hunter2-gate-pass' } : got;
  return facts.readTextAfterCopy;
});

// ---------------- what else was seen
facts.dialogsOpened = g.events.filter((e) => e.kind === 'Page.javascriptDialogOpening').map((e) => e.params.type);
facts.targetsCreated = g.events.filter((e) => e.kind === 'Target.targetCreated').map((e) => e.params.targetInfo.type + ':' + e.params.targetInfo.url.replace(/[?#].*/, ''));
facts.failedRequests = [...failedReqs];
{ let kb = 0; for (const p of chromePids()) { try { kb += +readFileSync(`/proc/${p}/smaps_rollup`, 'utf8').match(/Pss:\s+(\d+)/)[1]; } catch {} } facts.chromePssMB = Math.round(kb / 1024); facts.chromeProcesses = chromePids().length; }
const out = { scale: SCALE, results, facts, when: new Date().toISOString(), chrome: '159.0.8154.112' };
writeFileSync(`${ROOT}/result-s${SCALE}.json`, JSON.stringify(out, null, 2));
console.log('\nSUMMARY'); for (const r of results) console.log(r.ok ? 'PASS' : 'FAIL', r.name);
await g.close();
