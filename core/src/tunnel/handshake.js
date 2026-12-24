'use strict';

const { timingSafeEqual } = require('node:crypto');
const { DEFAULT_HEARTBEAT_TIMEOUT_MS, TOKEN_LENGTH } = require('../shared/config.js');
const { SocketReader } = require('../shared/socket-reader.js');
const { FramedSocket, assertTlsChannel } = require('./framed-socket.js');
const { ALPN_PROTOCOL, AUTH_VERSION, PACKET_ALPN, PACKET_AUTH_VERSION, AUTH_OK, AUTH_REJECTED } = require('./protocol.js');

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
function encodeTimeout(ms) {
  const field = Buffer.alloc(4);
  field.writeUInt32BE(ms);
  return field;
}

async function readTimeout(reader) {
  const ms = (await reader.read(4)).readUInt32BE();
  if (!ms || ms > 2_147_483_647) throw new Error('对端隧道存活超时超出定时器范围');
  return ms;
}

function framed(raw, reader, heartbeatMs, peerMs, alpn) {
  const stream = new FramedSocket(raw, takeLeftover(reader), heartbeatMs, peerMs, alpn);
  if (stream.destroyed) throw stream.failure;
  return stream;
}

/** 只在 TLS 1.3 通道中验证凭据；成功前不交付 OPEN，也不连接目标。 */
async function serverHandshake(raw, token, heartbeatMs = DEFAULT_HEARTBEAT_TIMEOUT_MS, alpn = ALPN_PROTOCOL) {
  guardRaw(raw);
  assertTlsChannel(raw, false, alpn);
  assertToken(token);
  const reader = new SocketReader(raw);
  try {
    const [version] = await reader.read(1);
    if (version !== (alpn === PACKET_ALPN ? PACKET_AUTH_VERSION : AUTH_VERSION)) throw new Error('不支持的隧道认证版本');
    const received = await reader.read(TOKEN_LENGTH);
    if (!timingSafeEqual(received, token)) {
      raw.end(Buffer.from([AUTH_REJECTED]), () => raw.destroy());
      const error = new Error('客户端凭据认证失败');
      error.code = 'ERR_TUNNEL_AUTH';
      throw error;
    }
    const peerMs = await readTimeout(reader);
    raw.write(Buffer.concat([Buffer.from([AUTH_OK]), encodeTimeout(heartbeatMs)]));
    return framed(raw, reader, heartbeatMs, peerMs, alpn);
  } catch (err) {
    reader.release();
    throw err;
  }
}

/** 证书身份及 ALPN 检查必须先于凭据发送。 */
async function clientHandshake(raw, token, heartbeatMs = DEFAULT_HEARTBEAT_TIMEOUT_MS, alpn = ALPN_PROTOCOL) {
  guardRaw(raw);
  assertTlsChannel(raw, true, alpn);
  assertToken(token);
  const reader = new SocketReader(raw);
  try {
    const version = alpn === PACKET_ALPN ? PACKET_AUTH_VERSION : AUTH_VERSION;
    raw.write(Buffer.concat([Buffer.from([version]), token, encodeTimeout(heartbeatMs)]));
    const [status] = await reader.read(1);
    if (status !== AUTH_OK) {
      const error = new Error('客户端凭据认证失败');
      error.code = 'ERR_TUNNEL_AUTH';
      throw error;
    }
    const peerMs = await readTimeout(reader);
    return framed(raw, reader, heartbeatMs, peerMs, alpn);
  } catch (err) {
    reader.release();
    throw err;
  }
}

module.exports = { clientHandshake, serverHandshake };
