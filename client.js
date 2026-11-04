#!/usr/bin/env node
'use strict';

/**
 * 隧道客户端（解密端）。
 *
 * 本机应用把 127.0.0.1:<本地端口> 当作 SOCKS5 代理使用；同一个端口也接 HTTP 代理
 * （CONNECT 与绝对地址请求），按首字节分流。每条 SOCKS5 / CONNECT 连接或普通 HTTP
 * 请求独立建立加密隧道，由服务器连目标。目标域名交给服务器解析（本机不解析，避免 DNS 泄漏），
 * 本机只解析服务器地址本身。
 *
 * 传输由 TLS 1.3 验证服务器身份并加密；独立客户端凭据在 TLS 内认证。
 * 应用 DATA/END 分帧保留半关闭与截断判断，不自动回退旧密码协议。
 */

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

// 选项 → 结果字段（解析和取值在 util.js 的 parseArgv）。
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
  '--max-connections': 'maxConnections',
  '--help': 'help',
};

const HELP = [
  '用法: node client.js --server <主机[:端口]> --token-file <凭据文件> [选项]',
  '',
  '在本机跑一个 SOCKS5 代理，把流量加密后送到远端 server.js；目标由服务器连接与解析。',
  '同一端口也接受 HTTP 代理请求（CONNECT 与绝对地址），两类客户端无需分别配置。',
  '',
  '  -s, --server <主机[:端口]>  远端服务器（端口默认 57723）',
  '      --token-file <路径>    32 字节随机凭据的 base64url 文件（43 字符）',
  '      --ca-file <路径>       私有 CA 文件；省略时使用 Node.js 默认 CA 信任',
  '      --server-name <DNS名>  预期 TLS 服务器身份；默认使用服务器主机名',
  '  -p, --port <端口>           本地代理监听端口（默认 57724）',
  '  -h, --host <地址>           本地 SOCKS5 监听地址（默认 127.0.0.1）',
  '      --connect-timeout <毫秒> 拨号、隧道握手与目标应答的共同期限（默认 15000）',
  '      --max-connections <数量> 并发连接上限（默认 1024，0 表示不限制）',
  '      --help                  显示本帮助',
  '',
  '也可用 TUNNEL_TOKEN_FILE / TUNNEL_TOKEN / TUNNEL_TLS_CA_FILE / TUNNEL_TLS_SERVER_NAME，',
  '以及 TUNNEL_SERVER / TUNNEL_PORT / TUNNEL_HOST / TUNNEL_CONNECT_TIMEOUT_MS / TUNNEL_MAX_CONNECTIONS。',
  '只支持 TLS 1.3 与 simple-tunnel/5；两端须同步升级，不接受旧 password 选项或自动降级。',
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

// ---------------------------------------------------------------------------
// SOCKS5（本地客户端侧）
// ---------------------------------------------------------------------------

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

/** 建立加密隧道并把请求目标交给服务器，成功后把本地 socket 与隧道接通。 */
async function connectThroughTunnel(client, reader, request, config, peer) {
  const target = formatTarget(request);
  const { tunnel, error } = await openTunnel(config, request, peer, 'SOCKS5', client);
  if (tunnel === undefined) {
    endSoon(client, encodeReply(error));
    return;
  }
  // openTunnel 的 Promise 完成到本轮接管之间，关闭或错误可能已经发生。
  if (client.destroyed || tunnelFailure(tunnel)) {
    tunnel.destroy();
    if (!client.destroyed) endSoon(client, encodeReply(REP.GENERAL_FAILURE));
    return;
  }

  writeTo(client, encodeReply(REP.OK));
  // 协商期间到达的业务数据不能被丢掉，转发进隧道后再进入 pipe。
  for (const chunk of reader.release()) writeTo(tunnel, chunk);
  client.setTimeout(0); // 隧道可以长期空闲
  log(`隧道 [SOCKS5] ${peer} → ${target}`);
  relay(tunnel, client);
}

async function serve(client, config, acceptHttp) {
  const peer = `${client.remoteAddress}:${client.remotePort}`;
  client.setNoDelay(true);
  // 握手阶段限时空闲，避免只建立连接不发数据的客户端长期占用描述符。
  client.setTimeout(HANDSHAKE_TIMEOUT_MS, () => {
    log(`拒绝 ${peer}: 握手超时（${HANDSHAKE_TIMEOUT_MS}ms）`);
    client.destroy();
  });
  const reader = new SocketReader(client);

  // 同端口分流：SOCKS5 首字节固定是 0x05，HTTP 请求行必然以字母开头，两者不会混淆。
  // 嗅探到的字节放回缓冲，两种协议接下来都按原样解析。
  let first;
  try {
    first = await reader.read(1);
  } catch (err) {
    // 握手超时那条路径自己已经记过日志，这里只在连接还活着时补记，避免重复。
    if (!client.destroyed) log(`拒绝 ${peer}: ${err.message}`);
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

// ---------------------------------------------------------------------------
// 启动
// ---------------------------------------------------------------------------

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
    onListening: () => {
      log(
        `本地代理（SOCKS5/HTTP）已监听 ${config.host}:${config.port} → 加密隧道 ${config.server.text}（连接上限 ${
          config.maxConnections || '不限'
        }）`,
      );
      log('传输: TLS 1.3 / simple-tunnel/5；验证服务器证书，使用独立客户端凭据');
      if (!isLoopbackHost(config.host)) {
        log('注意: 本地 SOCKS5 正在监听非回环地址，且未启用认证，请确认可信网络。');
      }
    },
  });
}

if (require.main === module) main();
