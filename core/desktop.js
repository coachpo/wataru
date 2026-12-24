#!/usr/bin/env node
'use strict';

// 只用控制台创建的匿名管道收发请求，不监听网络端口，不加载 Bash 配置。
const { createInterface } = require('node:readline');
const path = require('node:path');
const { promisify } = require('node:util');
const execFile = promisify(require('node:child_process').execFile);

// 只预加载实际入口及其依赖，不执行 main、创建监管者或拨号。普通轮询与停机继续走已有通道。
const preload = ['desktop.js', 'client.js', 'src/control/client.js', 'src/control/supervisor.js', 'src/control/preflight.js']
  .flatMap((file) => ['--require', path.join(__dirname, file)]);

async function project(action, signal, config) {
  let version = process.versions.node;
  try {
    // 可执行文件可能被原位替换，常驻适配器的版本和 require 缓存都不能代表下一次 fork。
    if (action === 'runtime' || action === 'preflight' || action === 'start') {
      const entries = [...preload];
      if (config?.routes) {
        entries.push('--require', path.join(__dirname, '../networking/routing'),
          '--require', path.join(__dirname, 'src/control/transports.js'));
        if (config.capture?.dnsProxy || ['transparent', 'tun'].includes(config.capture?.mode)) {
          entries.push('--require', path.join(__dirname, 'src/client/bridge.js'));
        }
      }
      const { stdout } = await execFile(process.execPath, [...entries, '--print', 'process.versions.node'], { signal });
      version = stdout.trim();
    }
    return {
      ...require('./src/control/supervisor.js'),
      ...require('./src/control/preflight.js'),
      runCommand: require('./src/control/uu.js').runCommand,
      assertSupportedRuntime: require('./src/shared/config.js').assertSupportedRuntime,
      version,
    };
  } catch (error) {
    if (signal.aborted) throw error;
    if (error.syscall?.startsWith('spawn')) {
      throw Object.assign(new Error('内置 Node.js 无法运行，请重新安装应用。'), { code: 'ERR_NODE', field: 'nodePath' });
    }
    throw Object.assign(new Error('内置组件不完整或不可读，请重新安装应用。'), { code: 'ERR_PROJECT', field: 'projectPath' });
  }
}

async function run(request, stateDir, signal, onProgress) {
  const { action, requestID, routeID, configRevision, config, expected, probe, cursor, uu } = request;
  const { assertSupportedRuntime, version, checkIdentity, preflight, launch, command, runCommand } = await project(action, signal, config);
  const rulesFile = path.join(stateDir, 'rules.json');
  try {
    assertSupportedRuntime();
    if (version !== process.versions.node) assertSupportedRuntime(version);
  } catch (error) {
    throw Object.assign(error, { code: 'ERR_NODE', field: 'nodePath' });
  }
  switch (action) {
    case 'runtime':
      return { version };
    case 'identity':
      checkIdentity(request.identity);
      return {};
    case 'preflight':
      await preflight(config, rulesFile);
      // 调用方据此确认所选项目支持固定入口和受管 UU，不能误启动旧版代理或普通转发。
      return {
        fixedTarget: config.fixedTarget,
        uu: config.uu && { deviceID: config.uu.deviceID, exitHost: config.uu.exitHost, exitPort: config.uu.exitPort },
        cloudflare: config.cloudflare && { hostname: config.cloudflare.hostname },
        selectedRouteID: config.selectedRouteID,
      };
    case 'start': {
      const snapshot = await launch({
        stateDir, routeID, configRevision, requestID, signal, ...await preflight(config, rulesFile),
      });
      if (signal.aborted) {
        await command({ stateDir, action: 'stop', expected: snapshot });
        signal.throwIfAborted();
      }
      return snapshot;
    }
    case 'uu':
      if (!['login', 'devices', 'logout', 'status'].includes(uu?.command)) throw new Error('未知 UU 操作');
      return runCommand({ ...uu, signal, onEvent: onProgress });
    case 'cloudflareLogin':
      return require('./src/control/cloudflare.js').cloudflareLogin({ ...request.cloudflare, signal });
    case 'policyPreview': {
      const { createPolicy, readDatabase } = require('../networking/policy');
      const policy = createPolicy(request.policy, readDatabase(rulesFile));
      const { host, app, port = 443 } = request;
      return { version: policy.version, conflicts: policy.conflicts,
        decision: host ? policy.decide({ host, app, port }) : undefined };
    }
    case 'updateRules': {
      const { updateDatabase } = require('../networking/policy');
      const { version } = await updateDatabase(rulesFile, { signal });
      const current = await command({ stateDir, action: 'snapshot', signal });
      if (current.state === 'listening') {
        await command({ stateDir, action: 'reloadRules', expected: current, signal });
      }
      return { version };
    }
    case 'networkChanged':
    case 'clearLearning':
    case 'snapshot':
    case 'stop':
    case 'probe':
      return command({ stateDir, action, signal, expected, probe, cursor, networkID: request.networkID, onProgress });
    default:
      throw new Error('未知控制操作');
  }
}

