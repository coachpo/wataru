'use strict';

const fs = require('node:fs');
const { loadSecret } = require('./util.js');
const { TOKEN_LENGTH } = require('./protocol.js');

/** CLI 和 package.json 使用相同的 Node.js 版本范围。 */
function assertSupportedRuntime(version = process.versions.node) {
  const [major, minor, patch] = version.split('.').map(Number);
  const supported = (major === 24 && (minor > 22 || (minor === 22 && patch >= 1))) ||
    (major === 26 && (minor > 12 || (minor === 12 && patch >= 1)));
  if (!supported) throw new Error('需要 Node.js 24.22.1+（24 LTS）或 26.12.1+（26 LTS）');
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
  if (!identity || /[\s\x00/@?#\\]/.test(identity)) throw new Error('TLS 服务器身份名称不合法');
  // IP 使用 IP SAN 校验，不把 IP 字面量作为 SNI；DNS 身份显式用于 SNI 与 hostname 校验。
  return { ca: caFile ? fs.readFileSync(caFile) : undefined, servername: identity };
}

module.exports = { assertSupportedRuntime, loadToken, loadServerIdentity, loadClientTrust };
