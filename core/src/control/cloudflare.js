'use strict';

const { execFile, fork, spawn } = require('node:child_process');
const fs = require('node:fs');
const { isIP } = require('node:net');
const { endianness } = require('node:os');
const path = require('node:path');
const { createInterface } = require('node:readline');
const { setTimeout: delay } = require('node:timers/promises');
const { promisify } = require('node:util');
const { ipv6ToString } = require('../shared/address.js');

const run = promisify(execFile);
const LOGIN_MS = 305_000;
const STOP_MS = 2_000;
const HELPER = 'ERR_CLOUDFLARE_HELPER';
const LOGIN_FAILED = 'ERR_CLOUDFLARE_LOGIN_FAILED';

function failure(code, message, field) {
  return Object.assign(new Error(message), { code, field });
}

function validate({ helper, hostname, stateDir }) {
  const label = /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/i;
  if (typeof hostname !== 'string' || hostname.length > 253 || isIP(hostname) ||
      !hostname.includes('.') || !hostname.split('.').every((part) => label.test(part))) {
    throw failure('ERR_CONFIG', '请填写 Cloudflare Tunnel 主机名，不带协议、端口或路径。', 'hostname');
  }
  if (!path.isAbsolute(helper ?? '') || !path.isAbsolute(stateDir ?? '')) {
    throw failure(HELPER, '缺少内置 cloudflared 或独立的 Access 状态目录。');
  }
}

// 不能继承代理、隧道凭据或外部 cloudflared 的 Access 状态。macOS 上由组件调用 open。
function environment(stateDir) {
  return { PATH: '/usr/bin:/bin', LANG: 'en_US.UTF-8', HOME: stateDir };
}

/** 离线预检；不会连接 Cloudflare、读取用户的 Access 令牌或触发浏览器。 */
async function checkCloudflare(config) {
  validate(config);
  const result = await run(config.helper, ['--version'], {
    env: environment(config.stateDir), timeout: 5000, killSignal: 'SIGKILL',
  }).catch(() => null);
  if (!/^cloudflared version \d{4}\.\d+\.\d+\b/.test(result?.stdout)) {
    throw failure(HELPER, '内置 cloudflared 无法运行，请重新安装应用。');
  }
  return {};
}

async function macSockets(pid, state) {
  const { stdout } = await run('/usr/sbin/lsof', [
    '-nP', '-a', '-p', String(pid), '-iTCP', '-sTCP:' + state, '-Fn',
  ], { timeout: 1000 });
  return stdout;
}

// Linux 的 /proc/PID/net 是网络命名空间视图，必须先按组件持有的 socket inode 取交集。
function linuxSockets(pid, state, family) {
  const dir = '/proc/' + pid + '/';
  const sockets = new Set(fs.readdirSync(dir + 'fd').map((fd) => fs.readlinkSync(dir + 'fd/' + fd)));
  const name = dir + 'net/' + family;
  if (!fs.existsSync(name)) return [];
  return fs.readFileSync(name, 'utf8').trim().split('\n')
    .map((row) => row.trim().split(/\s+/))
    .filter((fields) => fields[3] === state && sockets.has('socket:[' + fields[9] + ']'));
}

// access tcp 的启动提示早于 bind，且只打印传入的 0。让内核分配端口，只认本次
// 子进程实际持有的回环监听；连接端口做探测反而会发起新的 WebSocket 和登录。
async function listenerPort(pid) {
  if (process.platform === 'darwin') {
    const listing = await macSockets(pid, 'LISTEN');
    return Number(/^n127\.0\.0\.1:(\d+)$/m.exec(listing)?.[1]);
  }
  const match = linuxSockets(pid, '0A', 'tcp').find((row) => row[1].startsWith('0100007F:'));
  if (match) return parseInt(match[1].split(':')[1], 16);
}

