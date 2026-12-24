'use strict';

// 只在回环模拟 access tcp 和交互式登录。真实 Access 授权必须另行验收。
const fs = require('node:fs');
const net = require('node:net');
const path = require('node:path');

const args = process.argv.slice(2);
const dir = process.env.HOME;

if (Object.keys(process.env).some((key) => /^(TUNNEL_|CF_|CLOUDFLARE_|NODE_OPTIONS|HTTP_PROXY|HTTPS_PROXY)/i.test(key))) {
  process.exit(2);
}
if (args[0] === '--version') {
  console.log('cloudflared version 2026.12.2 (synthetic)');
  process.exit(0);
}
if (!path.isAbsolute(dir) || args[0] !== 'access') process.exit(3);

function options() {
  const file = path.join(dir, 'script.json');
  return fs.existsSync(file) ? JSON.parse(fs.readFileSync(file, 'utf8')) : {};
}

function report(extra) {
  const line = JSON.stringify({ args, pid: process.pid, parent: process.ppid, ...extra });
  fs.appendFileSync(path.join(dir, 'runs.jsonl'), line + '\n');
}

function hint(code) {
  const text = {
    browser: 'Please open the following URL and log in with your Cloudflare account:',
    login: 'A browser window should have opened at the following URL:',
    denied: 'ERR Access denied',
    fail: 'ERR failed to connect to origin',
  }[code];
  if (text) process.stderr.write(text + '\nhttps://access.example.test/private-onetime-link\n');
}

function serve(client) {
  fs.appendFileSync(path.join(dir, 'connections'), '1\n');
  const { forward, error } = options();
  client.on('error', () => {});
  if (error) {
    hint(error);
    return client.end();
  }
  if (!forward) return client.pipe(client);
  const upstream = net.connect({ host: '127.0.0.1', port: forward, allowHalfOpen: true });
  upstream.on('error', () => client.destroy());
  client.on('error', () => upstream.destroy());
  client.pipe(upstream).pipe(client);
}

if (args[1] === 'login') {
  const { login } = options();
  report({ login });
  hint(login);
  if (login === 'fail' || login === 'denied') process.exitCode = 1;
  else if (login === 'hang' || login === 'browser') setInterval(() => {}, 1000);
  else process.stdout.write('synthetic-secret-jwt\n');
} else if (args[1] === 'tcp') {
  const { crash, hang, stubborn } = options();
  if (stubborn) process.on('SIGTERM', () => {});
  if (crash) process.exit(1);
  if (hang) {
    report({ pending: true });
    setInterval(() => {}, 1000);
  } else {
    const [host, port] = args[args.indexOf('--url') + 1].split(':');
    if (host !== '127.0.0.1') process.exit(4);
    process.stderr.write('INF Start Websocket listener host=127.0.0.1:0\n');
    const server = net.createServer({ allowHalfOpen: true }, serve);
    server.listen(Number(port), host, () => report({ port: server.address().port }));
  }
} else {
  process.exitCode = 5;
}
