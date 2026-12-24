'use strict';

const net = require('node:net');
const fs = require('node:fs');
const { join } = require('node:path');
const { once } = require('node:events');
const { fork } = require('node:child_process');
const { readPid, clearStale, controlAddress, connectControl } = require('../core/src/control/channel.js');
const { configFile, root, state, readSettings } = require('./settings.js');
const { roles, Service } = require('./services.js');

const pidFile = join(state, 'manager.pid');
const commands = ['status', 'stop', 'start', 'restart'];

function request(action, role) {
  const pid = readPid(pidFile);
  if (!pid) return;
  return new Promise((resolve, reject) => {
    const socket = connectControl(pidFile, pid);
    let response = '';
    let connected = false;
    socket.setEncoding('utf8');
    socket.setTimeout(35_000, () => socket.destroy(new Error('监管请求超时，请查询状态')));
    socket.once('connect', () => {
      connected = true;
      socket.end(JSON.stringify({ root, configFile, pidFile, action, role }));
    });
    socket.on('data', (data) => { response += data; });
    socket.once('end', () => {
      try {
        const result = JSON.parse(response);
        if (result.error) reject(new Error(result.error));
        else resolve(result);
      } catch { reject(new Error('监管应答不完整，请查询状态')); }
    });
    socket.on('error', (error) => {
      if (!connected && ['ECONNREFUSED', 'ENOENT'].includes(error.code)) resolve();
      else reject(error);
    });
  });
}

function detach(role) {
  return new Promise((resolve, reject) => {
    const log = fs.openSync(join(state, 'manager.log'), 'a', 0o600);
    const child = fork(__filename, role ? [role] : [], {
      execPath: join(root, 'lib/native-node'), detached: true, stdio: ['ignore', log, log, 'ipc'],
    });
    fs.closeSync(log);
    const timeout = setTimeout(() => {
      child.kill('SIGTERM');
      reject(new Error('监管启动超时'));
    }, 30_000);
    child.once('error', reject);
    child.once('exit', () => {
      clearTimeout(timeout);
      reject(new Error('监管启动失败，详见 ' + join(state, 'manager.log')));
    });
    child.once('message', (message) => {
      clearTimeout(timeout);
      if (child.connected) child.disconnect();
      child.unref();
      if (message.error) reject(new Error(message.error));
      else resolve(message);
    });
  });
}

async function snapshot(services, role) {
  const names = role ? [role] : roles;
  const components = {};
  await Promise.all(names.map(async (name) => {
    components[name] = await services[name].snapshot();
  }));
  return components;
}

function makeServices(config) {
  return Object.fromEntries(roles.map((name) => [name, new Service(name, config)]));
}

async function serve(initialRole, report) {
  fs.mkdirSync(state, { recursive: true, mode: 0o700 });
  const pid = readPid(pidFile);
  if (pid) await clearStale(pidFile, pid, () => request('status'));
  const services = makeServices(readSettings());
  const all = Object.values(services).filter((item) => item.enabled);
  // 使用相对套接字名，避免长状态目录超出 sockaddr_un。
  process.chdir(state);
  let closing = false;
  let queue = Promise.resolve();
  const server = net.createServer({ allowHalfOpen: true }, (socket) => {
    let body = '';
    socket.setTimeout(5000, () => socket.destroy());
    socket.setEncoding('utf8');
    socket.on('error', () => socket.destroy());
    socket.on('data', (data) => { body += data; });
    socket.once('end', async () => {
      socket.setTimeout(0);
      try {
        const query = JSON.parse(body);
        if (query.root !== root || query.pidFile !== pidFile || query.configFile !== configFile) {
          throw new Error('监管实例归属不符，请使用原程序和原状态目录停止服务');
        }
        if (!commands.includes(query.action) || (query.role !== undefined && !roles.includes(query.role))) {
          throw new Error('未知监管请求');
        }
        socket.end(JSON.stringify(await enqueue(query.action, query.role)));
      } catch (error) { socket.end(JSON.stringify({ error: error.message })); }
    });
  });

  async function apply(action, role) {
    if (closing) throw new Error('服务正在停止');
    const selected = role ? [services[role]] : all;
    if (action === 'stop' || action === 'restart') {
      await Promise.all(selected.map((item) => item.stop()));
    }
    const errors = [];
    if (action === 'start' || action === 'restart') {
      for (const service of selected) {
        try { await service.start(); }
        catch (error) {
          errors.push(error.message);
          if (service.role === 'server') break;
        }
      }
    }
    const components = await snapshot(services, role);
    if (!all.some((item) => item.worker || item.timer || item.checking)) {
      closing = true;
      if (readPid(pidFile) === process.pid) fs.unlinkSync(pidFile);
      server.close();
    }
    return { manager: closing ? null : process.pid, components, errors };
  }

  function enqueue(action, role) {
    const result = queue.then(() => apply(action, role));
    queue = result.catch(() => {});
    return result;
  }

  server.listen(controlAddress(process.pid));
  await once(server, 'listening');
  try {
    fs.writeFileSync(pidFile, process.pid + '\n', { flag: 'wx', mode: 0o600 });
  } catch (error) {
    server.close();
    throw error;
  }
  const shutdown = () => { if (!closing) enqueue('stop'); };
  process.on('SIGINT', shutdown);
  process.on('SIGTERM', shutdown);
  report(await enqueue('start', initialRole));
}

async function manage(action, role) {
  const response = await request(action, role);
  if (response) return response;
  if (action === 'start' || action === 'restart') {
    fs.mkdirSync(state, { recursive: true, mode: 0o700 });
    return detach(role);
  }
  const config = readSettings(true);
  const components = config ? await snapshot(makeServices(config), role) : {};
  return { manager: null, components, errors: [] };
}

if (require.main === module) {
  serve(process.argv[2], (result) => process.send(result)).catch((error) => {
    process.send({ error: error.message });
    process.exitCode = 1;
  });
}

module.exports = { request, commands, serve, manage };
