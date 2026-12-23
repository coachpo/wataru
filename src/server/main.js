'use strict';

const { canonicalHost, formatTarget, isLoopbackHost, parseFixedTarget } = require('../shared/address.js');
const { parseArgv, parseNonNegativeInt } = require('../shared/cli.js');
const {
  HANDSHAKE_TIMEOUT_MS, assertSupportedRuntime, loadCommonConfig, loadToken, loadServerIdentity,
} = require('../shared/config.js');
const { log, fail, installProcessGuards, DROP_LOG_INTERVAL_MS } = require('../shared/log.js');
const { writeTo, endSoon, relay } = require('../shared/relay.js');
const { startService } = require('../shared/service.js');
const { serverHandshake } = require('../tunnel/handshake.js');
const { mapConnectError, STATUS, STATUS_LABEL } = require('../tunnel/protocol.js');
const { createTlsServer } = require('../tunnel/tls-transport.js');
const { dial } = require('./dial.js');
const { createDnsLookup } = require('./dns.js');

const DEFAULT_PORT = 57723;
const DEFAULT_HOST = '127.0.0.1';
const DEFAULT_DNS_TTL_SECONDS = 60;

const FLAGS = {
  '-p': 'port',
  '--port': 'port',
  '-h': 'host',
  '--host': 'host',
  '--token-file': 'tokenFile',
  '--cert-file': 'certFile',
  '--key-file': 'keyFile',
  '--allow-target': 'allowTarget',
  '--connect-timeout': 'connectTimeoutMs',
  '--heartbeat-timeout': 'heartbeatTimeoutMs',
  '--stall-timeout': 'stallTimeoutMs',
  '--max-connections': 'maxConnections',
  '--dns-ttl': 'dnsTtl',
  '--help': 'help',
};

const HELP = [
  '用法: node server.js [选项]',
  '',
  '加密隧道中转端：解密客户端流量 → 连接目标 → 加密回传。不提供本地 SOCKS5/HTTP 代理。',
  '',
  '  -p, --port <端口>             监听端口（默认 57723）',
  '  -h, --host <地址>             监听地址（默认 127.0.0.1）',
  '      --token-file <路径>      32 字节随机客户端凭据的 base64url 文件',
  '      --cert-file <路径>       服务器 PEM 证书链（必填）',
  '      --key-file <路径>        对应 PEM 私钥（必填，权限应为 600）',
  '      --allow-target <主机:端口> 仅允许此 TCP 目标（默认不限）；域名不区分大小写，拒绝时不查 DNS',
  '                               IPv6 写作 [IPv6]:端口，仅支持十六进制分组及 ::',
  '      --connect-timeout <毫秒>  连接上游目标的超时（默认 15000）',
  '      --heartbeat-timeout <毫秒> 隧道存活超时（默认 90000）',
  '      --stall-timeout <毫秒>    背压与半关闭无进展超时（默认 300000）',
  '      --max-connections <数量>  并发连接上限（默认 1024，0 表示不限制）',
  '      --dns-ttl <秒>            DNS 缓存有效期（默认 60，0 表示不缓存）',
  '      --help                    显示本帮助',
  '',
  '也可用 TUNNEL_TOKEN_FILE / TUNNEL_TOKEN / TUNNEL_TLS_CERT_FILE / TUNNEL_TLS_KEY_FILE，',
  '以及 TUNNEL_PORT / TUNNEL_HOST / TUNNEL_ALLOW_TARGET / TUNNEL_CONNECT_TIMEOUT_MS / TUNNEL_MAX_CONNECTIONS / TUNNEL_DNS_TTL。',
  '存活与无进展期限可用 TUNNEL_HEARTBEAT_TIMEOUT_MS / TUNNEL_STALL_TIMEOUT_MS。',
  '仅接受 TLS 1.3 与 simple-tunnel/6，客户端认证成功后才连接目标。',
  '',
].join('\n');

function loadConfig(argv) {
  const args = parseArgv(argv, FLAGS);

  if (args.help) {
    process.stdout.write(HELP);
    process.exit(0);
  }
  assertSupportedRuntime();

  const common = loadCommonConfig(args, { defaultHost: DEFAULT_HOST, defaultPort: DEFAULT_PORT, portName: '端口' });
  const dnsTtlSeconds = parseNonNegativeInt(
    args.dnsTtl ?? process.env.TUNNEL_DNS_TTL ?? DEFAULT_DNS_TTL_SECONDS,
    'DNS 缓存有效期',
  );

  const allowTarget = parseFixedTarget(args.allowTarget ?? process.env.TUNNEL_ALLOW_TARGET, '--allow-target');
  return { ...common, allowTarget, dnsTtlMs: dnsTtlSeconds * 1000, token: loadToken(args), ...loadServerIdentity(args) };
}

/** 同一窗口内区分 TLS、AUTH、OPEN，避免最后一条错误掩盖其他阶段的失败。 */
function createHandshakeFailureLogger() {
  const stages = new Map();
  let timer = null;
  return (stage, error, peer) => {
    const bucket = stages.get(stage) ?? { count: 0, timeouts: 0 };
    bucket.count++;
    if (error.code === 'ETIMEDOUT' || error.code === 'ERR_TLS_HANDSHAKE_TIMEOUT') bucket.timeouts++;
    bucket.last = peer ? `${peer}: ${error.message}` : error.message;
    stages.set(stage, bucket);
    if (timer !== null) return;
    timer = setTimeout(() => {
      for (const [phase, { count, timeouts, last }] of stages) {
        log(`握手失败 [${phase}] ${count} 次，其中超时 ${timeouts} 次（最近一次: ${last}）`);
      }
      stages.clear();
      timer = null;
    }, DROP_LOG_INTERVAL_MS);
    timer.unref();
  };
}

