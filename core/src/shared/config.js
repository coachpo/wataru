'use strict';

const fs = require('node:fs');
const { parsePort, parseNonNegativeInt, parseTimeout } = require('./cli.js');

// TCP keepalive 只能探测当前这一跳；跨转发器的存活检查在已认证的 TLS 中进行。
const KEEPALIVE_INITIAL_DELAY_MS = 30_000;

// 握手阶段（读首个字节、协议解析、SOCKS5 协商、隧道握手）的空闲上限，进入隧道后取消。
const HANDSHAKE_TIMEOUT_MS = 30_000;

const DEFAULT_CONNECT_TIMEOUT_MS = 15_000;
const DEFAULT_HEARTBEAT_TIMEOUT_MS = 90_000;
const DEFAULT_STALL_TIMEOUT_MS = 300_000;
const DEFAULT_MAX_CONNECTIONS = 1024;
const TOKEN_LENGTH = 32;

/** CLI 和 package.json 使用相同的 Node.js 版本范围。 */
function assertSupportedRuntime(version = process.versions.node) {
  const [major, minor, patch] = version.split('.').map(Number);
  const supported = (major === 24 && (minor > 22 || (minor === 22 && patch >= 1))) ||
    (major === 26 && (minor > 12 || (minor === 12 && patch >= 1)));
  if (!supported) throw new Error('需要 Node.js 24.22.1+（24 LTS）或 26.12.1+（26 LTS）');
}

/** 文件只去掉末尾一个换行，保留其余字节供凭据格式校验。 */
function loadSecret({ value, file, envValue, name }) {
  if (value !== undefined && value !== null) return String(value);
  if (file !== undefined && file !== null) {
    const text = fs.readFileSync(file, 'utf8');
    return text.replace(/\r?\n$/, '');
  }
  if (envValue !== undefined) return envValue;
  throw new Error(`必须设置${name}`);
}

function loadToken(args) {
  const text = loadSecret({
    file: args.tokenFile ?? process.env.TUNNEL_TOKEN_FILE,
    envValue: process.env.TUNNEL_TOKEN,
    name: '客户端凭据（--token-file / TUNNEL_TOKEN_FILE / TUNNEL_TOKEN）',
  });
  if (!/^[A-Za-z0-9_-]{43}$/.test(text)) {
    throw new Error('客户端凭据必须为 32 字节随机值的 base64url 编码（43 字符）');
  }
  const token = Buffer.from(text, 'base64url');
  if (token.length !== TOKEN_LENGTH || token.toString('base64url') !== text) {
    throw new Error('客户端凭据不是规范的 32 字节 base64url 编码');
  }
  return token;
}

function loadServerIdentity(args) {
  const certFile = args.certFile ?? process.env.TUNNEL_TLS_CERT_FILE;
  const keyFile = args.keyFile ?? process.env.TUNNEL_TLS_KEY_FILE;
  if (!certFile || !keyFile) throw new Error('TLS 服务器必须设置 --cert-file / --key-file（或 TUNNEL_TLS_CERT_FILE / TUNNEL_TLS_KEY_FILE）');
  return { cert: fs.readFileSync(certFile), key: fs.readFileSync(keyFile) };
}

function loadClientTrust(args, server) {
  const caFile = args.caFile ?? process.env.TUNNEL_TLS_CA_FILE;
  const identity = args.servername ?? process.env.TUNNEL_TLS_SERVER_NAME ?? server.host;
  if (!identity || /[\s\x00/@?#\\]/.test(identity)) {
    throw Object.assign(new Error('TLS 服务器身份名称不合法'), { field: 'serverName' });
  }
  // IP 使用 IP SAN 校验，不把 IP 字面量作为 SNI；DNS 身份显式用于 SNI 与 hostname 校验。
  return { ca: caFile ? fs.readFileSync(caFile) : undefined, servername: identity };
}

function loadCommonConfig(args, { defaultHost, defaultPort, portName }) {
  const host = args.host ?? process.env.TUNNEL_HOST ?? defaultHost;
  const port = parsePort(args.port ?? process.env.TUNNEL_PORT ?? defaultPort, portName);
  const connectTimeoutMs = parseTimeout(
    args.connectTimeoutMs ?? process.env.TUNNEL_CONNECT_TIMEOUT_MS ?? DEFAULT_CONNECT_TIMEOUT_MS,
    '连接超时(毫秒)',
  );
  const heartbeatTimeoutMs = parseTimeout(
    args.heartbeatTimeoutMs ?? process.env.TUNNEL_HEARTBEAT_TIMEOUT_MS ?? DEFAULT_HEARTBEAT_TIMEOUT_MS,
    '隧道存活超时(毫秒)',
  );
  const stallTimeoutMs = parseTimeout(
    args.stallTimeoutMs ?? process.env.TUNNEL_STALL_TIMEOUT_MS ?? DEFAULT_STALL_TIMEOUT_MS,
    '无进展超时(毫秒)',
  );
  const maxConnections = parseNonNegativeInt(
    args.maxConnections ?? process.env.TUNNEL_MAX_CONNECTIONS ?? DEFAULT_MAX_CONNECTIONS,
    '连接上限',
  );

  return { host, port, connectTimeoutMs, heartbeatTimeoutMs, stallTimeoutMs, maxConnections };
}

module.exports = {
  KEEPALIVE_INITIAL_DELAY_MS, HANDSHAKE_TIMEOUT_MS, DEFAULT_HEARTBEAT_TIMEOUT_MS, DEFAULT_STALL_TIMEOUT_MS,
  TOKEN_LENGTH, assertSupportedRuntime, loadCommonConfig, loadToken, loadServerIdentity, loadClientTrust,
};
