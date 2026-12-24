'use strict';

const { timingSafeEqual } = require('node:crypto');
const { once } = require('node:events');
const net = require('node:net');
const tls = require('node:tls');
const { SocketReader } = require('../shared/socket-reader.js');
const { endSoon, relay } = require('../shared/relay.js');
const { HANDSHAKE_TIMEOUT_MS } = require('../shared/config.js');
const { openTunnel, claimTunnel } = require('./open-tunnel.js');
const { packetRoutes } = require('./packet-routes.js');
const { openUdp } = require('../packet/udp.js');
const { failure } = require('../packet/protocol.js');
const { watchDrain } = require('../packet/frames.js');
const { FramedSocket } = require('../tunnel/framed-socket.js');
const { BRIDGE_ALPN } = require('../tunnel/protocol.js');
const { createBridgeIdentity } = require('./bridge-identity.js');
const { parseIP, formatIP } = require('../../../networking/policy/address.js');

const MAX_HELLO = 128 * 1024; // 包含单条 65535 字节 DNS 报文的 base64、元数据与认证字段。
const OK = '{"ok":true}\n';

function reply(socket, message) {
  endSoon(socket, JSON.stringify(message) + '\n');
}

async function handshake(socket, secret) {
  const reader = new SocketReader(socket);
  // 扩展先核对 TLS 叶证书和 ALPN，随后只提交本代令牌。确认前不接收应用和目标信息。
  let token;
  try {
    token = await reader.read(secret.length);
  } catch {
    reader.release();
    socket.destroy();
    return;
  }
  if (!timingSafeEqual(secret, token) || reader.length) {
    reader.release();
    endSoon(socket, Buffer.of(1));
    return;
  }
  socket.write(Buffer.of(0));
  const bytes = await reader.waitFor(() => {
    const end = reader.buffered().indexOf(10);
    if (end > MAX_HELLO || (end < 0 && reader.length >= MAX_HELLO)) throw failure('ERR_BRIDGE', '扩展请求过长');
    return end < 0 ? null : reader.take(end + 1);
  });
  if (reader.release().length) throw failure('ERR_BRIDGE', '扩展不能在接管确认前发送数据');
  return JSON.parse(bytes.toString('utf8'));
}

function destination({ domain, host, port, app }) {
  if (!host || typeof host !== 'string' || !Number.isInteger(port) || port < 1 || port > 65535) {
    throw failure('ERR_BRIDGE_TARGET', '无效的扩展目标');
  }
  // 目标和域名取自同一次系统流，不从反向 DNS 或共享地址缓存猜测。
  const ip = net.isIP(host) ? (host.includes('%') ? host : formatIP(parseIP(host))) : undefined;
  return { host: domain || ip || host, ip, port, app, capture: 'transparent' };
}

async function transparentTCP(socket, config, request, ready) {
  const target = destination(request);
  const result = await openTunnel(config, target, 'NE', 'TCP', socket);
  const tunnel = claimTunnel(result, socket);
  if (!tunnel) throw failure(result.code ?? 'ERR_CONNECT', '透明 TCP 连接失败');
  ready();
  socket.write(OK);
  // NWConnection 使用 TLS 时不能通过普通 FIN 单独关闭一侧，沿用 DATA/END 表达业务半关。
  const framed = new FramedSocket(socket, null, config.heartbeatTimeoutMs, config.heartbeatTimeoutMs, BRIDGE_ALPN);
  watchDrain(tunnel, framed, config.stallTimeoutMs);
  watchDrain(framed, framed, config.stallTimeoutMs);
  relay(tunnel, framed, config.stallTimeoutMs, result.trace?.relayFailed);
}

async function dnsQuery(socket, network, request, signal) {
  const { query, host, port, app, protocol } = request;
  if (port !== 53 || !['udp', 'tcp'].includes(protocol)) throw failure('ERR_DNS', '无效 DNS 端点');
  try {
    const answer = await network.dns.answer(Buffer.from(query, 'base64'), { host, port, app, protocol, signal });
    reply(socket, { ok: true, answer: answer.toString('base64') });
  } catch (error) {
    if (error.code !== 'ERR_DNS_LOCAL') throw error;
    reply(socket, { ok: true, direct: true });
  }
}

