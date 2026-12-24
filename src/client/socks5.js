'use strict';

const { ipv6ToString, formatTarget } = require('../shared/address.js');
const { log } = require('../shared/log.js');
const { writeTo, endSoon, relay } = require('../shared/relay.js');
const { STATUS } = require('../tunnel/protocol.js');
const { openTunnel, claimTunnel } = require('./open-tunnel.js');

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

class SocksError extends Error {
  constructor(status, message) {
    super(message);
    this.name = 'SocksError';
    this.status = status;
  }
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
  const result = await openTunnel(config, request, peer, 'SOCKS5', client);
  const tunnel = claimTunnel(result, client);
  if (!tunnel) {
    if (!client.destroyed) endSoon(client, encodeReply(result.error ?? REP.GENERAL_FAILURE));
    return;
  }

  writeTo(client, encodeReply(REP.OK));
  log(`隧道 [SOCKS5] ${peer} → ${target}`);
  relay(tunnel, client, config.stallTimeoutMs, result.trace?.relayFailed);
}

async function acceptSocks(client, reader, config, peer) {
  let request;
  try {
    request = await negotiate(client, reader);
  } catch (err) {
    // 握手超时由入口记录；已销毁的连接（包括应用复位）不是一条新的协议拒绝。
    if (client.destroyed) return;
    const status = err instanceof SocksError ? err.status : REP.GENERAL_FAILURE;
    config.metrics?.reject(client, 'SOCKS5', 'ERR_SOCKS_REQUEST');
    log(`拒绝 [SOCKS5] ${peer}: ${err.message}`);
    endSoon(client, encodeReply(status));
    return;
  }

  if (request === null) {
    config.metrics?.reject(client, 'SOCKS5', 'ERR_SOCKS_METHOD');
    log(`拒绝 [SOCKS5] ${peer}: 客户端不支持"无认证"方式`);
    return;
  }

  if (request.command !== CMD_CONNECT) {
    config.metrics?.reject(client, 'SOCKS5', 'ERR_SOCKS_COMMAND');
    log(`拒绝 [SOCKS5] ${peer}: 命令 0x${request.command.toString(16)} 不支持（仅支持 CONNECT）`);
    endSoon(client, encodeReply(REP.COMMAND_NOT_SUPPORTED));
    return;
  }

  await connectThroughTunnel(client, reader, request, config, peer);
}

module.exports = { SOCKS_VERSION, acceptSocks };
