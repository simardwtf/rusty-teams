// A page driven only through CDP: screencast frames, Input.*, DOM.setFileInputFiles, downloads.
import { Browser } from './cdp.mjs';
import { createHash } from 'node:crypto';
import { mkdirSync, writeFileSync } from 'node:fs';

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const now = () => performance.now();

export class Gate {
  static async start({ root, scale = 1, width = 1280, height = 800, hook = '', downloads, args = [] }) {
    const g = new Gate();
    g.root = root; g.shots = `${root}/shots`; mkdirSync(g.shots, { recursive: true });
    mkdirSync(`${root}/home`, { recursive: true });
    g.b = await Browser.launch({
      profile: `${root}/profile`, home: `${root}/home`,
      args: ['--host-resolver-rules=MAP vault.example.test 127.0.0.1:18790, MAP * ~NOTFOUND', '--ignore-certificate-errors', ...(scale !== 1 ? [`--force-device-scale-factor=${scale}`] : []), ...args],
    });
    g.events = []; g.log = [];
    g.b.on('event', (e) => g.#onEvent(e));
    const { targetId } = await g.b.send('Target.createTarget', { url: 'about:blank' });
    g.targetId = targetId;
    const { sessionId } = await g.b.send('Target.attachToTarget', { targetId, flatten: true });
    g.sid = sessionId;
    g.width = width; g.height = height; g.scale = scale;
    await g.s('Page.enable'); await g.s('Runtime.enable'); await g.s('DOM.enable');
    // Screencast frames follow the browser's own device scale factor (set by the launch flag), not the emulated one.
    await g.s('Emulation.setDeviceMetricsOverride', { width, height, deviceScaleFactor: scale !== 1 ? 0 : 1, mobile: false });
    await g.s('Target.setAutoAttach', { autoAttach: true, waitForDebuggerOnStart: false, flatten: true }).catch(() => {});
    await g.b.send('Target.setDiscoverTargets', { discover: true });
    await g.s('Page.setInterceptFileChooserDialog', { enabled: true });
    if (downloads) {
      mkdirSync(downloads, { recursive: true });
      await g.b.send('Browser.setDownloadBehavior', { behavior: 'allowAndName', downloadPath: downloads, eventsEnabled: true });
    }
    await g.s('Runtime.addBinding', { name: '__gateCopy' });
    if (hook) await g.s('Page.addScriptToEvaluateOnNewDocument', { source: hook });
    g.frames = 0; g.lastFrame = null; g.frameWaiters = [];
    return g;
  }
  s(m, p) { return this.b.send(m, p, this.sid); }
  #onEvent(e) {
    const { method, params } = e;
    if (method === 'Page.screencastFrame' && e.sessionId === this.sid) {
      const t = now();
      this.s('Page.screencastFrameAck', { sessionId: params.sessionId }).catch(() => {});
      this.frames++;
      const hash = createHash('md5').update(params.data).digest('hex');
      const f = { t, data: params.data, hash, changed: hash !== this.lastFrame?.hash };
      this.lastFrame = f;
      for (const w of this.frameWaiters.splice(0)) w(f);
      return;
    }
    if (method === 'Runtime.bindingCalled') { this.events.push({ kind: 'binding', ...params, at: Date.now() }); return; }
    const interesting = ['Page.javascriptDialogOpening', 'Page.fileChooserOpened', 'Target.targetCreated', 'Page.downloadWillBegin',
      'Browser.downloadWillBegin', 'Browser.downloadProgress', 'Page.windowOpen', 'Page.frameNavigated', 'Inspector.targetCrashed', 'Page.screencastVisibilityChanged', 'Fetch.authRequired'];
    if (interesting.includes(method)) this.events.push({ kind: method, params, at: Date.now() });
  }
  nextFrameChanged(afterT, timeout = 2000) {
    return new Promise((res) => {
      const to = setTimeout(() => { const i = this.frameWaiters.indexOf(check); if (i >= 0) this.frameWaiters.splice(i, 1); res(null); }, timeout);
      const check = (f) => { if (f.t >= afterT && f.changed) { clearTimeout(to); res(f); } else this.frameWaiters.push(check); };
      this.frameWaiters.push(check);
    });
  }
  async startScreencast() {
    await this.s('Page.startScreencast', { format: 'png', everyNthFrame: 1 });
  }
  nextFrame(afterT, timeout = 2000) {
    return new Promise((res) => {
      const to = setTimeout(() => res(null), timeout);
      const check = (f) => { if (f.t >= afterT) { clearTimeout(to); res(f); } else this.frameWaiters.push(check); };
      if (this.lastFrame && this.lastFrame.t >= afterT) { clearTimeout(to); res(this.lastFrame); } else this.frameWaiters.push(check);
    });
  }
  async ev(expr, { awaitPromise = true } = {}) {
    const r = await this.s('Runtime.evaluate', { expression: expr, returnByValue: true, awaitPromise, userGesture: true });
    if (r.exceptionDetails) throw new Error(`eval: ${r.exceptionDetails.exception?.description || r.exceptionDetails.text}`);
    return r.result.value;
  }
  async goto(url) { await this.s('Page.navigate', { url }); await sleep(800); }
  async shot(name) {
    const r = await this.s('Page.captureScreenshot', { format: 'png' });
    writeFileSync(`${this.shots}/${name}.png`, Buffer.from(r.data, 'base64'));
  }
  // Locate: css selector, or {text, tag} - first visible element whose own text matches.
  async rect(q) {
    const expr = `(${((q) => {
      const vis = (e) => { const r = e.getBoundingClientRect(); const cs = getComputedStyle(e); return r.width > 0 && r.height > 0 && cs.visibility !== 'hidden' && cs.display !== 'none'; };
      let els;
      if (typeof q === 'string') els = [...document.querySelectorAll(q)];
      else if (q.css) els = [...document.querySelectorAll(q.css)];
      else if (q.label) { const re = new RegExp(q.label, 'i'); els = [...document.querySelectorAll('label')].filter((l) => re.test(l.innerText)).map((l) => document.getElementById(l.htmlFor) || l.querySelector('input,textarea,select')).filter(Boolean); }
      else {
        const re = new RegExp(q.text, 'i');
        els = [...(q.within ? document.querySelector(q.within) || document : document).querySelectorAll(q.tag || 'button,a,[role=button],[role=menuitem],[role=tab],label,li,span,div,td,th,h1,h2,h3,option')]
          .filter((e) => re.test((e.innerText || e.textContent || '').trim()) && (e.innerText || '').trim().length < (q.max || 80));
        // innermost first
        els = els.filter((e) => !els.some((o) => o !== e && e.contains(o)));
      }
      els = els.filter(vis);
      const e = els[(q.nth || 0)] || els[0];
      if (!e) return null;
      e.scrollIntoView({ block: 'center', inline: 'center' });
      const r = e.getBoundingClientRect();
      return { x: r.x + r.width / 2, y: r.y + r.height / 2, w: r.width, h: r.height, tag: e.tagName, text: (e.innerText || '').slice(0, 40) };
    }).toString()})(${JSON.stringify(q)})`;
    return this.ev(expr);
  }
  async wait(q, timeout = 15000) {
    const t0 = now();
    for (;;) {
      const r = await this.rect(q);
      if (r) return r;
      if (now() - t0 > timeout) throw new Error(`timeout waiting for ${JSON.stringify(q)}`);
      await sleep(150);
    }
  }
  async mouseMove(x, y) { await this.s('Input.dispatchMouseEvent', { type: 'mouseMoved', x, y }); }
  async clickAt(x, y) {
    await this.s('Input.dispatchMouseEvent', { type: 'mouseMoved', x, y });
    await this.s('Input.dispatchMouseEvent', { type: 'mousePressed', x, y, button: 'left', buttons: 1, clickCount: 1 });
    await this.s('Input.dispatchMouseEvent', { type: 'mouseReleased', x, y, button: 'left', buttons: 0, clickCount: 1 });
  }
  async click(q, timeout) { const r = await this.wait(q, timeout); await sleep(60); const r2 = await this.rect(q) || r; await this.clickAt(r2.x, r2.y); return r2; }
  async key(key, { code, vk, text, modifiers = 0 } = {}) {
    const base = { key, code: code || key, windowsVirtualKeyCode: vk, nativeVirtualKeyCode: vk, modifiers };
    await this.s('Input.dispatchKeyEvent', { type: text ? 'keyDown' : 'rawKeyDown', ...base, ...(text ? { text } : {}) });
    await this.s('Input.dispatchKeyEvent', { type: 'keyUp', ...base });
  }
  async typeChar(ch) {
    const up = ch.toUpperCase();
    const vk = /[a-z0-9]/i.test(ch) ? up.charCodeAt(0) : undefined;
    await this.key(ch, { code: /[a-z]/i.test(ch) ? `Key${up}` : /\d/.test(ch) ? `Digit${ch}` : undefined, vk, text: ch });
  }
  async type(str) { for (const ch of str) await this.typeChar(ch); }
  async press(name, modifiers = 0) {
    const map = { Enter: [13, 'Enter', '\r'], Tab: [9, 'Tab'], Escape: [27, 'Escape'], Backspace: [8, 'Backspace'], ArrowDown: [40, 'ArrowDown'], ArrowUp: [38, 'ArrowUp'], Space: [32, 'Space', ' '] };
    const [vk, code, text] = map[name];
    await this.key(name === 'Space' ? ' ' : name, { code, vk, text, modifiers });
  }
  async fill(q, text) { await this.click(q); await this.ev('document.activeElement && document.activeElement.select && document.activeElement.select()'); await this.type(text); }
  async uploadTo(selector, files) {
    const { root } = await this.s('DOM.getDocument', { depth: 0 });
    const { nodeId } = await this.s('DOM.querySelector', { nodeId: root.nodeId, selector });
    if (!nodeId) throw new Error('no node ' + selector);
    await this.s('DOM.setFileInputFiles', { nodeId, files });
  }
  async text() { return this.ev('document.body.innerText'); }
  async close() { this.b.close(); await sleep(300); }
}
