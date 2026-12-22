// Minimal Chrome DevTools Protocol client over --remote-debugging-pipe (fd 3 -> browser, fd 4 <- browser).
// Messages are JSON separated by NUL. No TCP port is ever opened.
import { spawn } from 'node:child_process';
import { EventEmitter } from 'node:events';

export class Browser extends EventEmitter {
  static async launch({ profile, home, args = [], chrome = '/usr/bin/google-chrome' }) {
    const b = new Browser();
    b.proc = spawn(chrome, [
      '--headless=new', '--remote-debugging-pipe', `--user-data-dir=${profile}`,
      '--no-first-run', '--no-default-browser-check', '--disable-extensions', '--disable-sync',
      '--password-store=basic', '--disable-features=PasswordManagerOnboarding,Translate',
      '--window-size=1280,800', ...args, 'about:blank',
    ], { stdio: ['ignore', 'ignore', 'pipe', 'pipe', 'pipe'], env: { ...process.env, HOME: home, XDG_CONFIG_HOME: `${home}/.config`, XDG_CACHE_HOME: `${home}/.cache` } });
    b.proc.stderr.on('data', (d) => b.emit('stderr', d.toString()));
    b.out = b.proc.stdio[3]; b.inp = b.proc.stdio[4];
    let buf = Buffer.alloc(0);
    b.inp.on('data', (d) => {
      buf = Buffer.concat([buf, d]);
      let i;
      while ((i = buf.indexOf(0)) >= 0) {
        const msg = JSON.parse(buf.subarray(0, i).toString());
        buf = buf.subarray(i + 1);
        b.#dispatch(msg);
      }
    });
    return b;
  }
  #id = 0; #pending = new Map();
  #dispatch(m) {
    if (m.id !== undefined) {
      const p = this.#pending.get(m.id); this.#pending.delete(m.id);
      if (m.error) p.reject(new Error(`${p.method}: ${m.error.message}`)); else p.resolve(m.result);
    } else this.emit('event', m);
  }
  send(method, params = {}, sessionId) {
    const id = ++this.#id;
    const msg = { id, method, params, ...(sessionId ? { sessionId } : {}) };
    return new Promise((resolve, reject) => {
      this.#pending.set(id, { resolve, reject, method });
      this.out.write(JSON.stringify(msg) + '\0');
    });
  }
  close() { this.proc.kill('SIGTERM'); }
}
