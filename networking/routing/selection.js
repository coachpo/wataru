'use strict';

const { EventEmitter, once } = require('node:events');
const { conflicts, lookupWithoutListener } = require('../../core/src/shared/listener.js');
const { loadClientTrust, loadToken } = require('../../core/src/shared/config.js');

const LINK_ERRORS = new Set([
  'ECONNRESET', 'ECONNREFUSED', 'ECONNABORTED', 'EPIPE', 'ETIMEDOUT', 'EHOSTUNREACH',
  'ENETDOWN', 'ENETUNREACH', 'ENOTFOUND', 'EAI_AGAIN', 'ERR_TLS_HANDSHAKE_TIMEOUT',
  'ERR_TUNNEL_CLOSED', 'ERR_ROUTE_UNAVAILABLE',
]);

function transportFailure(error) {
  return LINK_ERRORS.has(error.code) && !['OPEN/RESULT', 'RESPONSE', 'DNS'].includes(error.stage);
}

function unavailable(message, code = 'ERR_ROUTE_UNAVAILABLE') {
  return Object.assign(new Error(message), { code, stage: 'TRANSPORT' });
}

function online(state) {
  return state?.state === 'ready' && (state.kind !== 'uu' || state.session === 'connected');
}

// 用实测样本而非跨用户的固定延迟评定抖动。自动模式下只有超过观测到的
// 延迟波动才替换当前线路，显式偏好与锁定不参与这种比较。
function observe(previous, sample) {
  if (!previous) return { mean: sample, deviation: 0 };
  const error = sample - previous.mean;
  return { mean: previous.mean + error / 4, deviation: previous.deviation + (Math.abs(error) - previous.deviation) / 4 };
}

