'use strict';

// 内置 UU 组件的测试替身：机器接口与 uu-client 相同，不连接任何 UU 服务。行为由状态
// 目录里的 script.json 决定，运行中可以改写；未写的字段取正常值。
const fs = require('node:fs');
const net = require('node:net');
const path = require('node:path');
const { createInterface } = require('node:readline');

const NORMAL = {
  identity: 'authorized', session: 'connected', route: 'p2p', target_state: 'accepted', device_online: true, error: null,
  devices: [{ id: 'linux-1', name: '书房 Linux', online: true }, { id: 'linux-2', online: false }],
};

function emit(event) {
  fs.writeSync(1, JSON.stringify(event) + '\n');
}

function fail(code) {
  emit({ event: 'error', code, message: `synthetic ${code}` });
  process.exit(1);
}

function run(dir, script, options) {
  const connections = new Set();
  let current = script();
  let generation = current.session === 'connected' ? 1 : 0;
  let asked = 0;
  fs.appendFileSync(path.join(dir, 'runs'), `${process.pid}\n`);
  if (current.fail) fail(current.fail);

  const server = net.createServer({ allowHalfOpen: true }, (client) => {
    client.on('error', () => {});
    if (current.session !== 'connected' || current.target_state !== 'accepted') return client.resetAndDestroy();
    const upstream = net.connect({ port: current.forward, host: '127.0.0.1', allowHalfOpen: true });
    for (const [from, to] of [[client, upstream], [upstream, client]]) {
      connections.add(from);
      from.pipe(to);
      from.on('error', () => to.destroy());
      from.once('close', () => connections.delete(from));
    }
  });
  const report = () => {
    const { identity, session, route, target_state, device_online, error } = current;
    emit({
      event: 'state', asked,
      state: {
        role: 'client', version: 'test', control: 1, listen: `127.0.0.1:${server.address().port}`, generation,
        device: options.device, target: options.target, identity, session, route, target_state, device_online, error,
        retry_at: session === 'reconnecting' ? Date.now() + 1000 : null,
        channels: current.channels,
        streams: { active: connections.size / 2, connecting: 0, draining: 0, ...current.streams },
      },
    });
  };
  if (!current.hang) server.listen(0, '127.0.0.1', report);

  const applied = () => fs.writeFileSync(path.join(dir, 'applied'), JSON.stringify(current));
  let text = JSON.stringify(current);
  setInterval(() => {
    const next = script();
    if (JSON.stringify(next) === text) return;
    text = JSON.stringify(next);
    if (next.crash && !current.crash) process.kill(process.pid, 'SIGKILL');
    if (next.session === 'connected' && current.session !== 'connected') generation++;
    if (next.session !== 'connected') for (const socket of connections) socket.resetAndDestroy();
    current = next;
    report();
    applied();
  }, 10);
  const quit = () => { if (!current.stubborn) process.exit(0); };
  createInterface({ input: process.stdin }).on('line', () => { asked++; report(); }).once('close', quit);
  process.on('SIGTERM', quit);
}

function login(script) {
  emit({ event: 'qr', width: 21, modules: '01'.repeat(220) + '1' });
  let scanned = false;
  setInterval(() => {
    const { scan, fail: code } = script();
    if (code) fail(code);
    if (scan && !scanned) emit({ event: 'progress', state: 'scanned' });
    scanned ||= !!scan;
    if (scan === 'confirmed') {
      emit({ event: 'result', data: { state: 'authorized' } });
      process.exit(0);
    }
  }, 10);
  process.stdin.resume().once('end', () => fail('cancelled'));
}

function main(argv) {
  const [json, flag, dir, command, ...rest] = argv;
  if (json !== '--json' || flag !== '--state-dir' || !path.isAbsolute(dir)) return fail('invalid_config');
  if (process.env.TUNNEL_TOKEN || process.env.HOME) return fail('leaked_environment');
  const options = {};
  for (let i = 0; i < rest.length; i += 2) options[rest[i].slice(2)] = rest[i + 1];
  const file = path.join(dir, 'script.json');
  const script = () => ({ ...NORMAL, ...(fs.existsSync(file) && JSON.parse(fs.readFileSync(file, 'utf8'))) });
  if (command === 'version') {
    return emit({ event: 'result', data: { name: 'uu-client', version: 'test', control: 1, ...script().version } });
  }
  if (command === 'run') return run(dir, script, options);
  if (command === 'login') return login(script);
  const { devices, identity, fail: code } = script();
  if (code) return fail(code);
  if (command === 'devices') return emit({ event: 'result', data: { devices } });
  if (command === 'logout') return emit({ event: 'result', data: { state: 'login_required' } });
  if (command === 'status') return emit({ event: 'result', data: { role: 'client', session: 'stopped', identity } });
  return fail('invalid_config');
}

main(process.argv.slice(2));
