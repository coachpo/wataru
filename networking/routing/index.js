'use strict';

const net = require('node:net');
const { EventEmitter } = require('node:events');
const { createPolicy, readDatabase } = require('../policy');
const { createDNS } = require('../dns');
const { createLearning } = require('./learning.js');
const { createSelection } = require('./selection.js');
const { createHealth } = require('./health.js');
const { dial } = require('../../core/src/shared/dial.js');
const { conflicts, lookupWithoutListener } = require('../../core/src/shared/listener.js');
const { openRemote } = require('../../core/src/client/open-tunnel.js');
const { openPacket } = require('../../core/src/packet/client.js');

const RETRY_DIRECT = new Set(['ETIMEDOUT', 'ECONNRESET', 'ENETUNREACH', 'ENETDOWN', 'EHOSTUNREACH']);
const DEFAULT_RESOLVERS = ['1.1.1.1', '2606:4700:4700::1111'];

function tunnelResolvers({ policy, dnsServers, capture }) {
  if (capture?.dnsProxy) return [];
  if (policy?.mode === 'direct' && !policy.rules?.some((r) => r.enabled !== false && r.action === 'proxy')) return [];
  return dnsServers?.length ? dnsServers : DEFAULT_RESOLVERS;
}

function bootstrapNames(routes) {
  const names = new Set();
  for (const route of routes) {
    const host = route.cloudflare?.hostname ?? route.dialHost;
    if (host && !net.isIP(host)) names.add(host.toLowerCase().replace(/\.$/, ''));
  }
  return names;
}