function createSelection(profile, config, notify) {
  const events = new EventEmitter();
  events.setMaxListeners(0); // 多条建链共等同一批助手就绪，各自受建链期限约束。
  const endpoints = new Map();
  const entries = new Map(profile.routes.map((route) => {
    const { id, endpointID, kind, tokenFile, caFile, serverName } = route;
    const identity = route.identity ?? { token: loadToken({ tokenFile }),
      ...loadClientTrust({ caFile, servername: serverName }, {}) };
    if (!endpoints.has(endpointID)) endpoints.set(endpointID, { opening: 0 });
    return [id, { id, endpointID, kind, identity, slot: endpoints.get(endpointID), generation: 0 }];
  }));
  let listener;
  let active;
  let networkID = profile.networkID ?? 'default';
  let epoch = new AbortController();

  function policy() {
    return profile.routePolicy === 'locked' ? 'locked' :
      profile.routePolicies?.[networkID.split('/')[0]] ?? profile.routePolicy;
  }

  function reset(entry) {
    entry.generation++;
    entry.health = undefined;
    entry.history = undefined;
    entry.unreachable = false;
    entry.legacy = false;
    entry.pending?.abort();
    entry.pending = undefined;
  }

  function update(states) {
    const changed = [];
    for (const state of states) {
      const entry = entries.get(state.id);
      if (!entry || entry.kind !== state.kind || entry.endpointID !== state.endpointID) continue;
      const before = entry.state;
      if (!before || ['state', 'dialHost', 'dialPort', 'generation', 'componentGeneration', 'session', 'path']
        .some((key) => before[key] !== state[key])) {
        reset(entry);
        changed.push(entry);
      }
      entry.state = state;
    }
    events.emit('routes');
    return changed;
  }

  function networkChanged(id) {
    epoch.abort(unavailable('网络环境已变更，请新建连接', 'ERR_NETWORK_CHANGED'));
    epoch = new AbortController();
    networkID = id ?? 'default';
    active = undefined;
    for (const entry of entries.values()) reset(entry);
    events.emit('routes');
  }

  function eligible(decision) {
    const chosen = decision.routeID && entries.get(decision.routeID);
    if (decision.routeID && !chosen) throw unavailable('规则指定的线路不存在', 'ERR_ROUTE_RULE');
    const endpointID = decision.endpointID ?? chosen?.endpointID ?? profile.endpointID;
    const matches = [...entries.values()].filter((r) =>
      r.endpointID === endpointID && (!chosen || r === chosen) && (policy() !== 'locked' || r.id === profile.selectedRouteID));
    if (!matches.length) throw unavailable('出口或线路与当前锁定规则冲突', 'ERR_ROUTE_RULE');
    return matches;
  }

  async function candidates(decision, signal, kind, attempting, onStage) {
    const matches = eligible(decision);
    if (matches.length === 1) attempting?.(pathOf(matches[0]));
    const usable = () => matches.filter((r) => online(r.state));
    // 正在连接的 UU 不阻塞可用的 Cloudflare；没有备选时仍给初次连接建立会话的机会。
    if (!usable().length && matches.every((entry) => entry.kind === 'uu')) onStage?.('UU');
    while (!usable().length && matches.some(({ state }) => !state || state.state === 'starting' ||
      (state.state === 'ready' && ['connecting', 'reconnecting'].includes(state.session)))) {
      try { await once(events, 'routes', { signal }); }
      catch { signal.throwIfAborted(); }
      signal.throwIfAborted();
    }
    const available = usable();
    if (!available.length) {
      const failed = matches.find((entry) => entry.state?.code);
      throw unavailable('没有可用线路', failed?.state.code);
    }
    const preferred = { preferUU: 'uu', preferCloudflare: 'cloudflare' }[policy()];
    const order = available.toSorted((a, b) => {
      if (kind && (a.health?.[kind] === false) !== (b.health?.[kind] === false)) {
        return a.health?.[kind] === false ? 1 : -1;
      }
      if (a.unreachable !== b.unreachable) return a.unreachable ? 1 : -1;
      if (preferred && a.kind !== b.kind) {
        if (a.kind === preferred) return -1;
        if (b.kind === preferred) return 1;
      }
      if (a.history && b.history) {
        const gap = a.history.mean - b.history.mean;
        if (Math.abs(gap) > a.history.deviation + b.history.deviation) return gap;
      }
      if (a.id === active || b.id === active) return a.id === active ? -1 : 1;
      return Number(b.id === profile.selectedRouteID) - Number(a.id === profile.selectedRouteID);
    });
    return order;
  }

  function connection(entry) {
    if (!online(entry.state)) throw unavailable('传输端点已失效');
    const server = { host: entry.state.dialHost, port: entry.state.dialPort };
    if (listener && conflicts(listener, server)) throw unavailable('转发地址指向本地入口', 'ERR_SELF');
    const serverLookup = listener?.port === server.port ? lookupWithoutListener(listener) : undefined;
    return { connectTimeoutMs: config.connectTimeoutMs, heartbeatTimeoutMs: config.heartbeatTimeoutMs,
      stallTimeoutMs: config.stallTimeoutMs, ...entry.identity, server, serverLookup };
  }

  function record(entry, generation, started, { stage, error, capabilities }) {
    if (generation !== entry.generation || error?.code === 'ABORT_ERR' || error?.stage === 'OPEN/RESULT') return;
    if (error?.code === 'ERR_TARGET' || error?.code === 'ERR_TARGET_DNS' ||
        error?.code === 'ERR_TUN_DEVICE' || error?.code === 'ERR_TUNNEL_CAPABILITY') return;
    const elapsed = Math.round(performance.now() - started);
    entry.health = { ...entry.health, ...capabilities, checkedAt: new Date().toISOString(),
      healthy: !error, stage: error?.stage ?? stage, code: error?.code, latencyMs: elapsed };
    if (!error) {
      entry.unreachable = false;
      if (stage === 'AUTH') entry.history = observe(entry.history, elapsed);
      notify?.(entry.id, entry.state.dialPort);
    } else if (transportFailure(error)) entry.unreachable = true;
  }

  function pathOf(entry) {
    return { routeID: entry.id, endpointID: entry.endpointID, componentGeneration: entry.state?.componentGeneration };
  }

  function allowed(routeID) {
    return policy() !== 'locked' || profile.selectedRouteID === routeID;
  }

  function pending(signal) {
    return AbortSignal.any([epoch.signal, signal]);
  }

  // 交接后不再进入此循环，HTTP 响应乃至任何业务字节都不会被路由器重发。
  async function connect(decision, lifetime, open, { kind, probe = false, attempting, deadline, onStage } = {}) {
    const signal = pending(lifetime);
    const end = deadline ?? performance.now() + config.connectTimeoutMs;
    let choices = await candidates(decision, signal, kind, attempting, onStage);
    signal.throwIfAborted();
    const slot = choices[0].slot;
    slot.opening++;
    try {
      // 短暂的主动探测不能抢走只允许一条连接的出口名额。
      if (slot.check) {
        const cancel = Promise.withResolvers();
        const abort = () => cancel.reject(signal.reason);
        signal.addEventListener('abort', abort, { once: true });
        // 探测与每条候选各占一份剩余预算。探测被业务抢占不是线路故障，
        // 不能让一条迟迟不完成 TLS 的线路耗尽所有备选的总期限。
        const checking = [...entries.values()].find((item) => item.slot === slot && item.pending);
        const wait = Math.max(1, Math.floor((end - performance.now()) / (choices.length + 1)));
        const timer = setTimeout(() => {
          checking?.pending?.abort();
          cancel.resolve();
        }, wait);
        try { await Promise.race([slot.check, cancel.promise]); }
        finally {
          clearTimeout(timer);
          signal.removeEventListener('abort', abort);
        }
        signal.throwIfAborted();
        choices = await candidates(decision, signal, kind, attempting, onStage);
      }
      signal.throwIfAborted();
      return await tryRoutes(choices, signal, lifetime, end, open, { kind, probe, attempting });
    } finally { slot.opening--; }
  }

  async function tryRoutes(choices, signal, lifetime, deadline, open, { kind, probe, attempting }) {
    let last;
    for (const [index, entry] of choices.entries()) {
      signal.throwIfAborted();
      const { id, endpointID, generation } = entry;
      const started = performance.now();
      const attempt = new AbortController();
      const cancel = () => attempt.abort(signal.reason);
      signal.addEventListener('abort', cancel, { once: true });
      const remaining = choices.length - index;
      // 只为外层 TCP/TLS 和认证分配备选预算。发 OPEN 后不切线，目标仍享有剩余全部期限。
      const timer = remaining === 1 ? undefined : setTimeout(() => {
        attempt.abort(Object.assign(new Error('线路建链超时'), { code: 'ETIMEDOUT' }));
      }, Math.max(1, Math.floor((deadline - started) / remaining)));
      const authenticated = () => clearTimeout(timer);
      try {
        const path = pathOf(entry);
        attempting?.(path);
        const result = await open(connection(entry), AbortSignal.any([lifetime, attempt.signal]), authenticated);
        if (signal.aborted || attempt.signal.aborted || generation !== entry.generation) {
          (result.stream ?? result).destroy();
          signal.throwIfAborted();
          attempt.signal.throwIfAborted();
          throw unavailable('线路在交接前已变更');
        }
        record(entry, generation, started, { stage: 'OPEN/RESULT', capabilities: result.capabilities });
        if (!probe) active = id;
        return { result, routeID: id, endpointID };
      } catch (error) {
        signal.throwIfAborted();
        record(entry, generation, started, { stage: 'TCP/TLS', error });
        if (!transportFailure(error) && !(kind && error.code === 'ERR_TUNNEL_CAPABILITY')) throw error;
        last = error;
      } finally {
        clearTimeout(timer);
        signal.removeEventListener('abort', cancel);
      }
    }
    throw last;
  }

  function sample() {
    const routes = [...entries.values()].map(({ state, health, id, endpointID, kind }) => {
      const { code, path, access } = state ?? {};
      return { id, endpointID, kind, generation: state?.componentGeneration, state: state?.state ?? 'starting',
        path, access, ...health, code: code ?? health?.code };
    });
    return { routes, activeRouteID: active, networkID, routePolicy: policy() };
  }

  return { update, networkChanged, sample, connect, record, connection, online, allowed, pending,
    entries, bind(address) { listener = address; } };
}

module.exports = { createSelection, transportFailure };
