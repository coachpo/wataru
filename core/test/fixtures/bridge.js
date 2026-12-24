'use strict';

const tls = require('node:tls');
const { X509Certificate } = require('node:crypto');
const { once } = require('node:events');
const { SocketReader } = require('../../src/shared/socket-reader.js');

function failure(code, message) {
  return Object.assign(new Error(message), { code });
}

/** 独立于系统扩展校验同代回环桥，只信任给定证书，并逐字节核对叶证书。 */
async function pinnedSocket({ bridgePort, certificate }) {
  const der = Buffer.from(certificate, 'base64');
  const socket = tls.connect({
    host: '127.0.0.1', port: bridgePort, minVersion: 'TLSv1.3', maxVersion: 'TLSv1.3',
    ALPNProtocols: ['twinferry/local-2'], ciphers: 'TLS_CHACHA20_POLY1305_SHA256',
    ca: new X509Certificate(der).toString(), rejectUnauthorized: true,
  });
  socket.on('error', () => {});
  try {
    await once(socket, 'secureConnect');
    if (!socket.authorized || socket.getProtocol() !== 'TLSv1.3' || socket.alpnProtocol !== 'twinferry/local-2' ||
        socket.getCipher().standardName !== 'TLS_CHACHA20_POLY1305_SHA256' || !socket.getPeerCertificate().raw.equals(der)) {
      throw failure('ERR_BRIDGE_IDENTITY', '控制桥身份或协议不匹配');
    }
    return socket;
  } catch (error) {
    socket.destroy();
    throw error;
  }
}

/** 仅在通过双向身份确认后，调用方才能写入目标和业务数据。 */
async function bridgeSocket(settings) {
  const secret = Buffer.from(settings.token, 'base64');
  if (secret.length !== 32 || secret.toString('base64') !== settings.token) {
    throw failure('ERR_BRIDGE_TOKEN', '控制桥令牌格式错误');
  }
  const socket = await pinnedSocket(settings);
  const reader = new SocketReader(socket);
  try {
    socket.write(secret);
    const [ack] = await reader.read(1);
    if (ack === 1) throw failure('ERR_BRIDGE_AUTH', '控制桥令牌已失效');
    if (ack !== 0 || reader.length) throw failure('ERR_BRIDGE_ACK', '控制桥应答不正确');
    return socket;
  } catch (error) {
    socket.destroy();
    throw error;
  } finally {
    reader.release();
  }
}

module.exports = { bridgeSocket, pinnedSocket };
