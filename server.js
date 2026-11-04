#!/usr/bin/env node
'use strict';

/**
 * 加密隧道服务器（中转端）。
 *
 * 只做三件事：完成隧道握手（解密客户端流量）、按客户端要求连接上游目标、双向加密转发。
 * 本进程不提供任何本地 SOCKS5 / HTTP 代理服务；客户端用 client.js 在本机跑 SOCKS5。
 *
 * 对端（client.js）发来的每条隧道连接对应一个目标，服务器用系统解析器（带 TTL 缓存）
 * 解析目标域名，因此客户端本机不会泄漏 DNS 查询。
 */

const {
  HANDSHAKE_TIMEOUT_MS,
  DROP_LOG_INTERVAL_MS,
  log,
  fail,
  installProcessGuards,
  writeTo,
  endSoon,
  relay,
  rejectSocket,
  formatTarget,
  dial,
  createDnsLookup,
  parseArgv,
  parseNonNegativeInt,
  loadCommonConfig,
  isLoopbackHost,
  startService,
} = require('./util.js');
const { mapConnectError, serverHandshake, STATUS, STATUS_LABEL } = require('./tunnel.js');
const { createTlsServer } = require('./tls-transport.js');
const { assertSupportedRuntime, loadToken, loadServerIdentity } = require('./config.js');

const DEFAULT_PORT = 57723;
const DEFAULT_HOST = '0.0.0.0';
const DEFAULT_DNS_TTL_SECONDS = 60;

// 选项 → 结果字段（解析和取值在 util.js 的 parseArgv）。
const FLAGS = {
  '-p': 'port',
  '--port': 'port',
  '-h': 'host',
  '--host': 'host',
  '--token-file': 'tokenFile',
  '--cert-file': 'certFile',
  '--key-file': 'keyFile',
  '--connect-timeout': 'connectTimeoutMs',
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
  '  -h, --host <地址>             监听地址（默认 0.0.0.0）',
  '      --token-file <路径>      32 字节随机客户端凭据的 base64url 文件',
  '      --cert-file <路径>       服务器 PEM 证书链（必填）',
  '      --key-file <路径>        对应 PEM 私钥（必填，权限应为 600）',
  '      --connect-timeout <毫秒>  连接上游目标的超时（默认 15000）',
  '      --max-connections <数量>  并发连接上限（默认 1024，0 表示不限制）',
  '      --dns-ttl <秒>            DNS 缓存有效期（默认 60，0 表示不缓存）',
  '      --help                    显示本帮助',
  '',
  '也可用 TUNNEL_TOKEN_FILE / TUNNEL_TOKEN / TUNNEL_TLS_CERT_FILE / TUNNEL_TLS_KEY_FILE，',
  '以及 TUNNEL_PORT / TUNNEL_HOST / TUNNEL_CONNECT_TIMEOUT_MS / TUNNEL_MAX_CONNECTIONS / TUNNEL_DNS_TTL。',
  '只支持 TLS 1.3 与 simple-tunnel/5；两端须同步升级，不提供旧协议回退。',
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

  return { ...common, dnsTtlMs: dnsTtlSeconds * 1000, token: loadToken(args), ...loadServerIdentity(args) };
}

/**
 * 握手失败的日志聚合：服务器默认监听 0.0.0.0，端口会被扫描器敲，
 * 逐条记日志既没用又会把有价值的行淹掉。
 */
function createHandshakeFailureLogger() {
  let count = 0;
  let last = '';
  let timer = null;
  return (message) => {
    count += 1;
    last = message;
    if (timer !== null) return;
    timer = setTimeout(() => {
      log(`握手失败 ${count} 次（最近一次: ${last}）`);
      count = 0;
      last = '';
      timer = null;
    }, DROP_LOG_INTERVAL_MS);
    timer.unref();
  };
}

async function serve(client, config) {
  const peer = `${client.remoteAddress}:${client.remotePort}`;
  client.setNoDelay(true);
  // 握手阶段限时空闲：只建连接不发数据的客户端不会长期占用描述符。
  client.setTimeout(HANDSHAKE_TIMEOUT_MS, () => {
    log(`拒绝 ${peer}: 握手超时（${HANDSHAKE_TIMEOUT_MS}ms）`);
    rejectSocket(client);
  });

  let tunnel;
  try {
    tunnel = await serverHandshake(client, config.token);
  } catch (err) {
    config.logHandshakeFailure(`${peer}: ${err.message}`);
    // AUTH 拒绝已由协议层发送失败应答并结束；其他失败直接取消 TLS。
    if (!client.writableEnded) client.destroy();
    return;
  }

  let target;
  try {
    target = await tunnel.readTarget();
  } catch (err) {
    config.logHandshakeFailure(`${peer}: 目标请求头无效（${err.message}）`);
    tunnel.destroy();
    return;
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
    writeTo(tunnel, Buffer.from([STATUS.OK]));
    client.setTimeout(0); // 隧道可以长期空闲
    log(`隧道 ${peer} → ${targetText}`);
    relay(tunnel, upstream);
  } catch (err) {
    if (controller.signal.aborted || tunnel.destroyed) return;
    const connectError = mapConnectError(err, targetText);
    log(`失败 ${peer} → ${targetText}: ${connectError.message}（应答 ${STATUS_LABEL[connectError.status]}）`);
    endSoon(tunnel, Buffer.from([connectError.status]));
    return;
  } finally {
    tunnel.off('close', onTunnelClose);
  }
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

  // 握手失败的日志聚合状态挂在 config 上，避免用模块级可变全局。
  config.logHandshakeFailure = createHandshakeFailureLogger();

  config.dnsLookup = createDnsLookup(config.dnsTtlMs);

  startService({
    host: config.host,
    port: config.port,
    maxConnections: config.maxConnections,
    serverFactory: (accept) => {
      const server = createTlsServer({ key: config.key, cert: config.cert, handshakeTimeout: HANDSHAKE_TIMEOUT_MS }, accept);
      server.on('tlsClientError', (err) => config.logHandshakeFailure(err.message));
      return server;
    },
    serve: (client) => serve(client, config),
    onListening: () => {
      log(`隧道服务器已监听 ${config.host}:${config.port}（连接上限 ${config.maxConnections || '不限'}）`);
      log('传输: TLS 1.3 / simple-tunnel/5；客户端认证成功后才连接目标');
      if (!isLoopbackHost(config.host)) {
        log('提示: 请保护服务器私钥与客户端凭据；本进程不提供明文代理或旧协议回退。');
      }
    },
  });
}

if (require.main === module) main();
