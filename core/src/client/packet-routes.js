'use strict';

const { isIP } = require('node:net');
const { promises: dns, Resolver } = require('node:dns');
const { once } = require('node:events');
const { failure } = require('../packet/protocol.js');

// 传输连接已经建立、系统路由还未安装时核对一次当前进程真实外层地址。
// 不让客户端自行枚举其他用户或控制台的连接，也不把这些地址写入事件。
async function refreshOutside(network, signal) {
  const response = Promise.withResolvers();
  const receive = (message) => {
    if (message.type !== 'outside') return;
    if (message.states) response.resolve(message.states);
    else response.reject(failure('ERR_OUTSIDE', '无法确认传输线路的路由排除项'));
  };
  const cancel = () => response.reject(signal.reason);
  process.on('message', receive);
  signal.addEventListener('abort', cancel, { once: true });
  try {
    signal.throwIfAborted();
    process.send({ type: 'refreshOutside' }, (error) => { if (error) response.reject(error); });
    network.update(await response.promise);
  } finally {
    process.off('message', receive);
    signal.removeEventListener('abort', cancel);
  }
}

async function routesFor(network, session, signal) {
  const { profile, resolvers } = network;
  const outside = new Set([...(profile.bypass ?? []), session.peerAddress].filter(Boolean));
  if (profile.capture.dnsProxy) {
    // 独立 DNS Provider 保留物理网络的原始解析端点。换网后重新读取，不能缓存旧的服务。
    for (const address of new Resolver().getServers()) {
      if (isIP(address)) outside.add(address.split('%')[0]);
    }
  }
  const names = new Set([...network.outside(), ...profile.routes.map((route) => route.dialHost)].filter(Boolean));
  const lookups = [];
  for (const host of names) {
    if (isIP(host)) {
      outside.add(host.split('%')[0]);
      continue;
    }
    lookups.push(dns.lookup(host, { all: true }).then((addresses) => {
      for (const { address } of addresses) outside.add(address.split('%')[0]);
    }, () => {}));
  }
  if (lookups.length) {
    // getaddrinfo 不可中途撤销。已确认的实际地址优先，离线备选只占建链预算的一部分；
    // 过期结果只可能写入本次的临时集合，绝不覆盖更新后的投影。
    const limit = Promise.withResolvers();
    const cancel = () => limit.reject(signal.reason);
    const timer = setTimeout(limit.resolve, Math.ceil(network.connectTimeoutMs / 2));
    signal?.addEventListener('abort', cancel, { once: true });
    try {
      signal?.throwIfAborted();
      await Promise.race([Promise.all(lookups), limit.promise]);
    } finally {
      clearTimeout(timer);
      signal?.removeEventListener('abort', cancel);
    }
  }
  signal?.throwIfAborted();
  const plan = network.routes([...outside], resolvers);
  if (plan.unsupported.length) throw failure('ERR_POLICY', '当前策略无法投影为 IP 路由');
  return { mtu: session.mtu, includedRoutes: plan.included, excludedRoutes: plan.excluded, dnsServers: resolvers };
}

/** 同一个排他 IP 会话只有一条路由更新订阅，背压时合并为下一份最新快照。 */
function packetRoutes(network, stallTimeoutMs) {
  let session;
  let watcher;
  async function activate(connection, signal) {
    await refreshOutside(network, signal);
    const plan = await routesFor(network, connection, signal);
    signal.throwIfAborted();
    if (connection.stream.destroyed) throw failure('ERR_TUNNEL_CLOSED', 'IP 隧道已关闭');
    session = connection;
    connection.stream.once('close', () => {
      if (session !== connection) return;
      session = undefined;
      watcher?.destroy();
    });
    return plan;
  }
  function watch(socket) {
    if (!session) throw failure('ERR_TUNNEL_CLOSED', '没有活动 IP 会话');
    watcher?.destroy();
    watcher = socket;
    let pending = false;
    let busy = false;
    const controller = new AbortController();
    const update = async () => {
      pending = true;
      if (busy) return;
      busy = true;
      try {
        while (pending && !socket.destroyed) {
          pending = false;
          const projection = await routesFor(network, session, controller.signal);
          if (socket.destroyed || pending) continue;
          if (!socket.write(JSON.stringify({ ok: true, ...projection }) + '\n')) {
            await once(socket, 'drain', { signal: AbortSignal.any([controller.signal, AbortSignal.timeout(stallTimeoutMs)]) });
          }
        }
      } catch {
        socket.destroy();
      } finally {
        busy = false;
      }
    };
    socket.once('close', () => {
      if (watcher === socket) watcher = undefined;
      controller.abort();
      network.changes.off('routes', update);
    });
    socket.once('end', () => socket.destroy());
    socket.resume();
    socket.write('{"ok":true}\n');
    network.changes.on('routes', update);
    void update();
  }
  return { activate, watch };
}

module.exports = { packetRoutes, routesFor };
