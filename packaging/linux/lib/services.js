'use strict';

const fs = require('node:fs');
const http = require('node:http');
const { join } = require('node:path');
const { spawn, execFileSync } = require('node:child_process');
const readline = require('node:readline');
const { bin, root, state, check, enabled, environment, serverArgs, uuArgs } = require('./settings.js');

const roles = ['server', 'uu', 'cloudflare'];
const logPath = (role) => join(state, role + '.log');

function uuStatus(config) {
  return JSON.parse(execFileSync(bin('uu-host'), uuArgs(config, 'status'), {
    env: environment('uu'), timeout: 5000,
  }));
}

// 仅查询本代连接器报告的回环端点。ready 只表示边缘会话，不代表源站、内层认证或业务。
function connectorReady(port) {
  if (!port) return null;
  return new Promise((resolve) => {
    const req = http.get({ host: '127.0.0.1', port, path: '/ready', agent: false }, (res) => {
      res.resume();
      resolve(res.statusCode === 200 ? true : res.statusCode === 503 ? false : null);
    });
    req.setTimeout(1500, () => req.destroy());
    req.on('error', () => resolve(null));
  });
}

function spawnWorker(role, config, log, onConnectorLine) {
  const env = environment(role);
  if (role === 'server') {
    return spawn(join(root, 'lib/native-node'), [join(root, 'core/server.js'), ...serverArgs(config)], {
      env, stdio: ['ignore', log, log, 'ipc'],
    });
  }
  const uu = role === 'uu';
  const argv = uu ? [bin('uu-host'), ...uuArgs(config, 'run')] : [
    bin('cloudflared'), 'tunnel', '--config', join(root, 'examples/cloudflared.yml'),
    '--no-autoupdate', '--metrics', '127.0.0.1:0', '--grace-period', '5s',
    'run', '--token-file', config['cloudflare-token'],
  ];
  if (!uu) fs.mkdirSync(env.HOME, { recursive: true, mode: 0o700 });
  const worker = spawn(join(root, 'lib/child'), [String(process.pid), ...argv], {
    env, stdio: ['ignore', log, uu ? log : 'pipe'],
  });
  if (!uu) {
    const lines = readline.createInterface({ input: worker.stderr });
    lines.on('line', (line) => {
      onConnectorLine(line);
      fs.writeSync(log, line + '\n');
    });
  }
  return worker;
}

class Service {
  constructor(role, config) {
    this.role = role;
    this.config = config;
    this.enabled = enabled(config, role);
    this.phase = this.enabled ? 'stopped' : 'disabled';
    this.restarts = 0;
    this.failures = 0;
  }

  async snapshot() {
    const worker = this.worker;
    let details;
    if (this.role === 'uu' && worker && !this.stopping) {
      try { details = { account: uuStatus(this.config) }; }
      catch (error) { details = { statusError: error.message }; }
    }
    if (this.role === 'cloudflare' && worker) details = { edgeReady: await connectorReady(this.metricsPort) };
    return {
      enabled: this.enabled, state: this.phase, pid: this.worker?.pid, restarts: this.restarts,
      lastExit: this.lastExit, retryAt: this.retryAt, listening: this.listening, error: this.error,
      ...(worker === this.worker ? details : {}),
    };
  }

  async start() {
    if (!this.enabled) throw new Error(this.role + ' 未启用，请先运行 twinferry setup');
    if (this.worker || this.timer || this.checking) return;
    const attempt = this.checking = Symbol();
    this.phase = 'starting';
    this.error = undefined;
    try {
      await check(this.config, this.role);
      // 退避重试可能与用户停机交错，旧检查不得拉起已停用的进程。
      if (this.checking !== attempt) return;
      if (this.role === 'uu' && uuStatus(this.config).session !== 'stopped') {
        throw new Error('账号已有 uu-host 实例；请先停止原实例，不会接管已有进程');
      }
      await this.launch();
    } catch (error) {
      if (this.checking !== attempt) return;
      this.phase = 'failed';
      this.error = error.message;
      throw error;
    } finally {
      if (this.checking === attempt) this.checking = undefined;
    }
  }

