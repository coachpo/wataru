#!/usr/bin/env node
'use strict';

const {
  HANDSHAKE_TIMEOUT_MS,
  log,
  fail,
  installProcessGuards,
  writeTo,
  endSoon,
  relay,
  SocketReader,
  ipv6ToString,
  formatTarget,
  parseAuthority,
  parseArgv,
  loadCommonConfig,
  isLoopbackHost,
  startService,
} = require('./util.js');
const {
  STATUS,
} = require('./tunnel.js');
const { assertSupportedRuntime, loadToken, loadClientTrust } = require('./config.js');
const { openTunnel, tunnelFailure } = require('./client-tunnel.js');
const { createHttpProxy } = require('./http-proxy.js');

// SOCKS5（RFC 1928）
const SOCKS_VERSION = 0x05;
const METHOD_NO_AUTH = 0x00;
const METHOD_NOT_ACCEPTABLE = 0xff;
const CMD_CONNECT = 0x01;
const ATYP_IPV4 = 0x01;
const ATYP_DOMAIN = 0x03;
const ATYP_IPV6 = 0x04;
// 应答码取值与隧道状态码一致；本地应答直接用 STATUS，不另立一套常量。
const REP = STATUS;

const DEFAULT_HOST = '127.0.0.1';
const DEFAULT_PORT = 57724;
const DEFAULT_SERVER_PORT = 57723;

const FLAGS = {
  '-s': 'server',
  '--server': 'server',
  '--token-file': 'tokenFile',
  '--ca-file': 'caFile',
  '--server-name': 'servername',
  '-p': 'port',
  '--port': 'port',
  '-h': 'host',
  '--host': 'host',
  '--connect-timeout': 'connectTimeoutMs',
  '--heartbeat-timeout': 'heartbeatTimeoutMs',
  '--stall-timeout': 'stallTimeoutMs',
  '--max-connections': 'maxConnections',
  '--help': 'help',
};

const HELP = [
  '用法: node client.js --server <主机[:端口]> --token-file <凭据文件> [选项]',
  '',
  '在同一端口提供 SOCKS5、普通 HTTP 和 CONNECT 代理，目标由出口服务器解析并连接。',
  '',
  '  -s, --server <主机[:端口]>  实际拨号地址，转发时填写入口本地转发端口（默认 57723）',
  '      --token-file <路径>    32 字节随机凭据的 base64url 文件（43 字符）',
  '      --ca-file <路径>       私有 CA 文件；省略时使用 Node.js 默认 CA 信任',
  '      --server-name <DNS名或IP> 预期 TLS 身份，独立于本地转发端口的地址',
  '  -p, --port <端口>           本地代理监听端口（默认 57724）',
  '  -h, --host <地址>           本地 SOCKS5/HTTP 监听地址（默认 127.0.0.1）',
  '      --connect-timeout <毫秒> 拨号、隧道握手与目标应答的共同期限（默认 15000）',
  '      --heartbeat-timeout <毫秒> 隧道存活超时（默认 90000）',
  '      --stall-timeout <毫秒> 背压、半关闭及普通 HTTP 无进展超时（默认 300000）',
  '      --max-connections <数量> 并发连接上限（默认 1024，0 表示不限制）',
  '      --help                  显示本帮助',
  '',
  '也可用 TUNNEL_TOKEN_FILE / TUNNEL_TOKEN / TUNNEL_TLS_CA_FILE / TUNNEL_TLS_SERVER_NAME，',
  '以及 TUNNEL_SERVER / TUNNEL_PORT / TUNNEL_HOST / TUNNEL_CONNECT_TIMEOUT_MS / TUNNEL_MAX_CONNECTIONS。',
  '存活与无进展期限可用 TUNNEL_HEARTBEAT_TIMEOUT_MS / TUNNEL_STALL_TIMEOUT_MS。',
  '仅接受 TLS 1.3 与 simple-tunnel/6，必须验证服务器身份并提供独立凭据。',
  '',
].join('\n');

class SocksError extends Error {
  constructor(status, message) {
    super(message);
    this.name = 'SocksError';
    this.status = status;
  }
}

function loadConfig(argv) {
  const args = parseArgv(argv, FLAGS);

  if (args.help) {
    process.stdout.write(HELP);
    process.exit(0);
  }
  assertSupportedRuntime();

  const serverText = args.server ?? process.env.TUNNEL_SERVER;
  if (serverText === undefined || serverText === '') {
    throw new Error('缺少服务器地址：--server <主机[:端口]>');
  }
  const server = parseAuthority(serverText, DEFAULT_SERVER_PORT);
  if (server === null) throw new Error(`服务器地址不合法: ${serverText}`);

  const common = loadCommonConfig(args, { defaultHost: DEFAULT_HOST, defaultPort: DEFAULT_PORT, portName: '本地代理端口' });
  return { ...common, server, token: loadToken(args), ...loadClientTrust(args, server) };
}

/** 组装 SOCKS5 应答报文；本代理不做绑定，BND.ADDR/BND.PORT 一律回 0.0.0.0:0。 */
function encodeReply(rep) {
  return Buffer.from([SOCKS_VERSION, rep, 0x00, ATYP_IPV4, 0, 0, 0, 0, 0, 0]);
}

/**
 * 完成方式协商与请求解析。
 * 返回 null 表示已经回复"无可接受认证方式"并需要直接关闭连接。
 */
