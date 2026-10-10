#!/usr/bin/env node
'use strict';

/**
 * 隧道客户端（解密端）。
 *
 * 本机应用把 127.0.0.1:<本地端口> 当作 SOCKS5 代理使用；同一个端口也接 HTTP 代理
 * （CONNECT 与绝对地址请求），按首字节分流。每条代理连接对应一条到 server.js 的加密
 * 隧道连接，由服务器连目标。目标域名交给服务器解析（本机不解析，避免 DNS 泄漏），
 * 本机只解析服务器地址本身。
 *
 * 每条连接都做一次临时 X25519 密钥交换：同一条隧道内的记录用同一条密钥，
 * 不同连接之间不复用密钥，因此单条连接的泄露不影响其它连接。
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
  dial,
  parseAuthority,
  parseArgv,
  loadCommonConfig,
  isLoopbackHost,
  startService,
} = require('./util.js');
const {
  STATUS,
  STATUS_LABEL,
  derivePsk,
  pskFingerprint,
  encodeTarget,
  clientHandshake,
  mapConnectError,
} = require('./tunnel.js');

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

// HTTP 代理（与 SOCKS5 共用同一端口，按首字节分流）
const HTTP_HEAD_MAX_BYTES = 16 * 1024;
const HTTP_PORT = 80;
const HTTP_CONNECT_PORT = 443;

const DEFAULT_HOST = '127.0.0.1';
const DEFAULT_PORT = 57724;
const DEFAULT_SERVER_PORT = 57723;

// 选项 → 结果字段（解析和取值在 util.js 的 parseArgv）。
const FLAGS = {
  '-s': 'server',
  '--server': 'server',
  '--password': 'password',
  '--password-file': 'passwordFile',
  '-p': 'port',
  '--port': 'port',
  '-h': 'host',
  '--host': 'host',
  '--connect-timeout': 'connectTimeoutMs',
  '--max-connections': 'maxConnections',
  '--help': 'help',
};

const HELP = [
  '用法: node client.js --server <主机[:端口]> --password <口令> [选项]',
  '',
  '在本机跑一个 SOCKS5 代理，把流量加密后送到远端 server.js；目标由服务器连接与解析。',
  '同一端口也接受 HTTP 代理请求（CONNECT 与绝对地址），两类客户端无需分别配置。',
  '',
  '  -s, --server <主机[:端口]>  远端服务器（端口默认 57723）',
  '      --password <口令>       与服务器一致的预共享口令（必填）',
  '      --password-file <路径>  从文件读取口令（末尾换行不计入）',
  '  -p, --port <端口>           本地代理监听端口（默认 57724）',
  '  -h, --host <地址>           本地 SOCKS5 监听地址（默认 127.0.0.1）',
  '      --connect-timeout <毫秒> 连接服务器 / 等待隧道应答的超时（默认 15000）',
  '      --max-connections <数量> 并发连接上限（默认 1024，0 表示不限制）',
  '      --help                  显示本帮助',
  '',
  '也可用环境变量 TUNNEL_SERVER / TUNNEL_PASSWORD / TUNNEL_PORT / TUNNEL_HOST /',
  'TUNNEL_CONNECT_TIMEOUT_MS / TUNNEL_MAX_CONNECTIONS 配置。',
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

  const serverText = args.server ?? process.env.TUNNEL_SERVER;
  if (serverText === undefined || serverText === '') {
    throw new Error('缺少服务器地址：--server <主机[:端口]>');
  }
  const server = parseAuthority(serverText, DEFAULT_SERVER_PORT);
  if (server === null) throw new Error(`服务器地址不合法: ${serverText}`);

  const common = loadCommonConfig(args, { defaultHost: DEFAULT_HOST, defaultPort: DEFAULT_PORT, portName: '本地代理端口' });
  return { ...common, server };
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

/**
 * 建立加密隧道并把目标交给服务器，成功后返回 { tunnel }；失败返回 { error: <状态码> }，
 * 由调用方按各自协议回复（SOCKS5 应答 / HTTP 状态行）。tag 只用于日志里区分协议。
 */
async function openTunnel(config, target, peer, tag) {
  const targetText = formatTarget(target);

  let raw;
  try {
    raw = await dial({
      host: config.server.host,
      port: config.server.port,
      timeoutMs: config.connectTimeoutMs,
    });
  } catch (err) {
    const connectError = mapConnectError(err, `${config.server.host}:${config.server.port}`);
    log(`失败 [${tag}] ${peer}: 无法连接服务器 ${connectError.message}`);
    return { error: connectError.status };
  }

  let tunnel = null;
  try {
    tunnel = await clientHandshake(raw, config.psk);
    writeTo(tunnel, encodeTarget(target.host, target.port));
    const [status] = await tunnel.readExactly(1);
    if (status !== REP.OK) {
      log(`失败 [${tag}] ${peer} → ${targetText}: 服务器返回 ${STATUS_LABEL[status] ?? `0x${status.toString(16)}`}`);
      tunnel.destroy();
      return { error: status };
    }
  } catch (err) {
    log(`失败 [${tag}] ${peer} → ${targetText}: ${err.message}`);
    if (tunnel !== null) tunnel.destroy();
    else raw.destroy();
    return { error: REP.GENERAL_FAILURE };
  }

  return { tunnel };
}

/** 建立加密隧道并把请求目标交给服务器，成功后把本地 socket 与隧道接通。 */
async function connectThroughTunnel(client, reader, request, config, peer) {
  const target = formatTarget(request);
  const { tunnel, error } = await openTunnel(config, request, peer, 'SOCKS5');
  if (tunnel === undefined) {
    endSoon(client, encodeReply(error));
    return;
  }

  writeTo(client, encodeReply(REP.OK));
  // 协商期间到达的业务数据不能被丢掉，转发进隧道后再进入 pipe。
  for (const chunk of reader.release()) writeTo(tunnel, chunk);
  client.setTimeout(0); // 隧道可以长期空闲
  log(`隧道 [SOCKS5] ${peer} → ${target}`);
  relay(tunnel, client);
}

