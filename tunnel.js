'use strict';

const { timingSafeEqual } = require('node:crypto');
const { SocketReader } = require('./util.js');
const protocol = require('./protocol.js');
const { FramedSocket, assertTlsChannel } = require('./framed-socket.js');
const { AUTH_VERSION, TOKEN_LENGTH, AUTH_OK, AUTH_REJECTED } = protocol;

const guarded = new WeakSet();
function guardRaw(raw) {
  if (!guarded.has(raw)) {
    raw.on('error', () => {});
    guarded.add(raw);
  }
}
function assertToken(token) {
  if (!Buffer.isBuffer(token) || token.length !== TOKEN_LENGTH) throw new TypeError('客户端凭据必须为 32 字节');
}
function takeLeftover(reader) {
  const remaining = reader.release();
  return remaining.length === 1 ? remaining[0] : Buffer.concat(remaining);
}
function framed(raw, reader) {
  const stream = new FramedSocket(raw, takeLeftover(reader));
  if (stream.destroyed) throw stream.failure;
  return stream;
}

/** 只在 TLS 1.3 通道中验证凭据；成功前不交付 OPEN，也不连接目标。 */
async function serverHandshake(raw, token) {
  guardRaw(raw);
  assertTlsChannel(raw);
  assertToken(token);
  const reader = new SocketReader(raw);
  try {
    const [version] = await reader.read(1);
    if (version !== AUTH_VERSION) throw new Error('不支持的隧道认证版本');
    const received = await reader.read(TOKEN_LENGTH);
    if (!timingSafeEqual(received, token)) {
      raw.end(Buffer.from([AUTH_REJECTED]), () => raw.destroy());
      const error = new Error('客户端凭据认证失败');
      error.code = 'ERR_TUNNEL_AUTH';
      throw error;
    }
    raw.write(Buffer.from([AUTH_OK]));
    return framed(raw, reader);
  } catch (err) {
    reader.release();
    throw err;
  }
}

/** 证书及 ALPN 检查先于凭据发送，没有旧协议回退分支。 */
async function clientHandshake(raw, token) {
  guardRaw(raw);
  assertTlsChannel(raw, true);
  assertToken(token);
  const reader = new SocketReader(raw);
  try {
    raw.write(Buffer.concat([Buffer.from([AUTH_VERSION]), token]));
    const [status] = await reader.read(1);
    if (status !== AUTH_OK) {
      const error = new Error('客户端凭据认证失败');
      error.code = 'ERR_TUNNEL_AUTH';
      throw error;
    }
    return framed(raw, reader);
  } catch (err) {
    reader.release();
    throw err;
  }
}

module.exports = { ...protocol, clientHandshake, serverHandshake };