  launch() {
    const log = fs.openSync(logPath(this.role), 'a', 0o600);
    const started = Date.now();
    const note = (message) => fs.writeSync(log, new Date().toISOString() + ' [twinferry] ' + message + '\n');
    let worker;
    try {
      worker = spawnWorker(this.role, this.config, log, (line) => {
        // 固定版读取并解析令牌后才进入启动流程。此处不宣称外层连接已经建立。
        if (line.includes('Starting tunnel tunnelID=')) onReady();
        if (line.includes('Provided Tunnel token is not valid.')) this.error = 'Cloudflare 连接器令牌格式错误';
        const match = /Starting metrics server on 127\.0\.0\.1:(\d+)\/metrics/.exec(line);
        if (match) this.metricsPort = Number(match[1]);
      });
    } catch (error) {
      fs.closeSync(log);
      throw error;
    }
    this.worker = worker;
    const ready = Promise.withResolvers();
    const closed = Promise.withResolvers();
    this.closed = closed.promise;
    let poll;
    // spawn 只证明 child 启动，不能证明 exec、读取配置或绑定监听成功。
    const onReady = (message) => {
      if (this.phase !== 'starting') return;
      clearTimeout(startup);
      if (message) this.listening = { host: message.boundAddress, port: message.port };
      this.phase = message ? 'listening' : 'running';
      ready.resolve();
    };
    const startup = setTimeout(() => {
      this.error = '等待服务启动超时';
      worker.kill('SIGKILL');
    }, 15_000);
    worker.on('error', (error) => { this.error = error.message; });
    worker.once('spawn', () => {
      note('启动 pid=' + worker.pid);
      if (this.role !== 'uu') return;
      const inspect = () => {
        try {
          if (uuStatus(this.config).session !== 'stopped') return onReady();
        } catch { /* 状态套接字尚未完成启动；进程退出或启动超时会结束等待。 */ }
        poll = setTimeout(inspect, 100);
      };
      inspect();
    });
    worker.on('message', (message) => {
      if (message.type === 'listening') onReady(message);
    });
    worker.once('close', (code, signal) => {
      clearTimeout(startup);
      clearTimeout(poll);
      const accepted = this.phase === 'listening' || this.phase === 'running';
      this.worker = this.listening = this.metricsPort = undefined;
      this.lastExit = { code, signal, at: new Date().toISOString() };
      note('退出 code=' + code + ' signal=' + signal);
      fs.closeSync(log);
      closed.resolve();
      if (this.stopping) return ready.resolve();
      if (!accepted) {
        ready.reject(new Error(this.error || this.role + ' 启动失败，详见 ' + logPath(this.role)));
        return;
      }
      this.retry(Date.now() - started);
    });
    return ready.promise;
  }

  retry(lifetime) {
    this.phase = 'backoff';
    this.failures = lifetime >= 10_000 ? 0 : Math.min(5, this.failures + 1);
    const delay = Math.min(30_000, 1000 * 2 ** this.failures);
    this.retryAt = new Date(Date.now() + delay).toISOString();
    this.timer = setTimeout(async () => {
      this.retryAt = this.timer = undefined;
      this.restarts++;
      try { await this.start(); }
      catch { if (!this.stopping) this.retry(0); }
    }, delay);
  }

  async stop() {
    this.checking = undefined;
    clearTimeout(this.timer);
    this.retryAt = this.timer = undefined;
    if (this.worker) {
      this.stopping = true;
      const worker = this.worker;
      worker.kill('SIGTERM');
      const force = setTimeout(() => worker.kill('SIGKILL'), 7000);
      await this.closed;
      clearTimeout(force);
      this.stopping = false;
    }
    this.phase = this.enabled ? 'stopped' : 'disabled';
    this.failures = 0;
    this.error = undefined;
  }
}

module.exports = { Service, roles, logPath, uuStatus };