async function serve(client, config) {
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
    await serveHttp(client, reader, config, peer);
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
// HTTP 代理（与 SOCKS5 共用同一端口，按首字节分流）
// ---------------------------------------------------------------------------
//
// 为什么需要：Node 生态里有不少 HTTP 客户端不区分代理协议，拿到
// HTTPS_PROXY=socks5h://… 也会照发 "CONNECT host:443 HTTP/1.1"（https-proxy-agent、
// 各种 SDK 自带的代理实现）。让同一个端口同时接住 SOCKS5 和 HTTP，
// 这些客户端不必额外配置，也不需要多开一个监听端口。

/** 读取 HTTP 请求头（读到空行为止）；返回请求行解析结果与原始头部字节。 */
async function readHttpHead(reader) {
  const head = await reader.waitFor(() => {
    const buffered = reader.buffered();
    const crlfEnd = buffered.indexOf('\r\n\r\n');
    if (crlfEnd !== -1) return reader.take(crlfEnd + 4);
    const lfEnd = buffered.indexOf('\n\n');
    if (lfEnd !== -1) return reader.take(lfEnd + 2);
    if (buffered.length > HTTP_HEAD_MAX_BYTES) {
      throw new Error(`HTTP 请求头超过 ${HTTP_HEAD_MAX_BYTES} 字节`);
    }
    return null;
  });

  const lineEnd = head.indexOf('\n');
  const requestLine = (lineEnd === -1 ? head : head.subarray(0, lineEnd)).toString('latin1').trim();
  const match = /^([A-Za-z]+)[ \t]+(\S+)[ \t]+HTTP\/\d(?:\.\d)?$/.exec(requestLine);
  if (match === null) throw new Error(`请求行不合法: ${requestLine.slice(0, 80)}`);
  return { method: match[1].toUpperCase(), target: match[2], head };
}

/** 把 CONNECT 的 authority 或普通请求的绝对地址解析成隧道目标。 */
function parseHttpTarget(request) {
  if (request.method === 'CONNECT') {
    const authority = parseAuthority(request.target, HTTP_CONNECT_PORT);
    if (authority === null) throw new Error(`CONNECT 目标不合法: ${request.target.slice(0, 80)}`);
    return authority;
  }

  let url;
  try {
    url = new URL(request.target);
  } catch {
    // 相对地址说明这不是代理请求（例如直接访问本端口），没有可转发的目标。
    throw new Error(`仅代理请求支持，目标不是绝对地址: ${request.target.slice(0, 80)}`);
  }
  if (url.protocol !== 'http:') throw new Error(`不支持的协议 ${url.protocol}`);
  const port = url.port === '' ? HTTP_PORT : Number(url.port);
  return { host: url.hostname, port, text: formatTarget({ host: url.hostname, port }) };
}

/** 隧道侧失败时回一个 HTTP 错误响应；连接不上目标按 502，超时按 504。 */
function encodeHttpError(status) {
  const reason = status === STATUS.TTL_EXPIRED ? '504 Gateway Timeout' : '502 Bad Gateway';
  return Buffer.from(`HTTP/1.1 ${reason}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n`);
}

/** HTTP 代理会话：CONNECT 建隧道后透传，绝对地址请求整条转发。 */
async function serveHttp(client, reader, config, peer) {
  let request;
  try {
    request = await readHttpHead(reader);
  } catch (err) {
    log(`拒绝 [HTTP] ${peer}: ${err.message}`);
    endSoon(client, Buffer.from('HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n'));
    return;
  }

  let target;
  try {
    target = parseHttpTarget(request);
  } catch (err) {
    log(`拒绝 [HTTP] ${peer}: ${err.message}`);
    endSoon(client, Buffer.from('HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n'));
    return;
  }

  const targetText = formatTarget(target);
  const { tunnel, error } = await openTunnel(config, target, peer, 'HTTP');
  if (tunnel === undefined) {
    endSoon(client, encodeHttpError(error));
    return;
  }

  if (request.method === 'CONNECT') {
    writeTo(client, Buffer.from('HTTP/1.1 200 Connection Established\r\n\r\n'));
  } else {
    // 请求头已经读出来了，原样送进隧道：绝对地址形式源服务器必须接受（RFC 9112 §3.2.2），
    // 所以不必重写请求行，正文与后续请求都由 pipe 继续转发。
    writeTo(tunnel, request.head);
  }
  for (const chunk of reader.release()) writeTo(tunnel, chunk);
  client.setTimeout(0); // 隧道可以长期空闲
  log(`隧道 [HTTP] ${peer} → ${targetText}`);
  relay(tunnel, client);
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

  config.psk = derivePsk(config.password);
  const fingerprint = pskFingerprint(config.psk);

  startService({
    host: config.host,
    port: config.port,
    maxConnections: config.maxConnections,
    serve: (client) => serve(client, config),
    onListening: () => {
      log(
        `本地代理（SOCKS5/HTTP）已监听 ${config.host}:${config.port} → 加密隧道 ${config.server.text}（连接上限 ${
          config.maxConnections || '不限'
        }）`,
      );
      log(`口令指纹 ${fingerprint}（应与服务器一致）`);
      if (!isLoopbackHost(config.host)) {
        log('注意: 本地 SOCKS5 正在监听非回环地址，且未启用认证，请确认可信网络。');
      }
    },
  });
}

if (require.main === module) main();