// 在 Packet Tunnel 装载路由前查询当前 WSS 对端。只采集受管组件的实际 443 连接，
// 不能把同机其他程序的连接、接入的本地客户端或监听地址加入 VPN 排除项。
async function outsideAddresses(pid) {
  const addresses = new Set();
  if (process.platform === 'darwin') {
    // 无活动连接时 lsof 仍可通过 LISTEN 确认采样成功；失败不能当作空地址集。
    const listing = await macSockets(pid, 'LISTEN,ESTABLISHED');
    for (const match of listing.matchAll(/^n[^\n]*->(?:\[([^\]]+)\]|([^:\s]+)):443(?:\s|$)/gm)) {
      const host = match[1] ?? match[2];
      if (isIP(host)) addresses.add(host);
    }
  } else {
    for (const family of ['tcp', 'tcp6']) {
      for (const row of linuxSockets(pid, '01', family)) {
        const [hex, port] = row[2].split(':');
        if (parseInt(port, 16) !== 443) continue;
        const bytes = Buffer.from(hex, 'hex');
        if (endianness() === 'LE') bytes.swap32();
        addresses.add(bytes.length === 4 ? bytes.join('.') : ipv6ToString(bytes));
      }
    }
  }
  return [...addresses];
}

// stderr 会包含一次性链接。只传固定分类，不传日志原文；没有收到提示不等于已认证。
function diagnostic(line) {
  if (/^A browser window should have opened/.test(line)) return 'ERR_CLOUDFLARE_LOGIN_REQUIRED';
  if (/^Please open the following URL and log in/.test(line)) return 'ERR_CLOUDFLARE_BROWSER';
  if (/\baccess denied\b/i.test(line)) return 'ERR_CLOUDFLARE_DENIED';
  if (/failed to connect to origin/i.test(line)) return 'ERR_CLOUDFLARE_CONNECT';
}

// cloudflared 的监听模式不监视标准输入。若监管者被强制结束，IPC 关闭仍由这层
// 收回它亲自创建的进程；绝不按名字、端口、外部 PID 文件清理其他连接器。
function supervise(helper, hostname, login) {
  let stopping = false;
  let polling;
  let force;
  let error;
  const send = (data) => { if (process.connected) process.send(data, () => {}); };
  const args = login ? ['access', 'login', '--quiet', 'https://' + hostname]
    : ['access', 'tcp', '--hostname', hostname, '--url', '127.0.0.1:0'];
  const child = spawn(helper, args, { stdio: ['ignore', 'ignore', 'pipe'] });
  const stop = () => {
    if (stopping) return;
    stopping = true;
    clearTimeout(polling);
    child.kill('SIGTERM');
    force = setTimeout(() => child.kill('SIGKILL'), STOP_MS);
  };
  process.once('disconnect', stop);
  process.on('message', async (command) => {
    if (command === 'stop') return stop();
    // 套接字关闭和错误日志是两条独立通道。让当前轮的 stderr 就绪回调先交付，
    // 再经同一个有序 IPC 确认，不能用前一条线路错误解释新的失败。
    if (command.sync) return setImmediate(() => send({ sync: command.sync }));
    if (command !== 'outside' || stopping || !child.pid || child.exitCode !== null || child.signalCode !== null) return;
    const outside = await outsideAddresses(child.pid).catch(() => null);
    if (!stopping) send({ outside });
  });
  process.on('SIGTERM', stop);
  child.on('error', () => { error = HELPER; });
  child.once('close', (status) => {
    stopping = true;
    clearTimeout(force);
    clearTimeout(polling);
    const code = error ?? (login ? (status === 0 ? undefined : LOGIN_FAILED) : HELPER);
    send({ done: true, code });
    if (process.connected) process.disconnect();
  });
  createInterface({ input: child.stderr, crlfDelay: Infinity }).on('line', (line) => {
    const code = diagnostic(line);
    if (!code || stopping) return;
    if (!login) send({ code });
    else if (code === 'ERR_CLOUDFLARE_BROWSER' || code === 'ERR_CLOUDFLARE_DENIED') {
      error = code;
      stop();
    }
  });
  if (login || !child.pid) return;
  const find = async () => {
    const port = await listenerPort(child.pid).catch(() => undefined);
    if (stopping || child.exitCode !== null || child.signalCode !== null) return;
    if (port) send({ port });
    else polling = setTimeout(find, 50);
  };
  find();
}

if (require.main === module && process.connected) {
  const [helper, hostname, command] = process.argv.slice(2);
  supervise(helper, hostname, command === 'login');
}

