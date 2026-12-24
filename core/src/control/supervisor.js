'use strict';

const fs = require('node:fs');
const path = require('node:path');
const { fork } = require('node:child_process');
const { main, STARTUP_TIMEOUT_MS } = require('../../daemon.js');
const { readPid, connectControl } = require('./channel.js');
const { Journal } = require('./journal.js');
const { absent } = require('./session.js');

const ROOT = path.resolve(__dirname, '../..');
const ENTRY = path.join(ROOT, 'client.js');

function failure(code, message, unknown = false) {
  return Object.assign(new Error(message), { code, unknown });
}

function cancelled() {
  return failure('ABORT_ERR', '操作已取消');
}

// 入口、PID 文件名和监管参数固定。桌面元数据走父子 IPC，不可由代理参数或环境变量开启。
if (require.main === module) {
  process.once('message', ({ stateDir, args, ...owner }) => {
    main([
      '--entry', ENTRY, '--pid-file', path.join(stateDir, 'client.pid'), '--detach', '--', ...args,
    ], owner).catch((err) => {
      process.exitCode = 1;
      if (process.connected) {
        process.send({ error: { code: err.code || 'ERR_STARTUP', unknown: true } }, () => {});
        process.disconnect();
      }
    });
  });
}

/** 创建本次独占的监管进程。仅在监听交接成功后解除进程关系。 */
async function launch({ stateDir, requestID, routeID, configRevision, args, uu, network, signal }) {
  if (signal?.aborted) throw cancelled();
  if (![requestID, routeID, configRevision].every((id) => typeof id === 'string' && id)) {
    throw failure('ERR_CONFIG', '缺少启动请求、线路或配置标识');
  }
  if (network && routeID !== network.selectedRouteID) throw failure('ERR_CONFIG', '启动线路与所选线路不一致');
  fs.mkdirSync(stateDir, { recursive: true, mode: 0o700 });
  const out = fs.openSync(path.join(stateDir, 'client.log'), 'a', 0o600);
  let child;
  try {
    child = fork(__filename, [], {
      detached: true, cwd: ROOT, execArgv: [], stdio: ['ignore', out, out, 'ipc'],
    });
  } finally {
    fs.closeSync(out);
  }
  return new Promise((resolve, reject) => {
    let cause;
    let offer;
    let settled = false;
    const abort = () => cancel(cancelled());
    const unconfirmed = () => cancel(failure('ERR_STARTUP', '无法确认监听结果', true));
    const deadline = setTimeout(() => cancel(failure('ETIMEDOUT', '等待后台启动超时', !!offer)), STARTUP_TIMEOUT_MS);
    const clean = () => {
      settled = true;
      clearTimeout(deadline);
      signal?.removeEventListener('abort', abort);
      child.off('exit', exited);
      child.off('message', receive);
      child.off('disconnect', unconfirmed);
    };
    const exited = () => {
      clean();
      reject(cause ?? failure('ERR_STARTUP', '后台启动失败，请查看日志', true));
    };
    const cancel = (error) => {
      if (settled || cause) return;
      cause = error;
      // 只终止尚未交接的自有子进程；退出回执前不得报告取消成功。
      child.kill('SIGTERM');
    };
    const receive = ({ error, data, offer: proposal }) => {
      if (cause) return;
      if (error) {
        cause = failure(error.code, error.code === 'EADDRINUSE' ? '本地监听端口已被占用'
          : error.code.startsWith('ERR_UU_') ? '内置 UU 组件启动失败' : '后台启动失败，请查看日志', error.unknown);
        return;
      }
      if (!offer && proposal?.requestID === requestID) {
        offer = proposal;
        // 写完 accept 并不代表已交接；只有监管进程返回同一代的最终应答才能解锁。
        child.send({ accept: offer }, (err) => { if (err) unconfirmed(); });
        return;
      }
      if (!offer || data?.state !== 'listening' || data.requestID !== requestID ||
          data.runID !== offer.runID || data.supervisorID !== offer.supervisorID ||
          data.routeID !== routeID || data.configRevision !== configRevision) return unconfirmed();
      clean();
      child.unref();
      resolve(data);
    };
    child.once('exit', exited);
    child.once('disconnect', unconfirmed);
    child.on('message', receive);
    child.on('error', () => {
      if (settled) return;
      clean();
      reject(failure('ERR_STARTUP', '无法启动监管进程', true));
    });
    signal?.addEventListener('abort', abort, { once: true });
    child.send({ stateDir, requestID, routeID, configRevision, args, uu, network }, (err) => {
      if (err) cancel(failure('ERR_STARTUP', '无法提交启动请求', true));
    });
  });
}

async function command({ stateDir, action, expected, probe, signal, onProgress, cursor, networkID }) {
  if (signal?.aborted) throw cancelled();
  const pidFile = path.join(stateDir, 'client.pid');
  const missing = () => {
    if (action !== 'snapshot') throw failure('ERR_CONFLICT', '监听已停止，请刷新后再试');
    return absent(new Journal(stateDir), cursor);
  };
  let pid;
  let socket;
  try {
    pid = readPid(pidFile);
    if (pid === null) return missing();
    socket = connectControl(pidFile, pid);
  } catch (err) {
    if (err.code === 'ERR_CONFLICT') throw err;
    throw failure(err.code || 'ERR_CONTROL', '无法访问监管通道', true);
  }
  return new Promise((resolve, reject) => {
    let connected = false;
    let settled = false;
    let buffer = '';
    const finish = (error, data) => {
      if (settled) return;
      settled = true;
      signal?.removeEventListener('abort', abort);
      socket.destroy();
      if (error) reject(error);
      else resolve(data);
    };
    const abort = () => finish(cancelled());
    signal?.addEventListener('abort', abort, { once: true });
    socket.setEncoding('utf8');
    socket.setTimeout(action === 'probe' ? 85_000 : 8000, () => {
      finish(failure('ETIMEDOUT', '监管通信超时', true));
    });
    socket.once('connect', () => {
      connected = true;
      socket.write(JSON.stringify({ entry: ENTRY, pidFile, action, expected, probe, cursor, networkID }) + '\n');
    });
    socket.on('error', (err) => {
      if (!connected && (err.code === 'ENOENT' || err.code === 'ECONNREFUSED')) {
        try {
          if (readPid(pidFile) === pid) return finish(null, missing());
        } catch (error) {
          if (error.code === 'ERR_CONFLICT') return finish(error);
        }
      }
      finish(failure(err.code || 'ERR_CONTROL', '无法联系监管进程', true));
    });
    socket.once('close', () => {
      if (!settled) finish(failure('ERR_CONTROL', '未收到完整监管应答', true));
    });
    socket.on('data', (text) => {
      buffer += text;
      let end;
      while (!settled && (end = buffer.indexOf('\n')) >= 0) {
        let frame;
        try {
          frame = JSON.parse(buffer.slice(0, end));
        } catch {
          return finish(failure('ERR_CONTROL', '监管应答无法识别', true));
        }
        buffer = buffer.slice(end + 1);
        if (frame?.progress) {
          onProgress?.(frame.progress);
          continue;
        }
        if (frame?.error) return finish(failure(frame.error.code, frame.error.message, frame.error.unknown));
        if (frame?.data) return finish(null, frame.data);
        return finish(failure('ERR_CONTROL', '监管应答无法识别', true));
      }
    });
  });
}

module.exports = { launch, command };
