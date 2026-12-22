'use strict';

const net = require('node:net');

/** 把 16 字节 IPv6 地址格式化成文本（尽量使用 :: 压缩，同 RFC 5952）。 */
function ipv6ToString(buffer) {
  const groups = [];
  for (let i = 0; i < 16; i += 2) groups.push(buffer.readUInt16BE(i));

  let bestStart = -1;
  let bestLength = 0;
  let runStart = -1;
  let runLength = 0;
  for (let i = 0; i < groups.length; i++) {
    if (groups[i] === 0) {
      if (runLength === 0) runStart = i;
      runLength += 1;
      if (runLength > bestLength) {
        bestLength = runLength;
        bestStart = runStart;
      }
    } else {
      runLength = 0;
    }
  }

  if (bestLength < 2) return groups.map((group) => group.toString(16)).join(':');
  const left = groups.slice(0, bestStart).map((group) => group.toString(16)).join(':');
  const right = groups.slice(bestStart + bestLength).map((group) => group.toString(16)).join(':');
  return `${left}::${right}`;
}

/** 日志里的目标写法：IPv6 需要方括号，否则 host:port 会有歧义。 */
function formatTarget({ host, port }) {
  return net.isIPv6(host) ? `[${host}]:${port}` : `${host}:${port}`;
}

/**
 * 解析 authority：host、host:port、[v6]、[v6]:port。defaultPort 为 null 时要求显式端口。
 */
function parseAuthority(authority, defaultPort) {
  let host;
  let portText = '';

  if (authority.startsWith('[')) {
    const end = authority.indexOf(']');
    if (end === -1) return null;
    host = authority.slice(1, end);
    const rest = authority.slice(end + 1);
    if (rest !== '' && !rest.startsWith(':')) return null;
    portText = rest.slice(1);
  } else {
    const colon = authority.indexOf(':');
    host = colon === -1 ? authority : authority.slice(0, colon);
    portText = colon === -1 ? '' : authority.slice(colon + 1);
  }

  if (host === '' || /[\s@/?#\\]/.test(host)) return null;
  if (portText === '') {
    return defaultPort === null ? null : { host, port: defaultPort, text: authority };
  }
  if (!/^\d{1,5}$/.test(portText)) return null;
  const port = Number(portText);
  if (port < 1 || port > 65535) return null;
  return { host, port, text: authority };
}

function isLoopbackHost(host) {
  return host === '127.0.0.1' || host === '::1' || host === 'localhost';
}

module.exports = { ipv6ToString, formatTarget, parseAuthority, isLoopbackHost };