function main() {
  const [, , flag, stateDir] = process.argv;
  if (flag !== '--state-dir' || !stateDir || !path.isAbsolute(stateDir)) {
    process.stderr.write('用法: node desktop.js --state-dir <绝对路径>（供 macOS 控制台通过标准输入调用）\n');
    process.exitCode = 1;
    return;
  }
  for (const key of Object.keys(process.env)) {
    if (key.startsWith('TUNNEL_') || key.startsWith('SIMPLE_TUNNEL_')) delete process.env[key];
  }
  const input = createInterface({ input: process.stdin, crlfDelay: Infinity });
  const pending = new Map();
  const waiting = new Set();
  let closed = false;
  function close() {
    closed = true;
    for (const controller of pending.values()) controller.abort();
    input.close();
    process.stdin.destroy();
  }
  function send(packet) {
    if (closed) return;
    process.stdout.write(JSON.stringify(packet) + '\n');
    resumeNext();
  }
  // 一次只唤醒一个等候者，避免积压的大快照在第一次 drain 时全部涌入输出缓冲区。
  function resumeNext() {
    if (!process.stdout.writableNeedDrain) waiting.values().next().value?.();
  }
  function waitForOutput(signal) {
    return new Promise((resolve) => {
      const resume = () => {
        waiting.delete(resume);
        signal.removeEventListener('abort', resume);
        resolve();
      };
      waiting.add(resume);
      signal.addEventListener('abort', resume);
    });
  }
  process.stdout.on('drain', resumeNext);
  process.stdout.on('error', close);
  input.once('close', close);
  input.on('line', async (line) => {
    let request;
    try {
      request = JSON.parse(line);
    } catch {
      return send({ outcome: 'failed', error: { code: 'ERR_REQUEST', message: '控制请求格式错误' } });
    }
    if (!request || typeof request.requestID !== 'string' || !request.requestID) {
      return send({ outcome: 'failed', error: { code: 'ERR_REQUEST', message: '缺少请求标识' } });
    }
    const { requestID, action } = request;
    if (action === 'cancel') {
      pending.get(requestID)?.abort();
      return;
    }
    const controller = new AbortController();
    pending.set(requestID, controller);
    try {
      // 输出背压只延后新任务。输入还承载 EOF、取消和停机，停读会使未认领的启动越过撤销。
      if (action !== 'stop' && (process.stdout.writableNeedDrain || waiting.size)) {
        await waitForOutput(controller.signal);
        controller.signal.throwIfAborted();
      }
      const data = await run(request, stateDir, controller.signal, (progress) => send({ requestID, progress }));
      send({ requestID, outcome: 'succeeded', data });
    } catch (error) {
      const outcome = error.unknown ? 'unknown' : controller.signal.aborted ? 'cancelled' : 'failed';
      const code = outcome === 'cancelled' ? 'ABORT_ERR' : error.code || 'ERR_CONTROL';
      const problem = (action === 'start' && startupProblems[code]) || { message: error.message, field: error.field };
      send({ requestID, outcome, error: { code, ...problem, capability: error.capability, routeID: error.routeID } });
    } finally {
      pending.delete(requestID);
    }
  });
}

const unresolvedListener = { message: '无法解析本地监听地址，请检查监听地址。', field: 'listenHost' };
const startupProblems = {
  EADDRINUSE: { message: '端口已被占用，请修改本地监听端口。', field: 'listenPort' },
  EADDRNOTAVAIL: { message: '本机无法绑定此地址，请修改监听地址。', field: 'listenHost' },
  ENOTFOUND: unresolvedListener,
  EAI_AGAIN: unresolvedListener,
  EAI_FAIL: unresolvedListener,
  ERR_SELF: { message: '转发地址指向本地监听，请修改转发端口。', field: 'dialPort' },
};

if (require.main === module) main();