async function datagrams(socket, config, request, routes, signal, ready) {
  const { network, metrics, stallTimeoutMs } = config;
  const { kind } = request;
  const ip = kind === 'ip';
  const target = ip ? { host: '10.77.0.1', port: 0, capture: 'tun' } : destination(request);
  const trace = metrics.begin(socket, target, ip ? 'IP' : 'UDP');
  if (!ip) socket.setTimeout(stallTimeoutMs, () => socket.destroy());
  let stream;
  try {
    const result = await network.packet({ kind, target, mtu: network.profile.capture.mtu, signal }, (path) =>
      trace.path({ ...path, app: target.app, capture: target.capture }));
    const { action } = result;
    if (action === 'direct') {
      const attach = await openUdp({ host: target.ip ?? target.host, port: target.port },
        { dnsLookup: network.dns.lookup, stallTimeoutMs }, signal);
      signal.throwIfAborted();
      ready();
      socket.write(OK);
      trace.handoff(socket, attach(socket));
      return;
    }
    stream = result.stream;
    const plan = ip ? await routes.activate(result, signal) : undefined;
    signal.throwIfAborted();
    if (stream.destroyed) throw failure('ERR_TUNNEL_CLOSED', '数据报通路已关闭');
    ready();
    trace.handoff(stream);
    // IP 和 UDP 只有完整数据报，不采用代理 TCP 的独立半关闭语义。
    socket.write(plan ? JSON.stringify({ ok: true, ...plan }) + '\n' : OK);
    stream.once('close', () => { if (!socket.writableEnded) socket.destroy(); });
    watchDrain(stream, stream, stallTimeoutMs);
    watchDrain(socket, stream, stallTimeoutMs);
    socket.pipe(stream).pipe(socket);
  } catch (error) {
    stream?.destroy();
    trace.failed(error.stage ?? 'OPEN/RESULT', error.code ?? 'ERR_BRIDGE');
    throw error;
  }
}

async function serve(socket, config, routes, secret) {
  const { network } = config;
  const { mode, dnsProxy } = network.profile.capture;
  const lifetime = new AbortController();
  const { signal } = lifetime;
  const cancel = () => lifetime.abort(failure('ABORT_ERR', '扩展已断开'));
  socket.once('close', cancel);
  socket.setTimeout(HANDSHAKE_TIMEOUT_MS, () => socket.destroy());
  const request = await handshake(socket, secret);
  if (request === undefined) return;
  socket.setTimeout(0);
  signal.throwIfAborted();
  // READY 前扩展无权发业务字节，也没有业务半关；此时的 FIN 必须取消在途 OPEN。
  const abandoned = () => { cancel(); socket.destroy(); };
  socket.once('end', abandoned);
  socket.once('data', abandoned);
  if (socket.readableEnded) abandoned();
  const ready = () => {
    signal.throwIfAborted();
    socket.off('end', abandoned);
    socket.off('data', abandoned);
  };
  const timer = setTimeout(() => lifetime.abort(failure('ETIMEDOUT', '扩展建链超时')), config.connectTimeoutMs);
  try {
    const { kind } = request;
    if (kind === 'probe') return reply(socket, { ok: true });
    if (kind === 'routes' && mode === 'tun') { ready(); return routes.watch(socket); }
    if (kind === 'dns' && dnsProxy) return await dnsQuery(socket, network, request, signal);
    if (kind === 'tcp' && mode === 'transparent') return await transparentTCP(socket, config, request, ready);
    if ((kind === 'ip' && mode === 'tun') || (kind === 'udp' && mode === 'transparent')) {
      return await datagrams(socket, config, request, routes, signal, ready);
    }
    throw failure('ERR_CAPTURE_MODE', '当前接管方式不允许此请求');
  } finally {
    clearTimeout(timer);
  }
}

/** 会话凭据仅经私有监管通道和 NE 配置分发。组件重启仍在同代入口上重连。 */
async function startBridge(config, bridgePort = 0, identity = createBridgeIdentity()) {
  const { key, cert, certificate, token } = identity;
  const secret = Buffer.from(token, 'base64');
  const routes = packetRoutes(config.network, config.stallTimeoutMs);
  // 端口在 worker 换代间可能被其他进程占用。Provider 在提交目标前必须确认持有同代密钥的对端。
  const server = tls.createServer({
    minVersion: 'TLSv1.3', maxVersion: 'TLSv1.3', ciphers: 'TLS_CHACHA20_POLY1305_SHA256',
    ALPNProtocols: [BRIDGE_ALPN], handshakeTimeout: HANDSHAKE_TIMEOUT_MS, noDelay: true,
    key, cert,
  }, (socket) => {
    socket.on('error', () => socket.destroy());
    if (socket.alpnProtocol !== BRIDGE_ALPN) return socket.destroy();
    socket.allowHalfOpen = true;
    serve(socket, config, routes, secret).catch((error) => {
      if (!socket.destroyed) reply(socket, { ok: false, code: error.code ?? 'ERR_BRIDGE' });
    });
  });
  server.on('tlsClientError', (_error, socket) => socket.destroy());
  if (config.maxConnections) server.maxConnections = config.maxConnections + 1; // 含路由订阅
  server.listen(bridgePort, '127.0.0.1');
  await once(server, 'listening');
  server.on('error', (error) => require('../shared/log.js').log('扩展监听错误 ' + error.code));
  return { bridgePort: server.address().port, token, certificate };
}

module.exports = { startBridge };
