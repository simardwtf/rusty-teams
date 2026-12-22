// Gate-only: the pinned web vault refuses http API URLs, so show the plain-http loopback fixture as
// https://vault.example.test (Chromium maps the name to this proxy). Forwards to 127.0.0.1:18787 only.
import https from 'node:https';
import http from 'node:http';
import { readFileSync } from 'node:fs';
const dir = process.env.CERT_DIR || '/tmp/warden-gate/cert';
const srv = https.createServer({ key: readFileSync(`${dir}/k.pem`), cert: readFileSync(`${dir}/c.pem`) }, (req, res) => {
  const up = http.request({ host: '127.0.0.1', port: 18787, method: req.method, path: req.url, headers: { ...req.headers, host: 'vault.example.test', 'accept-encoding': 'identity' } }, (r) => {
    // The Worker builds absolute URLs from the scheme it sees (http, behind this proxy). A real
    // deployment sits behind https, so say https in JSON bodies.
    if (/json/.test(r.headers['content-type'] || '')) {
      const chunks = []; r.on('data', (c) => chunks.push(c));
      r.on('end', () => {
        const body = Buffer.from(Buffer.concat(chunks).toString().replaceAll('http://vault.example.test', 'https://vault.example.test'));
        const h = { ...r.headers, 'content-length': body.length }; delete h['content-encoding'];
        res.writeHead(r.statusCode, h); res.end(body);
      });
    } else { res.writeHead(r.statusCode, r.headers); r.pipe(res); }
  });
  up.on('error', () => { res.writeHead(502); res.end(); });
  req.pipe(up);
});
srv.on('upgrade', (_req, sock) => sock.destroy());
srv.listen(18790, '127.0.0.1', () => console.log('tls proxy on 127.0.0.1:18790'));