async function negotiate(client, reader) {
  const greeting = await reader.read(2);
  if (greeting[0] !== SOCKS_VERSION) {
    throw new SocksError(REP.GENERAL_FAILURE, `不支持的 SOCKS 版本 0x${greeting[0].toString(16)}`);
  }
  const methodCount = greeting[1];
  if (methodCount === 0) throw new SocksError(REP.GENERAL_FAILURE, '客户端未提供任何认证方式');

  const methods = await reader.read(methodCount);
  if (!methods.includes(METHOD_NO_AUTH)) {
    endSoon(client, Buffer.from([SOCKS_VERSION, METHOD_NOT_ACCEPTABLE]));
    return null;
  }
  writeTo(client, Buffer.from([SOCKS_VERSION, METHOD_NO_AUTH]));

  const head = await reader.read(4);
  if (head[0] !== SOCKS_VERSION) {
    throw new SocksError(REP.GENERAL_FAILURE, `请求中的 SOCKS 版本不正确: 0x${head[0].toString(16)}`);
  }
  const command = head[1];
  const addressType = head[3];

  let host;
  if (addressType === ATYP_IPV4) {
    host = Array.from(await reader.read(4)).join('.');
  } else if (addressType === ATYP_IPV6) {
    host = ipv6ToString(await reader.read(16));
  } else if (addressType === ATYP_DOMAIN) {
    const [nameLength] = await reader.read(1);
    if (nameLength === 0) throw new SocksError(REP.HOST_UNREACHABLE, '请求中的域名为空');
    const nameBytes = await reader.read(nameLength);
    host = nameBytes.toString('utf8');
  } else {
    throw new SocksError(REP.ADDRESS_TYPE_NOT_SUPPORTED, `不支持的地址类型 0x${addressType.toString(16)}`);
  }

  const portBytes = await reader.read(2);
  const port = portBytes.readUInt16BE(0);
  return { command, host, port };
}

async function connectThroughTunnel(client, reader, request, config, peer) {
  // 等待跨网握手时让 TCP 背压接管；把同批早到正文交还给 pipe，避免在 JS 里排队。
  client.setTimeout(0);
  client.pause();
  const initial = reader.release();
  for (let i = initial.length - 1; i >= 0; i--) client.unshift(initial[i]);
  const target = formatTarget(request);
  const { tunnel, error } = await openTunnel(config, request, peer, 'SOCKS5', client);
  if (tunnel === undefined) {
    endSoon(client, encodeReply(error));
    return;
  }
  // openTunnel 解析 Promise 后，到接管前仍可能有关闭或错误。
  if (client.destroyed || tunnelFailure(tunnel)) {
    tunnel.destroy();
    if (!client.destroyed) endSoon(client, encodeReply(REP.GENERAL_FAILURE));
    return;
  }

  writeTo(client, encodeReply(REP.OK));
  log(`隧道 [SOCKS5] ${peer} → ${target}`);
  relay(tunnel, client, config.stallTimeoutMs);
}

async function serve(client, config, acceptHttp) {
  const peer = `${client.remoteAddress}:${client.remotePort}`;
  client.setNoDelay(true);
  client.setTimeout(HANDSHAKE_TIMEOUT_MS, () => {
    log(`拒绝 ${peer}: 握手超时（${HANDSHAKE_TIMEOUT_MS}ms）`);
    client.destroy();
  });
  const reader = new SocketReader(client);

  // 两个解析器都需要看到用于分流的首字节。
  let first;
  try {
    first = await reader.read(1);
  } catch {
    // 空连接探测在首字节前发送 FIN，allowHalfOpen 下需主动释放这一侧。
    reader.release();
    client.destroy();
    return;
  }
  if (first[0] !== SOCKS_VERSION) {
    reader.unshift(first);
    acceptHttp(client, reader);
    return;
  }
  reader.unshift(first);

  let request;
  try {
    request = await negotiate(client, reader);
  } catch (err) {
    const status = err instanceof SocksError ? err.status : REP.GENERAL_FAILURE;
    log(`拒绝 [SOCKS5] ${peer}: ${err.message}`);
    endSoon(client, encodeReply(status));
    return;
  }

  if (request === null) {
    log(`拒绝 [SOCKS5] ${peer}: 客户端不支持"无认证"方式`);
    return;
  }

  if (request.command !== CMD_CONNECT) {
    log(`拒绝 [SOCKS5] ${peer}: 命令 0x${request.command.toString(16)} 不支持（仅支持 CONNECT）`);
    endSoon(client, encodeReply(REP.COMMAND_NOT_SUPPORTED));
    return;
  }

  await connectThroughTunnel(client, reader, request, config, peer);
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

  const acceptHttp = createHttpProxy(config);

  startService({
    host: config.host,
    port: config.port,
    maxConnections: config.maxConnections,
    serve: (client) => serve(client, config, acceptHttp),
    onListening: (port) => {
      log(
        `本地代理（SOCKS5/HTTP）已监听 ${config.host}:${port} → 加密隧道 ${config.server.text}（连接上限 ${
          config.maxConnections || '不限'
        }）`,
      );
      log(`传输: TLS 1.3 / simple-tunnel/6；建链 ${config.connectTimeoutMs}ms，存活 ${config.heartbeatTimeoutMs}ms，无进展 ${config.stallTimeoutMs}ms`);
      if (!isLoopbackHost(config.host)) {
        log('注意: 本地 SOCKS5/HTTP 代理监听非回环地址，且未启用认证，请确认可信网络。');
      }
    },
  });
}

if (require.main === module) main();
