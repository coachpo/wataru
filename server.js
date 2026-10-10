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

const net = require('node:net');
const {
  KEEPALIVE_INITIAL_DELAY_MS,
  HANDSHAKE_TIMEOUT_MS,
  DROP_LOG_INTERVAL_MS,
  log,
  fail,
  installProcessGuards,
  loadSecret,
  writeTo,
  endSoon,
  relay,
  rejectSocket,
  attachDropLog,
  formatTarget,
  dial,
  createDnsLookup,
} = require('./util.js');
const { derivePsk, pskFingerprint, mapConnectError, serverHandshake, STATUS, STATUS_LABEL } = require('./tunnel.js');

const DEFAULT_PORT = 57723;
const DEFAULT_HOST = '0.0.0.0';
const DEFAULT_CONNECT_TIMEOUT_MS = 15_000;
const DEFAULT_MAX_CONNECTIONS = 1024;
const DEFAULT_DNS_TTL_SECONDS = 60;

const HELP = [
  '用法: node server.js [选项]',
  '',
  '加密隧道中转端：解密客户端流量 → 连接目标 → 加密回传。不提供本地 SOCKS5/HTTP 代理。',
  '',
  '  -p, --port <端口>             监听端口（默认 57723）',
  '  -h, --host <地址>             监听地址（默认 0.0.0.0）',
  '      --password <口令>         预共享口令（必填）',
  '      --password-file <路径>    从文件读取口令（末尾换行不计入）',
  '      --connect-timeout <毫秒>  连接上游目标的超时（默认 15000）',
  '      --max-connections <数量>  并发连接上限（默认 1024，0 表示不限制）',
  '      --dns-ttl <秒>            DNS 缓存有效期（默认 60，0 表示不缓存）',
  '      --help                    显示本帮助',
  '',
  '也可用环境变量 TUNNEL_PORT / TUNNEL_HOST / TUNNEL_PASSWORD /',
  'TUNNEL_CONNECT_TIMEOUT_MS / TUNNEL_MAX_CONNECTIONS / TUNNEL_DNS_TTL 配置。',
  '',
].join('\n');

function parseArgv(argv) {
  const out = {};
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    const [flag, inlineValue] = arg.includes('=')
      ? [arg.slice(0, arg.indexOf('=')), arg.slice(arg.indexOf('=') + 1)]
      : [arg, null];
    const takeValue = () => {
      if (inlineValue !== null) return inlineValue;
      i += 1;
      if (i >= argv.length) throw new Error(`参数 ${flag} 缺少取值`);
      return argv[i];
    };
    switch (flag) {
      case '-p':
      case '--port':
        out.port = takeValue();
        break;
      case '-h':
      case '--host':
        out.host = takeValue();
        break;
      case '--password':
        out.password = takeValue();
        break;
      case '--password-file':
        out.passwordFile = takeValue();
        break;
      case '--connect-timeout':
        out.connectTimeoutMs = takeValue();
        break;
      case '--max-connections':
        out.maxConnections = takeValue();
        break;
      case '--dns-ttl':
        out.dnsTtl = takeValue();
        break;
      case '--help':
        out.help = true;
        break;
      default:
        throw new Error(`未知参数 ${arg}`);
    }
  }
  return out;
}

function parsePort(value, name) {
  const port = Number.parseInt(value, 10);
  if (!Number.isInteger(port) || port < 0 || port > 65535) throw new Error(`${name}不合法: ${value}`);
  return port;
}

function parseNonNegativeInt(value, name) {
  const number = Number.parseInt(value, 10);
  if (!Number.isInteger(number) || number < 0) throw new Error(`${name}不合法: ${value}`);
  return number;
}

function loadConfig(argv) {
  const args = parseArgv(argv);

  if (args.help) {
    process.stdout.write(HELP);
    process.exit(0);
  }

  const port = parsePort(args.port ?? process.env.TUNNEL_PORT ?? DEFAULT_PORT, '端口');
  const host = args.host ?? process.env.TUNNEL_HOST ?? DEFAULT_HOST;

  const connectTimeoutMs = Number.parseInt(
    args.connectTimeoutMs ?? process.env.TUNNEL_CONNECT_TIMEOUT_MS ?? DEFAULT_CONNECT_TIMEOUT_MS,
    10,
  );
  if (!Number.isFinite(connectTimeoutMs) || connectTimeoutMs <= 0) {
    throw new Error(`连接超时不是合法毫秒数: ${connectTimeoutMs}`);
  }

  const maxConnections = parseNonNegativeInt(
    args.maxConnections ?? process.env.TUNNEL_MAX_CONNECTIONS ?? DEFAULT_MAX_CONNECTIONS,
    '连接上限',
  );
  const dnsTtlSeconds = parseNonNegativeInt(
    args.dnsTtl ?? process.env.TUNNEL_DNS_TTL ?? DEFAULT_DNS_TTL_SECONDS,
    'DNS 缓存有效期',
  );

  const password = loadSecret({
    value: args.password,
    file: args.passwordFile,
    envValue: process.env.TUNNEL_PASSWORD,
    name: '口令',
  });
  if (password === '') throw new Error('口令不能为空');

  return { host, port, password, connectTimeoutMs, maxConnections, dnsTtlMs: dnsTtlSeconds * 1000 };
}

