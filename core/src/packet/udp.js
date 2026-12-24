'use strict';

const dgram = require('node:dgram');
const { isIP } = require('node:net');
const { Writable } = require('node:stream');
const { DEFAULT_STALL_TIMEOUT_MS } = require('../shared/config.js');
const { log } = require('../shared/log.js');
const { PacketFrames, watchDrain } = require('./frames.js');
const { failure, protocolError } = require('./protocol.js');

async function resolve(host, lookup, signal) {
  const literal = isIP(host);
  if (literal) return { address: host, family: literal };
  return new Promise((resolve, reject) => {
    const cancel = () => reject(signal.reason.code === 'ETIMEDOUT'
      ? failure('ERR_TARGET_DNS', 'UDP 目标解析超时') : signal.reason);
    signal.addEventListener('abort', cancel, { once: true });
    lookup(host, { family: 0 }, (error, address, family) => {
      signal.removeEventListener('abort', cancel);
      if (error) reject(failure('ERR_TARGET_DNS', error.message));
      else resolve({ address, family });
    }, signal);
  });
}

/** 每会话绑定一个目标；返回的 attach(stream) 接管长度前缀流，并返回不计帧头的实时计数。 */
async function openUdp(target, { dnsLookup, stallTimeoutMs = DEFAULT_STALL_TIMEOUT_MS }, signal) {
  signal.throwIfAborted();
  const { address, family } = await resolve(target.host, dnsLookup, signal);
  signal.throwIfAborted();
  const socket = dgram.createSocket(family === 6 ? 'udp6' : 'udp4');
  let active;
  socket.on('error', (error) => active?.destroy(error));
  try {
    // 已完成异步解析。这里只是本地绑定对端，不代表目标可达。
    socket.connectSync(target.port, address);
  } catch (error) {
    socket.close();
    throw error;
  }
  const cancel = () => {
    if (active) active.destroy(signal.reason);
    else socket.close();
  };
  signal.addEventListener('abort', cancel, { once: true });

  return (tunnel) => {
    signal.throwIfAborted();
    active = tunnel;
    const traffic = { upBytes: 0, downBytes: 0 };
    const frames = new PacketFrames('udp', 0, true);
    const sink = new Writable({
      objectMode: true,
      write(frame, _, done) {
        if (family === 4 && frame.length - 2 > 65507) return done(protocolError('IPv4 UDP 数据报过长'));
        socket.send(frame.subarray(2), done);
        traffic.upBytes += frame.length - 2;
      },
    });
    const fail = (error) => tunnel.destroy(error);
    frames.on('error', fail);
    sink.on('error', fail);
    watchDrain(tunnel, tunnel, stallTimeoutMs);
    watchDrain(frames, tunnel, stallTimeoutMs);
    // UDP 没有半关闭。发送完 END 之前的完整报文就结束会话，不再等待对端回包。
    sink.once('finish', () => tunnel.end());
    tunnel.pipe(frames).pipe(sink);

    let timer;
    let dropped = 0;
    socket.on('message', (message) => {
      if (tunnel.destroyed || tunnel.writableEnded || signal.aborted) return;
      // UDP 无法反压远端；下行 TLS 停读时只能整包丢弃，不能无限累积或切开数据报。
      if (timer) { dropped++; return; }
      const frame = Buffer.allocUnsafe(2 + message.length);
      frame.writeUInt16BE(message.length);
      message.copy(frame, 2);
      traffic.downBytes += message.length;
      if (!tunnel.write(frame)) {
        timer = setTimeout(() => fail(failure('ETIMEDOUT', 'UDP 回包排空超时')), stallTimeoutMs).unref();
        tunnel.once('drain', () => {
          clearTimeout(timer);
          timer = null;
          if (dropped) log(`UDP 下行阻塞，丢弃 ${dropped} 个回包`);
          dropped = 0;
        });
      }
    });
    tunnel.once('close', () => {
      clearTimeout(timer);
      signal.removeEventListener('abort', cancel);
      frames.destroy();
      sink.destroy();
      socket.close();
    });
    return traffic;
  };
}

module.exports = { openUdp };
