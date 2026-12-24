'use strict';

const { setImmediate: yieldToIO } = require('node:timers/promises');
const { formatTarget } = require('../shared/address.js');
const { log } = require('../shared/log.js');
const { writeTo, inputFull, watchPausedReads } = require('../shared/relay.js');
const { clientHandshake } = require('../tunnel/handshake.js');
const { STATUS, STATUS_LABEL, encodeTarget, mapConnectError } = require('../tunnel/protocol.js');
const { dialTls } = require('../tunnel/tls-transport.js');

/** 半关闭仍可读；只有错误或完整销毁才使已建隧道不可交接。 */
function tunnelFailure(tunnel) {
  return tunnel.errored ?? tunnel.failure ?? (tunnel.destroyed ? new Error('隧道在代理接管前已关闭') : null);
}

/** 建链的 Promise 已完成，但返回调用方前任一端仍可能出错。只在实际交接时开始业务计数。 */
function claimTunnel({ tunnel, trace }, client, response) {
  if (!tunnel) return;
  const failure = tunnelFailure(tunnel);
  if (client.destroyed || response?.destroyed || failure) {
    trace?.failed('OPEN/RESULT', failure?.code ?? (failure ? 'ERR_TUNNEL_CLOSED' : 'ABORT_ERR'));
    tunnel.destroy();
    return;
  }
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

/**
 * 建立一个代理目标的隧道；connectTimeoutMs 是拨号、握手、目标状态的共同期限。
 * client 关闭只取消尚未完成的建链，成功后由调用方接管隧道生命周期。
 */
async function openTunnel(config, target, peer, tag, client) {
  const targetText = formatTarget(target);
  if (client.destroyed) return { error: STATUS.GENERAL_FAILURE };

  const controller = new AbortController();
  const trace = config.metrics?.begin(client, target, tag);
  let stage = 'TCP/TLS';
  let raw;
  let tunnel;
  const onClose = () => {
    const err = Object.assign(new Error('本地连接已关闭，取消隧道建链'), { code: 'ABORT_ERR' });
    controller.abort(err);
  };
  const onAbort = () => {
    // 销毁会唤醒握手的 SocketReader 或目标状态的 readExactly，避免留下挂起等待。
    if (tunnel) tunnel.destroy(controller.signal.reason);
    else raw?.destroy(controller.signal.reason);
  };
  client.once('close', onClose);
  controller.signal.addEventListener('abort', onAbort, { once: true });
  const timer = setTimeout(() => {
    const err = Object.assign(new Error(`隧道建链超时（${config.connectTimeoutMs}ms）`), { code: 'ETIMEDOUT' });
    controller.abort(err);
  }, config.connectTimeoutMs);
  const ensureActive = () => {
    if (client.destroyed && !controller.signal.aborted) onClose();
    if (controller.signal.aborted) throw controller.signal.reason;
    const failure = tunnel && tunnelFailure(tunnel);
    if (failure) throw failure;
  };
  const stopWatching = watchPausedReads(client);

  try {
    trace?.stage?.(stage);
    raw = await dialTls({
      host: config.server.host,
      port: config.server.port,
      lookup: config.serverLookup,
      ca: config.ca,
      servername: config.servername,
      timeoutMs: config.connectTimeoutMs,
      signal: controller.signal,
    });
    ensureActive();
    stage = 'AUTH';
    trace?.stage?.(stage);
    tunnel = await clientHandshake(raw, config.token, config.heartbeatTimeoutMs);
    ensureActive();
    stage = 'OPEN/RESULT';
    trace?.stage?.(stage);
    if (inputFull(client)) {
      await clientWriteBarrier(client, controller.signal);
      ensureActive();
    }
    writeTo(tunnel, encodeTarget(target.host, target.port));
    const [status] = await tunnel.readExactly(1);
    // readExactly 可能先完成，而同批后续记录已使解码流同步失败。
    ensureActive();
    if (status !== STATUS.OK) {
      trace?.failed(stage, 'ERR_TARGET', status);
      log(`失败 [${tag}] ${peer} → ${targetText}: 服务器返回 ${STATUS_LABEL[status] ?? `0x${status.toString(16)}`}`);
      tunnel.destroy();
      return { error: status };
    }
    if (inputFull(client)) {
      await clientWriteBarrier(client, controller.signal);
      ensureActive();
    }
    tunnel.monitor();
    tunnel.once('error', (err) => log(`中断 [${tag}] ${peer} → ${targetText}: ${err.message}`));
    return { tunnel, trace };
  } catch (err) {
    const failure = controller.signal.aborted ? controller.signal.reason : err;
    const connectError = mapConnectError(failure, raw ? targetText : `${config.server.host}:${config.server.port}`);
    const detail = failure.code ? `${failure.code} ${failure.message}` : failure.message;
    trace?.failed(stage, failure.code ?? 'ERR_TUNNEL');
    log(`失败 [${tag}/${stage}] ${peer} → ${targetText}: ${detail}`);
    tunnel?.destroy();
    raw?.destroy();
    return { error: connectError.status };
  } finally {
    stopWatching?.();
    clearTimeout(timer);
    client.off('close', onClose);
    controller.signal.removeEventListener('abort', onAbort);
  }
}

module.exports = { openTunnel, claimTunnel };