/** 单个入口进程持有一份决策表，流、DNS 与系统扩展共用；传输与固定目标不经业务决策。 */
function createNetwork(config, { profile, states, rulesFile, notify }) {
  const { policy, capture, selectedRouteID, routes } = profile;
  const resolvers = profile.dnsServers?.length ? profile.dnsServers : DEFAULT_RESOLVERS;
  const bootstrap = bootstrapNames(routes);
  const changes = new EventEmitter();
  changes.setMaxListeners(0); // 每个活动数据报会话持有一项锁定策略监听，关闭时解除。
  let outside = [];
  const selection = createSelection(profile, config, notify);
  const learning = createLearning();
  const active = profile.fixed || capture.mode === 'tun' || policy.mode !== 'direct' ||
    policy.rules?.some((item) => item.enabled !== false && item.action === 'proxy');
  const health = createHealth(selection, config, active);
  const compile = () => createPolicy(policy, readDatabase(rulesFile));
  let engine = compile();
  let listener;
  let revision = 0;
  let networkID = profile.networkID ?? 'default';

  const dns = createDNS({
    timeoutMs: config.connectTimeoutMs,
    decide(target) {
      const name = target.host.toLowerCase().replace(/\.$/, '');
      if ((!target.app || target.app === 'com.apple.mDNSResponder') && (bootstrap.has(name) || outside.includes(name))) {
        target.component = true;
      }
      const result = engine.decide(target);
      if (result.action === 'auto' && learning.proxyFor(name, target.app, networkID)) result.action = 'proxy';
      return result;
    },
    exchange: exchangeDNS,
  });

  function bind(address) {
    listener = address;
    selection.bind(address);
    for (const entry of selection.entries.values()) {
      if (entry.state?.state === 'ready' && conflicts(address, { host: entry.state.dialHost, port: entry.state.dialPort })) {
        throw Object.assign(new Error('转发地址指向本地监听端口'), { code: 'ERR_SELF' });
      }
    }
    health();
  }

  function update(next) {
    const addresses = [...new Set(next.flatMap((s) => s.outside ?? []))].sort();
    if (addresses.length !== outside.length || addresses.some((item, index) => item !== outside[index])) {
      outside = addresses;
      changes.emit('routes');
    }
    const changed = selection.update(next);
    if (listener && changed.length) {
      health(changed);
    }
  }
  update(states);

  function networkChanged(id) {
    clearLearning();
    networkID = id ?? 'default';
    dns.invalidate();
    selection.networkChanged(networkID);
    changes.emit('routes');
    health();
  }

  function reloadRules() {
    const next = compile();
    engine = next;
    clearLearning();
    dns.invalidate();
    changes.emit('routes');
  }

  function clearLearning() {
    revision++;
    learning.clear();
  }

  function sample() {
    return { ...selection.sample(), databaseVersion: engine.version, learned: learning.list() };
  }

  async function tcp(target, { signal, remote, trace, onStage }) {
    signal = selection.pending(signal);
    signal.throwIfAborted();
    const check = trace?.isProbe;
    const start = performance.now();
    const epoch = revision;
    const deadline = start + config.connectTimeoutMs;
    const { host, port, app } = target;
    const key = { networkID, host, port, app, protocol: 'tcp' };
    const decision = check ? { action: 'proxy', routeID: selectedRouteID, reason: '出口链路检查' }
      : config.target ? { action: 'proxy', reason: '固定 TCP · 出口目标' } : engine.decide(target);
    const auto = decision.action === 'auto';
    const cached = auto && learning.read(key);
    const learned = (action) => () => { if (auto && epoch === revision) learning.remember(key, action); };
    const meta = { ...decision, app, capture: target.capture ?? (capture.mode === 'system' ? 'system' : 'manual') };
    let reason = cached ? '当前网络近期建链成功' : decision.reason;
    if (decision.action === 'direct' || (auto && cached !== 'proxy')) {
      onStage('DIRECT');
      trace?.path?.({ ...meta, action: 'direct', reason });
      const address = target.ip ?? host;
      if (listener && conflicts(listener, { host: address, port })) {
        throw Object.assign(new Error('目标指向本地入口'), { code: 'ERR_SELF' });
      }
      const lookup = listener?.port === port ? lookupWithoutListener(listener, dns.lookup) : dns.lookup;
      try {
        const tunnel = await dial({ host: address, port, lookup, signal,
          timeoutMs: auto ? Math.ceil(config.connectTimeoutMs / 2) : config.connectTimeoutMs });
        return { tunnel, learned: learned('direct') };
      } catch (error) {
        if (!auto || signal.aborted || error.stage === 'DNS' || !RETRY_DIRECT.has(error.code)) throw error;
        reason = '直连建链失败 · ' + error.code;
      }
    }
    trace?.path?.({ ...meta, action: 'proxy', reason });
    const connection = await selection.connect(decision, signal, remote, {
      probe: check, deadline, onStage,
      attempting: (path) => trace?.path?.({ ...meta, ...path, action: 'proxy', reason }),
    });
    return { tunnel: connection.result, learned: learned('proxy') };
  }

  // 无论原查询是 UDP 还是 TCP，出口 DNS 均使用 RFC 1035 TCP 消息格式，v6 也能使用。
  // 只允许在发送问题前换解析器，问题提交后不重放，尤其不能降级为本机解析。
  async function exchangeDNS(packet, { signal }, decision) {
    if (decision.action !== 'proxy') throw Object.assign(new Error('使用原解析器'), { code: 'ERR_DNS_LOCAL' });
    let tunnel;
    for (const host of resolvers) {
      try {
        const connection = await selection.connect(decision, signal,
          (route, attempt, authenticated) =>
            openRemote(route, { host, port: 53 }, attempt, undefined, undefined, authenticated), { probe: true });
        tunnel = connection.result;
        break;
      } catch (error) {
        if (error.code !== 'ERR_TARGET' || host === resolvers.at(-1)) throw error;
      }
    }
    const cancel = () => tunnel.destroy(signal.reason);
    signal.addEventListener('abort', cancel, { once: true });
    try {
      signal.throwIfAborted();
      const size = Buffer.alloc(2);
      size.writeUInt16BE(packet.length);
      tunnel.write(Buffer.concat([size, packet]));
      const length = (await tunnel.readExactly(2)).readUInt16BE();
      const answer = await tunnel.readExactly(length);
      // 收齐应答才结束请求方向。解析器可能保持 TCP 长连接，排空不能阻塞 DNS 交付。
      tunnel.end();
      tunnel.resume();
      const drain = setTimeout(() => tunnel.destroy(), config.connectTimeoutMs).unref();
      tunnel.once('close', () => clearTimeout(drain));
      return answer;
    } catch (error) {
      tunnel.destroy();
      throw error;
    } finally {
      signal.removeEventListener('abort', cancel);
    }
  }

  async function packet(request, report) {
    const { kind, target, signal } = request;
    const decision = kind === 'ip' ? { action: 'proxy', reason: '系统 IP 路由' } : engine.decide(target);
    if (decision.action !== 'proxy') {
      const local = { ...decision, action: 'direct' };
      report?.(local);
      return local;
    }
    report?.(decision);
    const selected = await selection.connect(decision, signal, (route, attempt, onAuthenticated) =>
      openPacket(route, { ...request, signal: attempt, onAuthenticated }),
    { kind, attempting: (path) => report?.({ ...decision, ...path }) });
    // IP 和 UDP 会话还承载后续新报文，不能沿用已不符合新网络锁定条件的线路。
    const retire = () => {
      if (!selection.allowed(selected.routeID)) selected.result.stream.destroy();
    };
    changes.on('routes', retire);
    selected.result.stream.once('close', () => changes.off('routes', retire));
    retire();
    return { ...decision, routeID: selected.routeID, endpointID: selected.endpointID, ...selected.result };
  }

  return { bind, update, reloadRules, networkChanged, clearLearning, sample, tcp, packet, dns,
    resolvers: capture.mode === 'tun' ? tunnelResolvers(profile) : resolvers,
    profile, changes, connectTimeoutMs: config.connectTimeoutMs, outside: () => [...outside, ...bootstrap],
    routes: (bypass, tunnelDNS) => engine.routes({ bypass, tunnelDNS }) };
}

module.exports = { createNetwork, bootstrapNames, tunnelResolvers };
