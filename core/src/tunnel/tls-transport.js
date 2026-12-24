'use strict';

const net = require('node:net');
const tls = require('node:tls');
const { ALPN_PROTOCOL, PACKET_ALPN } = require('./protocol.js');
const { HANDSHAKE_TIMEOUT_MS, KEEPALIVE_INITIAL_DELAY_MS } = require('../shared/config.js');
const { endSoon } = require('../shared/relay.js');
// 变更套件时需要单独核对 TLS 记录的密钥用量与运行时的 KeyUpdate 策略。
const TLS_CIPHERS = 'TLS_CHACHA20_POLY1305_SHA256';

function transportError(code, message) {
  return Object.assign(new Error(message), { code });
}

function abortReason(signal) {
  return signal.reason instanceof Error
    ? signal.reason
    : transportError('ABORT_ERR', 'TLS 建连已取消');
}

/**
 * 建立证书链、主机身份与应用协议均验证通过的 TLS 连接。
 * signal 和 timeoutMs 仅约束 TCP / TLS 建连；成功后由调用方接管生命周期。
 */
function dialTls({ host = 'localhost', port, lookup, ca, servername, timeoutMs = 15_000, signal, packet = false }) {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) {
      reject(abortReason(signal));
      return;
    }
    if (!Number.isInteger(timeoutMs) || timeoutMs <= 0) {
      reject(new RangeError('TLS 连接超时必须是正整数毫秒'));
      return;
    }

    let socket;
    let timer;
    let settled = false;
    const identity = servername ?? host;
    const cleanup = () => {
      clearTimeout(timer);
      socket?.off('secureConnect', onSecure);
      socket?.off('error', onError);
      socket?.off('close', onClose);
      signal?.removeEventListener('abort', onAbort);
    };
    const finish = (error) => {
      if (settled) return;
      settled = true;
      cleanup();
      if (error) {
        // 旧出口已完成受信 TLS 握手。用 close_notify 回收其 AUTH 等待，不依赖外层传递 FIN。
        if (error.code === 'ERR_TUNNEL_CAPABILITY') endSoon(socket);
        else socket?.destroy();
        reject(error);
      } else {
        socket.setNoDelay(true);
        resolve(socket);
      }
    };
    const onError = (error) => finish(error);
    const onClose = () => finish(transportError('ECONNRESET', 'TLS 握手完成前连接已关闭'));
    const onAbort = () => finish(abortReason(signal));
    const onSecure = () => {
      if (!socket.authorized) {
        finish(transportError('ERR_TUNNEL_CERTIFICATE', '隧道服务器证书验证失败'));
      } else if (socket.getProtocol() !== 'TLSv1.3') {
        finish(transportError('ERR_TUNNEL_TLS_VERSION', '隧道需要 TLS 1.3'));
      } else if (packet && socket.alpnProtocol === ALPN_PROTOCOL) {
        finish(transportError('ERR_TUNNEL_CAPABILITY', '该出口只支持 TCP，请升级出口以使用 UDP 或 IP 隧道'));
      } else if (socket.alpnProtocol !== (packet ? PACKET_ALPN : ALPN_PROTOCOL)) {
        finish(transportError('ERR_TUNNEL_ALPN', '隧道服务器未协商所需应用协议'));
      } else {
        finish();
      }
    };
    timer = setTimeout(() => {
      finish(transportError('ETIMEDOUT', `TLS 建连超时（${timeoutMs}ms）`));
    }, timeoutMs);

    try {
      socket = tls.connect({
        host,
        port,
        lookup,
        ca,
        // SNI 只发送 DNS 名；主机身份始终由标准检查器验证，IP 使用 IP SAN。
        servername: net.isIP(identity) ? undefined : identity,
        checkServerIdentity: (_hostname, certificate) => tls.checkServerIdentity(identity, certificate),
        rejectUnauthorized: true,
        minVersion: 'TLSv1.3',
        ciphers: TLS_CIPHERS,
        // 允许旧出口协商出 v6 仅用于明确识别；上方拒绝交接，不发送凭据或降级请求。
        ALPNProtocols: packet ? [PACKET_ALPN, ALPN_PROTOCOL] : [ALPN_PROTOCOL],
        allowHalfOpen: true,
        keepAlive: true,
        keepAliveInitialDelay: KEEPALIVE_INITIAL_DELAY_MS,
      });
    } catch (error) {
      finish(error);
      return;
    }
    // 阶段性 error 监听摘除后，交接窗口中的异步错误仍须有人接管。
    socket.on('error', () => {});
    socket.once('secureConnect', onSecure);
    socket.once('error', onError);
    socket.once('close', onClose);
    signal?.addEventListener('abort', onAbort, { once: true });
    // net.connect 可在返回之前调用同步 lookup；不能丢失其中发生的取消。
    if (signal?.aborted) onAbort();
  });
}

/** 客户端凭据认证由上层在 secureConnection 后执行。 */
function createTlsServer({ allowPackets = false, ...options }, listener) {
  const protocols = allowPackets ? [PACKET_ALPN, ALPN_PROTOCOL] : [ALPN_PROTOCOL];
  const server = tls.createServer({
    ...options,
    minVersion: 'TLSv1.3',
    ciphers: TLS_CIPHERS,
    ALPNProtocols: protocols,
    // 握手前的 FIN 意味着对端无法再完成 TLS。让 Node 立即回收此连接，
    // 避免等待握手期限才释放名额并把主动离开记为超时。
    allowHalfOpen: false,
    keepAlive: true,
    keepAliveInitialDelay: KEEPALIVE_INITIAL_DELAY_MS,
    handshakeTimeout: options.handshakeTimeout ?? HANDSHAKE_TIMEOUT_MS,
  }, (socket) => {
    socket.on('error', () => {});
    // 未发送 ALPN 的 TLS 客户端也不能进入应用认证阶段。
    if (socket.getProtocol() !== 'TLSv1.3') {
      socket.destroy(transportError('ERR_TUNNEL_TLS_VERSION', '隧道需要 TLS 1.3'));
      return;
    }
    if (!protocols.includes(socket.alpnProtocol)) {
      socket.destroy(transportError('ERR_TUNNEL_ALPN', '客户端未协商所需应用协议'));
      return;
    }
    // 安全通道交接后，双向关闭顺序由上层协议控制。
    socket.allowHalfOpen = true;
    if (typeof listener === 'function') listener(socket);
  });
  // 对端仅保持静默时没有 FIN，握手超时仍须主动回收。
  server.on('tlsClientError', (_error, socket) => socket.destroy());
  return server;
}

module.exports = { dialTls, createTlsServer };