// 守卫异常死亡时不能依靠它的 disconnect 处理器。detached 为这一代创建了独占
// 的 POSIX 会话和进程组；只使用本次 fork 的组号，不读 PID 文件或搜索进程名。
async function reclaimGroup(guard) {
  if (!Number.isInteger(guard.pid) || guard.pid <= 1) return;
  const group = -guard.pid;
  try {
    process.kill(group, 'SIGKILL');
    // 信号已送达不等于监听已释放。等操作系统回收整组，再交付停止回执或启动下一代。
    for (;;) {
      await delay(20);
      process.kill(group, 0);
    }
  } catch (error) {
    if (error.code !== 'ESRCH') throw error;
  }
}

function start(config, command, onChange) {
  validate(config);
  let guard;
  try {
    fs.mkdirSync(config.stateDir, { recursive: true, mode: 0o700 });
    guard = fork(__filename, [config.helper, config.hostname, command], {
      cwd: config.stateDir, env: environment(config.stateDir), detached: true,
      // 这里已经清掉 NODE_OPTIONS。仅 Intel Mac 的 Node 守卫需要解释执行，不能传给 cloudflared。
      execArgv: process.platform === 'darwin' && process.arch === 'x64' ? ['--jitless'] : [],
      stdio: ['ignore', 'ignore', 'ignore', 'ipc'],
    });
  } catch {
    throw failure(HELPER, '无法启动内置 cloudflared。');
  }
  let sample;
  let sequence = 0;
  const pending = new Map();
  const synchronize = () => new Promise((resolve) => {
    if (!guard.connected) return resolve(false);
    const sync = ++sequence;
    const finish = (ok) => {
      if (!pending.delete(sync)) return;
      clearTimeout(timer);
      resolve(ok);
    };
    const timer = setTimeout(() => finish(false), 1000);
    pending.set(sync, finish);
    guard.send({ sync }, (error) => { if (error) finish(false); });
  });
  const finish = (addresses) => {
    sample?.resolve(addresses);
    sample = undefined;
  };
  const closed = new Promise((resolve) => {
    let result;
    guard.on('error', () => {});
    guard.on('message', (message) => {
      if (message.done) result = message;
      else if (message.sync) pending.get(message.sync)?.(true);
      else if ('outside' in message) finish(message.outside);
      else onChange?.(message);
    });
    guard.once('close', () => {
      finish(null);
      for (const complete of pending.values()) complete(false);
      if (result) return resolve(result.code);
      reclaimGroup(guard).then(() => resolve(HELPER), () => resolve('ERR_CLOUDFLARE_CLEANUP'));
    });
  });
  const outside = (network) => {
    if (!guard.connected) return Promise.resolve(null);
    // 切网时旧的 lsof 可能尚未返回。新网络不能复用那次采样，也不要并行启动多份探测。
    if (sample && sample.network !== network) return sample.promise.then(() => outside(network));
    if (!sample) {
      sample = { ...Promise.withResolvers(), network };
      guard.send('outside', (error) => { if (error) finish(null); });
    }
    return sample.promise;
  };
  // 主动停止保留 IPC 到子进程完成回收；失联才由 disconnect 做同一件事。
  return { closed, outside, synchronize, stop() { if (guard.connected) guard.send('stop', () => {}); } };
}

/** 主动验证或刷新 Access 会话。登录成功不代表 Tunnel 路由、TLS 或出口认证已通过。 */
async function cloudflareLogin(config) {
  const { signal } = config;
  const cancelled = () => failure('ABORT_ERR', '操作已取消。');
  if (signal?.aborted) throw cancelled();
  const session = start(config, 'login');
  let timedOut = false;
  const timeout = setTimeout(() => {
    timedOut = true;
    session.stop();
  }, LOGIN_MS);
  signal?.addEventListener('abort', session.stop, { once: true });
  const code = await session.closed;
  clearTimeout(timeout);
  signal?.removeEventListener('abort', session.stop);
  if (signal?.aborted) throw cancelled();
  if (timedOut) throw failure('ERR_CLOUDFLARE_LOGIN_TIMEOUT', 'Cloudflare Access 登录超时，请重试。');
  if (code === 'ERR_CLOUDFLARE_BROWSER') throw failure(code, '无法打开浏览器，请检查默认浏览器后重试。');
  if (code) throw failure(code, 'Cloudflare Access 验证失败，请检查应用主机名和访问策略后重新登录。');
  return {};
}

function startCloudflare(config, { onChange, onExit }) {
  const session = start(config, 'tcp', onChange);
  session.closed.then(onExit);
  return session;
}

module.exports = { checkCloudflare, cloudflareLogin, startCloudflare };
