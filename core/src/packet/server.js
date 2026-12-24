'use strict';

const { log } = require('../shared/log.js');
const { STATUS, mapConnectError } = require('../tunnel/protocol.js');
const { encodeResult, TUN_FAILURE, DNS_FAILURE, failure } = require('./protocol.js');
const { monitor } = require('./frames.js');
const { openUdp } = require('./udp.js');
const { openTun } = require('./tun.js');

function finish(tunnel, status, config) {
  tunnel.end(encodeResult(status, config));
  tunnel.resume();
  const timer = setTimeout(() => tunnel.destroy(), config.connectTimeoutMs).unref();
  tunnel.once('close', () => clearTimeout(timer));
}

/** 调用前已校验 TLS / AUTH 并完整读取请求。探测不执行 DNS、创建 socket 或启动 helper。 */
async function servePacket(tunnel, request, config, peer) {
  const { kind, target } = request;
  if (tunnel.destroyed) return;
  if (kind === 'probe') return finish(tunnel, STATUS.OK, config);
  if (config.allowTarget || (kind === 'ip' ? !config.tunHelper : !config.udp)) {
    return finish(tunnel, STATUS.COMMAND_NOT_SUPPORTED, config);
  }
  if (tunnel.receivedEnd) return tunnel.destroy();
  const mtu = kind === 'ip' ? Math.min(request.mtu, config.mtu) : config.mtu;
  const lifetime = new AbortController();
  const timer = setTimeout(() => lifetime.abort(failure('ETIMEDOUT', '数据报出口建链超时')), config.connectTimeoutMs);
  tunnel.once('close', () => lifetime.abort());
  let attach;
  try {
    attach = kind === 'ip' ? await openTun(mtu, config, lifetime.signal)
      : await openUdp(target, config, lifetime.signal);
    lifetime.signal.throwIfAborted();
  } catch (error) {
    lifetime.abort();
    if (tunnel.destroyed) return;
    const status = kind === 'ip' ? TUN_FAILURE : error.code === 'ERR_TARGET_DNS' ? DNS_FAILURE
      : mapConnectError(error, target.host).status;
    log(`失败 [${kind}] ${peer}: ${error.message}`);
    return finish(tunnel, status, config);
  } finally {
    clearTimeout(timer);
  }
  if (tunnel.destroyed || tunnel.receivedEnd) {
    lifetime.abort();
    return tunnel.destroy();
  }
  tunnel.write(encodeResult(STATUS.OK, config, mtu));
  monitor(tunnel, config.stallTimeoutMs);
  tunnel.once('error', (err) => log(`中断 [${kind}] ${peer}: ${err.message}`));
  attach(tunnel);
}

module.exports = { servePacket };