function isLoopbackHost(host) {
  return host === '127.0.0.1' || host === '::1' || host === 'localhost';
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
    tunnel = await serverHandshake(client, config.psk);
  } catch (err) {
    config.logHandshakeFailure(`${peer}: ${err.message}`);
    // 不是本协议的客户端（扫描器、旧版 SOCKS5 客户端、口令不符）：明确用 RST 拒绝。
    rejectSocket(client);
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
  let upstream;
  try {
    upstream = await dial({
      host: target.host,
      port: target.port,
      timeoutMs: config.connectTimeoutMs,
      lookup: config.dnsLookup,
    });
  } catch (err) {
    const connectError = mapConnectError(err, targetText);
    log(`失败 ${peer} → ${targetText}: ${connectError.message}（应答 ${STATUS_LABEL[connectError.status]}）`);
    endSoon(tunnel, Buffer.from([connectError.status]));
    return;
  }

  writeTo(tunnel, Buffer.from([STATUS.OK]));
  client.setTimeout(0); // 隧道可以长期空闲
  log(`隧道 ${peer} → ${targetText}`);
  relay(tunnel, upstream);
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

  config.psk = derivePsk(config.password);
  const fingerprint = pskFingerprint(config.psk);
  if (config.password.length < 8) {
    log(`警告: 口令长度 ${config.password.length}，建议至少 8 位；两端口令一致是唯一的访问控制。`);
  }

  config.dnsLookup = createDnsLookup(config.dnsTtlMs);

  const connections = new Set();
  const server = net.createServer(
    { keepAlive: true, keepAliveInitialDelay: KEEPALIVE_INITIAL_DELAY_MS, allowHalfOpen: true },
    (client) => {
      // 常驻 error 监听：客户端可在任何时刻断开（取消、RST），socket 错误不能没人接管。
      client.on('error', () => {});
      connections.add(client);
      client.on('close', () => connections.delete(client));
      serve(client, config).catch((err) => {
        log(`会话异常 ${client.remoteAddress}: ${err.message}`);
        client.destroy();
      });
    },
  );

  // 注意：net.js 的判定是 `maxConnections != null && _connections >= maxConnections`，
  // 所以赋 0 不是“不限制”而是“全部拒绝”。0 留作不限制，保持默认的 undefined。
  if (config.maxConnections > 0) server.maxConnections = config.maxConnections;
  attachDropLog(server);

  let listening = false; // 已成功监听；用于区分启动期与运行期错误

  server.on('listening', () => {
    listening = true;
    log(`隧道服务器已监听 ${config.host}:${config.port}（连接上限 ${config.maxConnections || '不限'}）`);
    log(`口令指纹 ${fingerprint}（客户端应打印同样的指纹）`);
    if (!isLoopbackHost(config.host)) {
      log('提示: 口令即访问控制，请确认它足够强；本进程不做任何本地代理服务。');
    }
  });

  // 只有启动阶段失败才致命（端口被占、参数非法等没有自愈可能）；运行期的监听错误记一行继续服务，
  // 不能因为一次 accept 失败就退整进程。
  // 注：fd 用尽（EMFILE/ENFILE）不会走到这里——libuv 自己会暂停 accept 并在 fd 释放后恢复。
  server.on('error', (err) => {
    if (!listening) {
      if (err.code === 'EADDRINUSE') fail(`端口 ${config.port} 已被占用`);
      else fail(err.message);
      return;
    }
    log(`监听错误 ${err.code || err.message}（已忽略，继续服务）`);
  });

  server.listen(config.port, config.host);

  const shutdown = (signal) => {
    log(`收到 ${signal}，正在关闭…`);
    server.close();
    for (const client of connections) client.destroy();
    process.exit(0);
  };
  process.on('SIGINT', () => shutdown('SIGINT'));
  process.on('SIGTERM', () => shutdown('SIGTERM'));
}

if (require.main === module) main();
