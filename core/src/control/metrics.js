'use strict';

const { randomUUID } = require('node:crypto');
const { formatTarget } = require('../shared/address.js');
const { STATUS, STATUS_LABEL } = require('../tunnel/protocol.js');

function phase(tunnel) {
  const ended = tunnel.receivedEnd || tunnel.readableEnded;
  if (tunnel.destroyed || (ended && tunnel.writableEnded)) return 'draining';
  if (ended || tunnel.writableEnded) return 'halfClosed';
  return 'forwarding';
}

function targetError(status) {
  return status === STATUS.HOST_UNREACHABLE ? '目标主机不可达' : STATUS_LABEL[status] ?? '目标连接失败';
}

/** 汇总一轮客户端进程内的业务流。采样间已经关闭的短连接也计入累计量。 */
function createMetrics(publish, probes) {
  const active = new Map();
  let closedUp = 0;
  let closedDown = 0;
  let closedDirectUp = 0;
  let closedDirectDown = 0;
  let seq = 0;

  function sample() {
    const now = performance.now();
    const tunnels = [];
    let upBytes = closedUp;
    let downBytes = closedDown;
    let directUpBytes = closedDirectUp;
    let directDownBytes = closedDirectDown;
    for (const { tunnel, row, opened, traffic } of active.values()) {
      upBytes += traffic.upBytes;
      downBytes += traffic.downBytes;
      if (row.action === 'direct') {
        directUpBytes += traffic.upBytes;
        directDownBytes += traffic.downBytes;
      }
      tunnels.push({ ...row, ...traffic, elapsedMs: Math.round(now - opened), phase: phase(tunnel) });
    }
    return { seq: ++seq, sampleTimeMs: Math.floor(now), upBytes, downBytes, activeCount: tunnels.length, tunnels,
      directUpBytes, directDownBytes, proxyUpBytes: upBytes - directUpBytes, proxyDownBytes: downBytes - directDownBytes };
  }

  function begin(client, target, protocol) {
    const check = probes.get(client);
    if (check) {
      // 本机检查只推进自己的进度，不占业务统计或从应用的同名目标推断结果。
      return {
        isProbe: true,
        stage: (stage) => check.onStage({ stage }),
        failed: (stage, code, resultByte) => check.onStage({ stage, code, resultByte }),
        handoff(tunnel) {
          check.tunnel = tunnel;
          check.onStage(protocol === 'TCP' ? { stage: 'OPEN/RESULT', connected: true } : { stage: 'RESPONSE' });
        },
        responseFailed: (code) => check.onStage({ stage: 'RESPONSE', code }),
      };
    }

    const start = performance.now();
    const tunnelID = randomUUID();
    const meta = { source: 'client', protocol, tunnelID, target: formatTarget(target) };
    let responseError;
    const failed = (stage, code, resultByte) => {
      publish({
        ...meta, stage, code, resultByte, level: 'ERROR', kind: 'tunnel.failed',
        message: resultByte ? targetError(resultByte) : '隧道建立失败',
        elapsedMs: Math.round(performance.now() - start),
      });
    };
    let path;
    const handoff = (tunnel, counters) => {
      const opened = performance.now();
      const row = {
        tunnelID, protocol, host: target.host, port: target.port, ...path,
        openedAt: new Date().toISOString(), openMs: Math.round(opened - start),
      };
      const traffic = counters ?? tunnel.measureTraffic?.() ?? {
        get upBytes() { return tunnel.bytesWritten; },
        get downBytes() { return tunnel.bytesRead; },
      };
      active.set(tunnelID, { tunnel, row, opened, traffic });
      publish({ ...meta, level: 'INFO', kind: 'tunnel.opened',
        message: row.action === 'direct' ? '已直连' : '隧道已建立', elapsedMs: row.openMs });
      // TLS 和本地写队列可以按任意顺序排空。HTTP 复用本地连接，等待的是本次请求而非整个 socket。
      let pending = 2;
      let relayError;
      const finish = () => {
        if (--pending) return;
        active.delete(tunnelID);
        closedUp += traffic.upBytes;
        closedDown += traffic.downBytes;
        if (row.action === 'direct') {
          closedDirectUp += traffic.upBytes;
          closedDirectDown += traffic.downBytes;
        }
        // HTTP 已向应用返回网关错误时，release() 可能只做普通 destroy，仍需保留原因。
        const error = relayError ?? tunnel.errored;
        const event = responseError ?? (error
          ? { level: 'ERROR', kind: 'tunnel.interrupted', message: '隧道中断', stage: 'RESPONSE', code: error.code }
          : { level: 'INFO', kind: 'tunnel.closed', message: '隧道已关闭' });
        publish({ ...meta, ...event, elapsedMs: Math.round(performance.now() - opened) });
      };
      tunnel.once('close', finish);
      if (protocol === 'HTTP') {
        trace.requestFinished = finish;
      } else {
        client.once('close', finish);
        trace.relayFailed = (err) => { relayError ??= err; };
      }
    };
    const responseFailed = (code) => {
      // 失败后关闭本地 socket 也会触发取消，不能覆盖最初的超时或源站失败。
      if (responseError) return;
      responseError = {
        level: 'WARN', kind: 'tunnel.interrupted', stage: 'RESPONSE', code,
        message: code === 'ETIMEDOUT' ? '请求无进展' : code === 'ABORT_ERR' ? '应用已取消请求' : '响应中断',
      };
    };
    const trace = { failed, handoff, responseFailed, path(info) { path = info; Object.assign(meta, info); } };
    return trace;
  }

  function reject(client, protocol, code) {
    const check = probes.get(client);
    if (check) check.onStage({ stage: 'LOCAL', code });
    else publish({ source: 'client', level: 'WARN', kind: 'client.rejected', stage: 'LOCAL', protocol, code, message: '本地代理请求被拒绝' });
  }

  return { sample, begin, reject };
}

module.exports = { createMetrics, targetError };
