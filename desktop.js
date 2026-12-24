#!/usr/bin/env node
'use strict';

// 只用控制台创建的匿名管道收发请求，不监听网络端口，不加载 Bash 配置。
const { createInterface } = require('node:readline');
const path = require('node:path');
const fs = require('node:fs');
const { command, launch } = require('./src/control/supervisor.js');
const { checkIdentity, preflight } = require('./src/control/preflight.js');
const { runCommand } = require('./src/control/uu.js');
const { assertSupportedRuntime } = require('./src/shared/config.js');

async function run(request, stateDir, signal, onProgress) {
  const { action, requestID, routeID, configRevision, config, expected, probe, cursor, uu } = request;
  switch (action) {
    case 'runtime':
      for (const file of ['client.js', 'daemon.js']) fs.accessSync(path.join(__dirname, file), fs.constants.R_OK);
      return { version: process.versions.node };
    case 'identity':
      checkIdentity(request.identity);
      return {};
    case 'preflight':
      await preflight(config);
      // 调用方据此确认所选项目支持固定入口和受管 UU，不能误启动旧版代理或普通转发。
      return {
        fixedTarget: config.fixedTarget,
        uu: config.uu && { deviceID: config.uu.deviceID, exitHost: config.uu.exitHost, exitPort: config.uu.exitPort },
      };
    case 'start': {
      const snapshot = await launch({
        stateDir, routeID, configRevision, requestID, signal, ...await preflight(config),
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
    case 'snapshot':
    case 'stop':
    case 'probe':
      return command({ stateDir, action, signal, expected, probe, cursor, onProgress });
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
  let closed = false;
  function close() {
    closed = true;
    for (const controller of pending.values()) controller.abort();
    input.close();
    process.stdin.destroy();
  }
  function send(packet) {
    if (!closed && !process.stdout.write(JSON.stringify(packet) + '\n')) input.pause();
  }
  process.stdout.on('drain', () => { if (!closed) input.resume(); });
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
      try {
        assertSupportedRuntime();
      } catch (error) {
        throw Object.assign(error, { code: 'ERR_NODE', field: 'nodePath' });
      }
      const data = await run(request, stateDir, controller.signal, (progress) => send({ requestID, progress }));
      send({ requestID, outcome: 'succeeded', data });
    } catch (error) {
      const outcome = error.unknown ? 'unknown' : controller.signal.aborted ? 'cancelled' : 'failed';
      const code = error.code || 'ERR_CONTROL';
      const problem = code === 'EADDRINUSE' ? { message: '端口已被占用，请修改本地监听端口。', field: 'listenPort' }
        : code === 'ERR_SELF' ? { message: '转发地址指向本地监听，请修改转发端口。', field: 'dialPort' }
          : { message: error.message, field: error.field };
      send({ requestID, outcome, error: { code, ...problem } });
    } finally {
      pending.delete(requestID);
    }
  });
}

if (require.main === module) main();
