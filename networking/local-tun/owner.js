'use strict';

const { spawn } = require('node:child_process');
const { isIP } = require('node:net');
const { isAbsolute } = require('node:path');
const { createInterface } = require('node:readline');

function validPort(n) {
  return Number.isInteger(n) && n > 0 && n <= 65535;
}

// 一条 JSONL 管道对应一代助手。FIFO 应答中任何一项超时或错型，就必须整体作废，
// 不能把迟到的四元组结果交给后一个请求，更不能拿旧连接的进程身份重试。
function generation(helper, timeoutMs, failed, healthy) {
  const child = spawn(helper, [], { stdio: ['pipe', 'pipe', 'ignore'], env: { PATH: '/usr/bin:/bin' } });
  const reader = createInterface({ input: child.stdout });
  const pending = [];
  let stopped = false;
  function close() {
    if (stopped) return;
    stopped = true;
    reader.close();
    child.stdin.destroy();
    child.kill();
    for (const { complete } of pending.splice(0)) complete();
    failed();
  }
  child.once('error', close);
  child.stdin.once('error', close);
  child.stdout.once('error', close);
  reader.once('error', close);
  reader.once('close', close);
  reader.on('line', (line) => {
    if (stopped) return;
    try {
      const row = JSON.parse(line);
      if (!pending.length || !row || typeof row !== 'object' || Array.isArray(row)) return close();
      let reply;
      if (pending[0].verify) {
        if (typeof row.verified !== 'boolean' || Object.keys(row).length !== 1) return close();
        reply = row.verified;
      } else {
        const { process, bundle, pid, processPath, signingID, parentBundle, appName, originStatus } = row;
        if ('verified' in row || [process, bundle].some((x) => x !== undefined && typeof x !== 'string')) return close();
        reply = originStatus === 'unknown' || originStatus === 'forwarder' ? { originStatus }
          : { process, bundle, pid, processPath, signingID, parentBundle, appName, originStatus };
      }
      pending.shift().complete(reply);
      healthy();
    } catch { close(); }
  });

  function query(payload) {
    return new Promise((resolve) => {
      const timer = setTimeout(close, timeoutMs);
      pending.push({
        verify: payload.verifyPID !== undefined,
        complete(value) { clearTimeout(timer); resolve(value); },
      });
      child.stdin.write(JSON.stringify(payload) + '\n');
    });
  }
  return { query, close };
}

function startOwner(helper, { now = () => performance.now(), timeoutMs = 2000 } = {}) {
  let active;
  let stopped = false;
  let retryAt = 0;
  let delay = 100;
  function failed() {
    active = undefined;
    retryAt = now() + delay;
    delay = Math.min(delay * 2, 5000);
  }
  async function ask(payload) {
    if (stopped || !helper || !isAbsolute(helper) || now() < retryAt) return;
    try {
      active ??= generation(helper, timeoutMs, failed, () => { delay = 100; });
      const current = active;
      const result = await current.query(payload);
      // 同一批中多出的应答也会关闭此代，不能再信任刚出队但尚未交付的结果。
      if (current === active) return result;
    } catch {
      if (active) active.close();
      else failed();
    }
  }
  async function identify({ srcIP, srcPort, ip, port, openedAtMs = Date.now() }) {
    if (!isIP(srcIP) || !isIP(ip) || !validPort(srcPort) || !validPort(port)) return {};
    return await ask({ srcIP, srcPort, ip, port, openedAtMs }) ?? {};
  }
  async function verify({ verifyPID, srcIP, srcPort, ip, port, openedAtMs }) {
    if (srcIP !== '127.0.0.1' || ip !== srcIP || !validPort(srcPort) || !validPort(port) ||
        !Number.isInteger(verifyPID) || verifyPID < 1 || verifyPID > 2147483647 ||
        !Number.isSafeInteger(openedAtMs) || openedAtMs < 1) return false;
    return await ask({ verifyPID, srcIP, srcPort, ip, port, openedAtMs }) === true;
  }
  return {
    identify, verify,
    close() {
      stopped = true;
      active?.close();
    },
  };
}

module.exports = { startOwner };