async function serve(client, config, trackUpstream) {
  const peer = `${client.remoteAddress}:${client.remotePort}`;
  client.setNoDelay(true);
  const onTimeout = () => {
    client.destroy(Object.assign(new Error(`握手阶段空闲超时（${HANDSHAKE_TIMEOUT_MS}ms）`), { code: 'ETIMEDOUT' }));
  };
  client.setTimeout(HANDSHAKE_TIMEOUT_MS, onTimeout);

  let tunnel;
  try {
    tunnel = await serverHandshake(client, config.token, config.heartbeatTimeoutMs);
  } catch (err) {
    config.logHandshakeFailure('AUTH', err, peer);
    // AUTH 拒绝已由协议层发送失败应答并结束；其他失败直接取消 TLS。
    if (!client.writableEnded) client.destroy();
    return;
  }

  let target;
  try {
    target = await tunnel.readTarget();
  } catch (err) {
    config.logHandshakeFailure('OPEN', err, peer);
    tunnel.destroy();
    return;
  }

  client.setTimeout(0);
  client.off('timeout', onTimeout);
  if (config.allowTarget) {
    const allowed = config.allowTarget;
    if (target.port !== allowed.port || canonicalHost(target.host) !== canonicalHost(allowed.host)) {
      log(`拒绝 [OPEN] ${peer}: 请求目标不在允许范围内`);
      endSoon(tunnel, Buffer.from([STATUS.NOT_ALLOWED]));
      return;
    }
    // 比较和拨号使用同一个配置目标，不用对端给出的等价拼写重新解析。
    target = allowed;
  }
  const targetText = formatTarget(target);
  const controller = new AbortController();
  const onTunnelClose = () => {
    controller.abort(Object.assign(new Error('隧道已关闭，取消目标连接'), { code: 'ABORT_ERR' }));
  };
  // end 是合法的单向结束；只有完整关闭才取消尚未接通的目标。
  tunnel.once('close', onTunnelClose);
  if (tunnel.destroyed) onTunnelClose();
  let upstream;
  try {
    upstream = await dial({
      host: target.host,
      port: target.port,
      timeoutMs: config.connectTimeoutMs,
      lookup: config.dnsLookup,
      signal: controller.signal,
    });
    // TCP connect 已成功而 await 尚未恢复时，dial 已移除自己的取消监听。
    if (controller.signal.aborted || tunnel.destroyed) {
      upstream.destroy();
      return;
    }
    // 上游也可能在 connect 与接管之间复位。单向 FIN 仍能交给 relay 正常转发。
    if (upstream.destroyed || upstream.errored) {
      throw upstream.errored ?? new Error('目标连接在接管前关闭');
    }
  } catch (err) {
    upstream?.destroy();
    if (controller.signal.aborted || tunnel.destroyed) return;
    const connectError = mapConnectError(err, targetText);
    log(`失败 ${peer} → ${targetText}: ${connectError.message}（应答 ${STATUS_LABEL[connectError.status]}）`);
    endSoon(tunnel, Buffer.from([connectError.status]));
    return;
  } finally {
    tunnel.off('close', onTunnelClose);
  }
  // RESULT 只发送一次，成功后的故障必须通过关闭传播，不能再插入状态字节。
  trackUpstream(upstream);
  writeTo(tunnel, Buffer.from([STATUS.OK]));
  tunnel.monitor();
  tunnel.once('error', (err) => log(`中断 [出口] ${peer} → ${targetText}: ${err.message}`));
  log(`隧道 ${peer} → ${targetText}`);
  relay(tunnel, upstream, config.stallTimeoutMs);
}

function main() {
  let config;
  try {
    config = loadConfig(process.argv.slice(2));
  } catch (err) {
    fail(err.message);
    return;
  }

  installProcessGuards();

  config.logHandshakeFailure = createHandshakeFailureLogger();

  config.dnsLookup = createDnsLookup(config.dnsTtlMs);

  startService({
    host: config.host,
    port: config.port,
    maxConnections: config.maxConnections,
    serverFactory: (accept) => {
      const server = createTlsServer({ key: config.key, cert: config.cert, handshakeTimeout: HANDSHAKE_TIMEOUT_MS }, accept);
      server.on('tlsClientError', (err) => config.logHandshakeFailure('TLS', err));
      return server;
    },
    serve: (client, trackUpstream) => serve(client, config, trackUpstream),
    onListening: (port) => {
      log(`隧道服务器已监听 ${config.host}:${port}（连接上限 ${config.maxConnections || '不限'}）`);
      if (config.allowTarget) log(`仅允许目标 ${formatTarget(config.allowTarget)}`);
      log(`传输: TLS 1.3 / simple-tunnel/6；目标拨号 ${config.connectTimeoutMs}ms，存活 ${config.heartbeatTimeoutMs}ms，无进展 ${config.stallTimeoutMs}ms`);
      if (!isLoopbackHost(config.host)) {
        log('注意: TLS 入口监听非回环地址，请核对可访问该端口的网络范围。');
      }
    },
  });
}

module.exports = { main };
