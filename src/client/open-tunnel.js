'use strict';

const { formatTarget } = require('../shared/address.js');
const { log } = require('../shared/log.js');
const { writeTo } = require('../shared/relay.js');
const { clientHandshake } = require('../tunnel/handshake.js');
const { STATUS, STATUS_LABEL, encodeTarget, mapConnectError } = require('../tunnel/protocol.js');
const { dialTls } = require('../tunnel/tls-transport.js');

/** 半关闭仍可读；只有错误或完整销毁才使已建隧道不可交接。 */
function tunnelFailure(tunnel) {
  return tunnel.errored ?? tunnel.failure ?? (tunnel.destroyed ? new Error('隧道在代理接管前已关闭') : null);
}

/**
 * 建立一个代理目标的隧道；connectTimeoutMs 是拨号、握手、目标状态的共同期限。
 * client 关闭只取消尚未完成的建链，成功后由调用方接管隧道生命周期。
 */
async function openTunnel(config, target, peer, tag, client) {
  const targetText = formatTarget(target);
  if (client.destroyed) return { error: STATUS.GENERAL_FAILURE };

  const controller = new AbortController();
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

  try {
    raw = await dialTls({
      host: config.server.host,
      port: config.server.port,
      ca: config.ca,
      servername: config.servername,
      timeoutMs: config.connectTimeoutMs,
      signal: controller.signal,
    });
    ensureActive();
    stage = 'AUTH';
    tunnel = await clientHandshake(raw, config.token, config.heartbeatTimeoutMs);
    ensureActive();
    stage = 'OPEN/RESULT';
    writeTo(tunnel, encodeTarget(target.host, target.port));
    const [status] = await tunnel.readExactly(1);
    // readExactly 可能先完成，而同批后续记录已使解码流同步失败。
    ensureActive();
    if (status !== STATUS.OK) {
      log(`失败 [${tag}] ${peer} → ${targetText}: 服务器返回 ${STATUS_LABEL[status] ?? `0x${status.toString(16)}`}`);
      tunnel.destroy();
      return { error: status };
    }
    tunnel.monitor();
    tunnel.once('error', (err) => log(`中断 [${tag}] ${peer} → ${targetText}: ${err.message}`));
    return { tunnel };
  } catch (err) {
    const failure = controller.signal.aborted ? controller.signal.reason : err;
    const connectError = mapConnectError(failure, raw ? targetText : `${config.server.host}:${config.server.port}`);
    const detail = failure.code ? `${failure.code} ${failure.message}` : failure.message;
    log(`失败 [${tag}/${stage}] ${peer} → ${targetText}: ${detail}`);
    tunnel?.destroy();
    raw?.destroy();
    return { error: connectError.status };
  } finally {
    clearTimeout(timer);
    client.off('close', onClose);
    controller.signal.removeEventListener('abort', onAbort);
  }
}

module.exports = { openTunnel, tunnelFailure };
