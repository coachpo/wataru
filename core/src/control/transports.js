'use strict';

const path = require('node:path');
const { parseAuthority } = require('../shared/address.js');
const { UUTransport } = require('./uu.js');
const cloudflare = require('./cloudflare.js');

const STARTUP_MS = 15_000;
const FAST_EXIT_MS = 10_000;
const UU_SHUTDOWN_MS = 4_500;
const LINK_ERRORS = new Set([
  'ECONNREFUSED', 'ECONNRESET', 'ECONNABORTED', 'EPIPE', 'ETIMEDOUT', 'ERR_TLS_HANDSHAKE_TIMEOUT', 'ERR_TUNNEL_CLOSED',
]);

/** ready 只表示存在可拨号的本地端点；会话、TLS、认证、目标和响应分别判定。 */
function createTransportPool({ routes, onChange, restartDelayMs = 1000, maxDelayMs = 30_000 }) {
  const entries = routes.map((route) => ({ route, status: { state: 'stopped' }, failures: 0, componentGeneration: 0 }));
  let running = false;
  let stopping;
  let network = 0;
  let packetRoutes = false;
  let collecting;

  function snapshot() {
    // 决不能把带有 tokenFile、caFile、状态路径或设备 ID 的输入配置原样交给调用方。
    return entries.map(({ route, status, outside, componentGeneration }) => {
      const { id, endpointID, kind } = route;
      const hosts = new Set();
      if (running) {
        if (kind === 'tcp') hosts.add(route.dialHost);
        if (kind === 'cloudflare') hosts.add(route.cloudflare.hostname);
        for (const host of outside ?? []) hosts.add(host);
      }
      return { id, endpointID, kind, componentGeneration, ...status, outside: [...hosts] };
    });
  }

  const changed = () => { if (running) onChange?.(snapshot()); };

  function launch(entry) {
    const { route } = entry;
    entry.componentGeneration++;
    entry.status = { state: 'starting' };
    entry.restart = undefined;
    const began = performance.now();
    const closed = Promise.withResolvers();
    entry.closed = closed.promise;
    let adapter;
    let terminating = false;
    let startupError;
    let force;
    const timeout = setTimeout(() => {
      startupError = route.kind === 'uu' ? 'ERR_UU_HELPER' : 'ERR_CLOUDFLARE_LISTENER';
      entry.stop();
    }, STARTUP_MS);
    entry.stop = () => {
      if (terminating) return;
      terminating = true;
      clearTimeout(timeout);
      adapter.stop();
      if (route.kind === 'uu') force = setTimeout(() => adapter.kill(), UU_SHUTDOWN_MS);
    };

    function onExit(code) {
      clearTimeout(timeout);
      clearTimeout(force);
      entry.stop = undefined;
      entry.uu = undefined;
      entry.cloudflare = undefined;
      entry.outside = undefined;
      closed.resolve();
      if (!running) return;
      if (code === 'ERR_CLOUDFLARE_CLEANUP') {
        entry.status = { state: 'failed', code };
        changed();
        return;
      }
      // 只对退出的进程退避；UU 会话中断由 uu-client 自己恢复，不能再开一个重连循环。
      if (performance.now() - began >= FAST_EXIT_MS) entry.failures = 0;
      const delay = Math.min(maxDelayMs, restartDelayMs * 2 ** entry.failures);
      if (delay < maxDelayMs) entry.failures++;
      entry.status = { state: 'backoff', code: startupError ?? code, retryAt: new Date(Date.now() + delay).toISOString() };
      entry.restart = setTimeout(() => {
        launch(entry);
        changed();
      }, delay);
      changed();
    }

    if (route.kind === 'uu') {
      adapter = new UUTransport(route.uu, {
        onExit, onReady() {},
        onChange(_previous, state) {
          if (terminating) return;
          clearTimeout(timeout);
          const { host: dialHost, port: dialPort } = parseAuthority(state.listen, null);
          const info = adapter.snapshot();
          if (!collecting && Array.isArray(state.outside)) entry.outside = state.outside;
          entry.status = {
            state: 'ready', dialHost, dialPort, ...info, code: info.problem,
            path: info.session === 'connected' && info.route !== 'unknown' ? info.route : undefined,
          };
          changed();
        },
      });
      entry.uu = adapter;
      return;
    }

    try {
      adapter = cloudflare.startCloudflare(route.cloudflare, {
        onExit,
        onChange({ port, code }) {
          if (terminating) return;
          if (port) {
            clearTimeout(timeout);
            entry.status = { state: 'ready', dialHost: '127.0.0.1', dialPort: port, access: 'unknown' };
          } else if (entry.status.code !== code) {
            entry.status.code = code;
            if (code === 'ERR_CLOUDFLARE_LOGIN_REQUIRED' || code === 'ERR_CLOUDFLARE_BROWSER') {
              entry.status.access = 'loginRequired';
            }
            if (code === 'ERR_CLOUDFLARE_DENIED') entry.status.access = 'denied';
          } else return;
          changed();
        },
      });
      entry.cloudflare = adapter;
    } catch (error) {
      clearTimeout(timeout);
      entry.stop = undefined;
      entry.status = { state: 'failed', code: error.code };
      closed.resolve();
    }
  }

  function start() {
    if (running || stopping) return;
    running = true;
    const uuDirectories = new Set();
    for (const entry of entries) {
      const { route } = entry;
      if (route.kind === 'tcp') {
        entry.componentGeneration++;
        entry.status = { state: 'ready', dialHost: route.dialHost, dialPort: route.dialPort };
        continue;
      }
      if (route.kind === 'uu') {
        // 选中线路排在前面；同一账号目录的 run 锁不能靠复制登录文件绕过。
        const directory = path.resolve(route.uu.stateDir);
        if (uuDirectories.has(directory)) {
          entry.status = { state: 'failed', code: 'ERR_UU_ALREADY_RUNNING' };
          continue;
        }
        uuDirectories.add(directory);
      }
      launch(entry);
    }
    changed();
  }

  function stop() {
    if (stopping) return stopping;
    running = false;
    for (const entry of entries) {
      clearTimeout(entry.restart);
      entry.stop?.();
    }
    stopping = Promise.all(entries.map((entry) => entry.closed)).then(() => {
      for (const entry of entries) entry.status = { state: 'stopped' };
      onChange?.(snapshot());
    });
    return stopping;
  }

  async function networkChanged() {
    if (!running) return;
    const currentNetwork = ++network;
    for (const entry of entries) {
      if (entry.restart) {
        clearTimeout(entry.restart);
        launch(entry);
      } else if (!packetRoutes) entry.uu?.refresh();
    }
    if (packetRoutes) await refreshOutside();
    if (network === currentNetwork) changed();
  }

  /** 供入口在配置 IP 路由前取一次外层地址；仅用于进程间路由控制，不进日志或界面。 */
  async function refreshOutside() {
    if (!running) return snapshot();
    packetRoutes = true;
    if (collecting?.network !== network) {
      const batch = { network };
      collecting = batch;
      batch.result = collect(batch);
    }
    return collecting.result;
  }

  async function collect(batch) {
    // 路由更新之前保留在用的排除项。所有组件采样结束后一次替换；失败和空集含义不同。
    const samples = new Map();
    await Promise.all(entries.map(async (entry) => {
      if (entry.status.state !== 'ready') return;
      if (entry.uu) return entry.uu.refresh();
      const component = entry.cloudflare;
      if (!component) return;
      const addresses = await component.outside(batch.network);
      if (addresses) samples.set(component, addresses);
    }));
    if (!running) return snapshot();
    // IP 会话启动与切网交错时，旧请求也必须等新网络就绪，不能带着已失效的地址装载路由。
    if (batch !== collecting) return collecting?.result ?? snapshot();
    collecting = undefined;
    for (const entry of entries) {
      const addresses = entry.uu?.state?.outside ?? samples.get(entry.cloudflare);
      if (Array.isArray(addresses)) entry.outside = addresses;
    }
    return snapshot();
  }

  /** 只用本次实际经过的组件解释外层故障，不能用当前默认线路覆盖先前的业务结论。 */
  async function explain(routeID, report) {
    if (!running || !routeID || report.action === 'direct' || report.httpStatus >= 400 || report.resultByte ||
        (report.routeID && report.routeID !== routeID)) return report;
    const entry = entries.find(({ route }) => route.id === routeID);
    if (!entry || (report.componentGeneration != null && report.componentGeneration !== entry.componentGeneration)) {
      return report;
    }
    if (entry.uu) {
      if (!report.code && !report.outcome && report.stage === 'TCP/TLS' && entry.uu.problem()) {
        return { ...report, stage: 'UU' };
      }
      return entry.uu.explain(report);
    }
    if (entry.route.kind !== 'cloudflare' || report.stage !== 'TCP/TLS' || !LINK_ERRORS.has(report.code)) return report;
    const component = entry.cloudflare;
    if (component && (!await component.synchronize() || component !== entry.cloudflare || !running)) return report;
    const { code } = entry.status;
    if (!code?.startsWith('ERR_CLOUDFLARE_')) return report;
    return { ...report, code, retryable: code === 'ERR_CLOUDFLARE_CONNECT' || code === 'ERR_CLOUDFLARE_HELPER' };
  }

  // 只有经本条线路真实建链后才清除旧提示；别把迟到的结果应用到新的监听端点。
  function connected(routeID, dialPort) {
    const entry = entries.find(({ route }) => route.id === routeID && route.kind === 'cloudflare');
    if (!running || !entry?.status.code || entry.status.state !== 'ready') return;
    if (dialPort !== undefined && entry.status.dialPort !== dialPort) return;
    delete entry.status.code;
    entry.status.access = 'unknown';
    changed();
  }

  return { start, snapshot, stop, networkChanged, connected, refreshOutside, explain };
}

module.exports = { createTransportPool };
