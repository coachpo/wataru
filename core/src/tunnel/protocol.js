'use strict';

const net = require('node:net');

const ALPN_PROTOCOL = 'simple-tunnel/6';
const AUTH_VERSION = 0x06;
const PACKET_ALPN = 'twinferry/7';
const BRIDGE_ALPN = 'twinferry/local-2';
const PACKET_AUTH_VERSION = 0x07;
const AUTH_OK = 0x00;
const AUTH_REJECTED = 0x01;
const STATUS = {
  OK: 0x00,
  GENERAL_FAILURE: 0x01,
  NOT_ALLOWED: 0x02,
  NETWORK_UNREACHABLE: 0x03,
  HOST_UNREACHABLE: 0x04,
  CONNECTION_REFUSED: 0x05,
  TTL_EXPIRED: 0x06,
  COMMAND_NOT_SUPPORTED: 0x07,
  ADDRESS_TYPE_NOT_SUPPORTED: 0x08,
};
const STATUS_LABEL = {
  [STATUS.OK]: '成功',
  [STATUS.GENERAL_FAILURE]: '常规失败',
  [STATUS.NOT_ALLOWED]: '规则不允许',
  [STATUS.NETWORK_UNREACHABLE]: '网络不可达',
  [STATUS.HOST_UNREACHABLE]: '主机不可达',
  [STATUS.CONNECTION_REFUSED]: '连接被拒绝',
  [STATUS.TTL_EXPIRED]: 'TTL 超时',
  [STATUS.COMMAND_NOT_SUPPORTED]: '命令不支持',
  [STATUS.ADDRESS_TYPE_NOT_SUPPORTED]: '地址类型不支持',
};
const CONNECT_ERROR_STATUS = {
  ECONNREFUSED: STATUS.CONNECTION_REFUSED,
  ENETUNREACH: STATUS.NETWORK_UNREACHABLE,
  ENETDOWN: STATUS.NETWORK_UNREACHABLE,
  EHOSTUNREACH: STATUS.HOST_UNREACHABLE,
  ENOTFOUND: STATUS.HOST_UNREACHABLE,
  EAI_AGAIN: STATUS.HOST_UNREACHABLE,
  EAI_FAIL: STATUS.HOST_UNREACHABLE,
  ETIMEDOUT: STATUS.TTL_EXPIRED,
};

class ConnectError extends Error {
  constructor(status, message) {
    super(message);
    this.name = 'ConnectError';
    this.status = status;
  }
}

function mapConnectError(err, target) {
  const code = err && err.code;
  const status = CONNECT_ERROR_STATUS[code] ?? STATUS.GENERAL_FAILURE;
  return new ConnectError(status, `${target} ${code || (err && err.message) || '连接失败'}`);
}

function parseIpv6Text(host) {
  const halves = host.split('::');
  if (halves.length > 2) throw new Error(`无法编码的 IPv6 地址: ${host}`);
  const parseHalf = (text) => text === '' ? [] : text.split(':').map((part) => {
    if (!/^[0-9a-fA-F]{1,4}$/.test(part)) throw new Error(`无法编码的 IPv6 地址: ${host}`);
    return Number.parseInt(part, 16);
  });
  const head = parseHalf(halves[0] ?? '');
  const tail = parseHalf(halves[1] ?? '');
  const missing = 8 - head.length - tail.length;
  if (halves.length === 1 ? missing !== 0 : missing < 1) throw new Error(`无法编码的 IPv6 地址: ${host}`);
  return [...head, ...Array.from({ length: missing }, () => 0), ...tail];
}

/** OPEN 的地址部分复用 SOCKS5 编码；TLS 身份与客户端认证独立于目标地址。 */
function encodeTarget(host, port) {
  const portBytes = Buffer.alloc(2);
  portBytes.writeUInt16BE(port);
  if (net.isIPv4(host)) {
    return Buffer.concat([Buffer.from([0x01]), Buffer.from(host.split('.').map(Number)), portBytes]);
  }
  if (net.isIPv6(host)) {
    const bytes = Buffer.alloc(16);
    parseIpv6Text(host).forEach((value, index) => bytes.writeUInt16BE(value, index * 2));
    return Buffer.concat([Buffer.from([0x04]), bytes, portBytes]);
  }
  const name = Buffer.from(host, 'utf8');
  if (name.length === 0 || name.length > 255) throw new Error(`无法编码的目标域名: ${host}`);
  return Buffer.concat([Buffer.from([0x03, name.length]), name, portBytes]);
}

module.exports = {
  ALPN_PROTOCOL, AUTH_VERSION, PACKET_ALPN, PACKET_AUTH_VERSION, BRIDGE_ALPN, AUTH_OK, AUTH_REJECTED,
  STATUS, STATUS_LABEL, ConnectError, mapConnectError, encodeTarget,
};
