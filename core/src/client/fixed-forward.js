'use strict';

const { formatTarget } = require('../shared/address.js');
const { log } = require('../shared/log.js');
const { rejectSocket, relay } = require('../shared/relay.js');
const { openTunnel, claimTunnel } = require('./open-tunnel.js');

/** 固定映射没有代理握手。不能等首字节，否则会与先发欢迎消息的服务相互等待。 */
async function fixedForward(client, config, peer) {
  client.pause();
  const result = await openTunnel(config, config.target, peer, 'TCP', client);
  const tunnel = claimTunnel(result, client);
  if (!tunnel) return rejectSocket(client);

  log(`隧道 [TCP] ${peer} → ${formatTarget(config.target)}`);
  relay(tunnel, client, config.stallTimeoutMs, result.trace?.relayFailed);
}

module.exports = { fixedForward };
