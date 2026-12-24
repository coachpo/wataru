'use strict';

const { addAbortSignal, Duplex } = require('node:stream');
const { finished } = require('node:stream/promises');
const { endSoon } = require('../shared/relay.js');
const { dialTls } = require('../tunnel/tls-transport.js');
const { clientHandshake } = require('../tunnel/handshake.js');
const { PACKET_ALPN } = require('../tunnel/protocol.js');
const { PacketFrames, watchDrain, monitor } = require('./frames.js');
const { encodeRequest, decodeResult, failure, protocolError } = require('./protocol.js');

// 对端可以先发 END。等完整的双向 TLS 关闭（而不是某个校验器的 finish）后才结束写侧。
function packetStream(tunnel, kind, mtu, stallTimeoutMs) {
  const outgoing = new PacketFrames(kind, mtu);
  const incoming = new PacketFrames(kind, mtu);
  let writing;
  const release = (error) => {
    const callback = writing;
    writing = null;
    callback?.(error);
  };
  const stream = new Duplex({
    read() { incoming.resume(); },
    write(chunk, encoding, done) {
      if (outgoing.write(chunk, encoding)) done();
      else writing = done;
    },
    final(done) {
      outgoing.end();
      finished(tunnel, { cleanup: true }).then(() => done(), done);
    },
    destroy(error, done) {
      outgoing.destroy();
      incoming.destroy();
      if (writing) release(error ?? failure('ABORT_ERR', '数据报写入已取消'));
      if (tunnel.closed) return done(error);
      tunnel.once('close', () => done(error));
      tunnel.destroy(error);
    },
  });
  stream.measureTraffic = () => ({
    get upBytes() { return outgoing.payloadBytes; },
    get downBytes() { return incoming.payloadBytes; },
  });
  stream.on('error', () => {});
  const fail = (error) => stream.destroy(error);
  outgoing.on('error', fail);
  incoming.on('error', fail);
  tunnel.on('error', fail);
  outgoing.on('drain', release);
  incoming.on('data', (frame) => {
    if (!stream.push(frame)) incoming.pause();
  });
  incoming.once('end', () => {
    if (!stream.writableEnded) stream.end();
    stream.push(null);
  });
  monitor(tunnel, stallTimeoutMs);
  watchDrain(outgoing, tunnel, stallTimeoutMs);
  watchDrain(tunnel, tunnel, stallTimeoutMs);
  outgoing.pipe(tunnel).pipe(incoming);
  return stream;
}

/**
 * config 使用 TCP 入口的同一份出口身份与实际拨号端点。
 * probe 返回 { capabilities, mtu, peerAddress }；udp、ip 另返回双向 uint16BE 长度前缀流。
 * peerAddress 是外层实际拨号 IP（可能为回环），stream.measureTraffic() 仅累计完整报文的载荷。
 * request.onAuthenticated 在认证通过且还未发送 OPEN 时同步调用，允许上层撤销线路预选期限。
 * 每个会话仅一次建链，signal 在交付后仍可取消，不重放已发送的数据报。
 */
async function openPacket(config, request) {
  const { kind, signal } = request;
  const hello = encodeRequest(request);
  const { server, serverLookup, ca, servername, connectTimeoutMs = 15_000 } = config;
  const deadline = new AbortController();
  const timer = setTimeout(() => deadline.abort(failure('ETIMEDOUT', '数据报建链超时')), connectTimeoutMs);
  const pending = signal ? AbortSignal.any([signal, deadline.signal]) : deadline.signal;
  let stage = 'TCP/TLS';
  let raw;
  let tunnel;
  const cancel = () => {
    if (tunnel) tunnel.destroy(pending.reason);
    // AUTH 尚未通过时不能发应用帧。外层映射可能吞 FIN，改由 TLS 通知结束等待。
    else if (raw?.writable) {
      if (raw.readableEnded) raw.destroy();
      else endSoon(raw);
    }
  };
  try {
    raw = await dialTls({
      host: server.host, port: server.port, lookup: serverLookup, ca, servername,
      timeoutMs: connectTimeoutMs, signal: pending, packet: true,
    });
    pending.addEventListener('abort', cancel, { once: true });
    pending.throwIfAborted();
    stage = 'AUTH';
    tunnel = await clientHandshake(raw, config.token, config.heartbeatTimeoutMs, PACKET_ALPN);
    pending.throwIfAborted();
    request.onAuthenticated?.();
    pending.throwIfAborted();
    stage = 'OPEN/RESULT';
    tunnel.write(hello);
    const result = decodeResult(await tunnel.readExactly(4), request);
    result.peerAddress = raw.remoteAddress;
    pending.throwIfAborted();
    if (tunnel.destroyed || (kind !== 'probe' && tunnel.receivedEnd)) {
      throw tunnel.failure ?? failure('ECONNRESET', '数据报会话在交接前已关闭');
    }
    if (kind === 'probe') {
      tunnel.once('data', () => tunnel.destroy(protocolError('能力探测不能附带业务数据')));
      tunnel.end();
      tunnel.resume();
      await finished(tunnel, { cleanup: true });
      return result;
    }
    const stream = packetStream(tunnel, kind, result.mtu, config.stallTimeoutMs);
    if (signal) addAbortSignal(signal, stream);
    return { ...result, stream };
  } catch (error) {
    if (pending.aborted) cancel();
    else (tunnel ?? raw)?.destroy();
    if (signal?.aborted) throw signal.reason;
    const cause = pending.aborted ? pending.reason : error;
    cause.stage ??= cause.code === 'ERR_TARGET_DNS' ? 'DNS' : stage;
    throw cause;
  } finally {
    clearTimeout(timer);
    pending.removeEventListener('abort', cancel);
  }
}

module.exports = { openPacket };
