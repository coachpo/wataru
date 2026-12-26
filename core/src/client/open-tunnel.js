'use strict';

const { setImmediate: yieldToIO } = require('node:timers/promises');
const { formatTarget } = require('../shared/address.js');
const { log } = require('../shared/log.js');
const { writeTo, inputFull, watchPausedReads, endSoon } = require('../shared/relay.js');
const { clientHandshake } = require('../tunnel/handshake.js');
const { STATUS, STATUS_LABEL, encodeTarget, mapConnectError } = require('../tunnel/protocol.js');
const { dialTls } = require('../tunnel/tls-transport.js');

/** 半关闭仍可读；只有错误或完整销毁才使已建隧道不可交接。 */
function tunnelFailure(tunnel) {
  return tunnel.errored ?? tunnel.failure ?? (tunnel.destroyed ? new Error('隧道在代理接管前已关闭') : null);
}

/** 建链的 Promise 已完成，但返回调用方前任一端仍可能出错。只在实际交接时开始业务计数。 */
function claimTunnel({ tunnel, trace, learned }, client, response) {
  if (!tunnel) return;
  const failure = tunnelFailure(tunnel);
  if (client.destroyed || response?.destroyed || failure) {
    trace?.failed('OPEN/RESULT', failure?.code ?? (failure ? 'ERR_TUNNEL_CLOSED' : 'ABORT_ERR'));
    tunnel.destroy();
    return;
  }
  learned?.();
  trace?.handoff(tunnel);
  return tunnel;
}

// 早到数据或 HTTP 上传填满入口的读取队列后，停读可能延迟交付 RST。空写让写侧报告
// 已有的 TCP 错误，不消耗应用字节，也不能证明对端存活。等待仍受建链总期限约束。
function clientWriteBarrier(client, signal) {
  // 普通 HTTP 的前序响应可能正在排空。写侧已在观察 TCP 错误，让本轮 I/O 回调先交付，
  // 不把后序请求的建链排在前序业务写入之后。仅 cork 在内存中的数据还没有提交给 TCP。
  if (client.writableLength > 0 && !client.writableCorked) return yieldToIO();
  return new Promise((resolve, reject) => {
    const abort = () => reject(signal.reason);
    signal.addEventListener('abort', abort, { once: true });
    client.write(Buffer.alloc(0), (error) => {
      signal.removeEventListener('abort', abort);
      if (error) reject(error);
      else resolve();
    });
  });
}

/** 仅完成一条 TCP 隧道连接。调用者在 OPEN 之前仍可取消，不得把目标失败当作线路故障。 */
async function openRemote(config, target, signal, onStage, barrier, onAuthenticated) {
  let raw;
  let tunnel;
  let stage = 'TCP/TLS';
  const cancel = () => {
    if (tunnel) tunnel.destroy(signal.reason);
    else if (raw && !raw.writableEnded) endSoon(raw);
  };
  const check = () => {
    signal.throwIfAborted();
    const failure = tunnel && tunnelFailure(tunnel);
    if (failure) throw failure;
  };
  try {
    onStage?.(stage);
    raw = await dialTls({
      host: config.server.host, port: config.server.port, lookup: config.serverLookup, ca: config.ca,
      servername: config.servername, timeoutMs: config.connectTimeoutMs, signal,
    });
    signal.addEventListener('abort', cancel, { once: true });
    check();
    stage = 'AUTH';
    onStage?.(stage);
    tunnel = await clientHandshake(raw, config.token, config.heartbeatTimeoutMs);
    check();
    onAuthenticated?.();
    stage = 'OPEN/RESULT';
    onStage?.(stage);
    if (barrier) await barrier();
    check();
    writeTo(tunnel, encodeTarget(target.host, target.port));
    const [status] = await tunnel.readExactly(1);
    // readExactly 可以与同批尾部错误同时完成。
    check();
    if (status !== STATUS.OK) {
      const label = STATUS_LABEL[status] ?? '0x' + status.toString(16);
      throw Object.assign(new Error('服务器返回 ' + label), { code: 'ERR_TARGET', status });
    }
    tunnel.monitor();
    return tunnel;
  } catch (error) {
    if (tunnel) tunnel.destroy();
    else if (!raw?.writableEnded) raw?.destroy();
    const failure = signal.aborted ? signal.reason : error;
    failure.stage ??= stage;
    throw failure;
  } finally {
    signal.removeEventListener('abort', cancel);
  }
}

/** 建链总期限包括直连尝试、TLS、认证、目标状态和交接检查。 */
async function openTunnel(config, target, peer, tag, client) {
  if (client.destroyed) return { error: STATUS.GENERAL_FAILURE };
  const controller = new AbortController();
  const { signal } = controller;
  const trace = config.metrics?.begin(client, target, tag);
  const targetText = formatTarget(target);
  let stage = 'TCP/TLS';
  let tunnel;
  const onClose = () => controller.abort(Object.assign(new Error('本地连接已关闭，取消建链'), { code: 'ABORT_ERR' }));
  const onStage = (next) => {
    stage = next;
    trace?.stage?.(stage);
  };
  const barrier = () => {
    if (client.destroyed) onClose();
    signal.throwIfAborted();
    if (inputFull(client)) return clientWriteBarrier(client, signal);
  };
  client.once('close', onClose);
  const timer = setTimeout(() => {
    controller.abort(Object.assign(new Error(`建链超时（${config.connectTimeoutMs}ms）`), { code: 'ETIMEDOUT' }));
  }, config.connectTimeoutMs);
  const stopWatching = watchPausedReads(client);
  try {
    const remote = (route, attempt = signal, onAuthenticated) =>
      openRemote(route, target, attempt, onStage, barrier, onAuthenticated);
    let learned;
    if (config.network) {
      const result = await config.network.tcp(target, { signal, remote, trace, onStage });
      tunnel = result.tunnel;
      learned = result.learned;
    } else {
      tunnel = await remote(config);
    }
    await barrier();
    signal.throwIfAborted();
    const failure = tunnelFailure(tunnel);
    if (failure) throw failure;
    tunnel.once('error', (err) => log(`中断 [${tag}] ${peer} → ${targetText}: ${err.message}`));
    return { tunnel, trace, learned };
  } catch (err) {
    const failure = signal.aborted ? signal.reason : err;
    stage = failure.stage ?? stage;
    if (trace?.isProbe && stage === 'TRANSPORT') stage = failure.code?.startsWith('ERR_UU_') ? 'UU' : 'TCP/TLS';
    trace?.failed(stage, failure.code ?? 'ERR_TUNNEL', failure.status);
    log(`失败 [${tag}/${stage}] ${peer} → ${targetText}: ${failure.code ?? ''} ${failure.message}`);
    tunnel?.destroy();
    const error = failure.status ?? mapConnectError(failure, targetText).status;
    return config.network ? { error, code: failure.code } : { error };
  } finally {
    stopWatching?.();
    clearTimeout(timer);
    client.off('close', onClose);
  }
}

module.exports = { openTunnel, claimTunnel, openRemote };
