'use strict';

const { dial, formatTarget, log, writeTo } = require('./util.js');
const { STATUS, STATUS_LABEL, clientHandshake, encodeTarget, mapConnectError } = require('./tunnel.js');

/**
 * 建立一个代理目标的隧道；connectTimeoutMs 是拨号、握手、目标状态的共同期限。
 * client 关闭只取消尚未完成的建链，成功后由调用方接管隧道生命周期。
 */
async function openTunnel(config, target, peer, tag, client) {
  const targetText = formatTarget(target);
  if (client.destroyed) return { error: STATUS.GENERAL_FAILURE };

  const controller = new AbortController();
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

  try {
    raw = await dial({
      host: config.server.host,
      port: config.server.port,
      timeoutMs: config.connectTimeoutMs,
      signal: controller.signal,
    });
    if (controller.signal.aborted) throw controller.signal.reason;
    tunnel = await clientHandshake(raw, config.psk);
    if (controller.signal.aborted) throw controller.signal.reason;
    writeTo(tunnel, encodeTarget(target.host, target.port));
    const [status] = await tunnel.readExactly(1);
    if (controller.signal.aborted) throw controller.signal.reason;
    if (status !== STATUS.OK) {
      log(`失败 [${tag}] ${peer} → ${targetText}: 服务器返回 ${STATUS_LABEL[status] ?? `0x${status.toString(16)}`}`);
      tunnel.destroy();
      return { error: status };
    }
    return { tunnel };
  } catch (err) {
    const failure = controller.signal.aborted ? controller.signal.reason : err;
    const connectError = mapConnectError(failure, raw ? targetText : `${config.server.host}:${config.server.port}`);
    if (raw) log(`失败 [${tag}] ${peer} → ${targetText}: ${failure.message}`);
    else log(`失败 [${tag}] ${peer}: 无法连接服务器 ${connectError.message}`);
    tunnel?.destroy();
    raw?.destroy();
    return { error: connectError.status };
  } finally {
    clearTimeout(timer);
    client.off('close', onClose);
    controller.signal.removeEventListener('abort', onAbort);
  }
}

module.exports = { openTunnel };
