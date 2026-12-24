'use strict';

const { Transform } = require('node:stream');
const { DEFAULT_STALL_TIMEOUT_MS } = require('../shared/config.js');
const { failure, protocolError } = require('./protocol.js');

// IPv6 非 jumbo 的 UDP 上限；IPv4 还受 IP 首部限制，由出口按实际地址族检查。
const MAX_UDP = 65535 - 8;

function validateIP(packet) {
  const version = packet[0] >> 4;
  if (version === 4) {
    const header = (packet[0] & 15) * 4;
    if (header >= 20 && header <= packet.length && packet.readUInt16BE(2) === packet.length) return;
  } else if (version === 6 && packet.length >= 40 && packet.readUInt16BE(4) + 40 === packet.length) return;
  throw protocolError('IP 版本、首部或包长错误');
}

/** 输入可以任意切分、合并。只在整包校验后交付，保留 uint16BE 前缀。 */
class PacketFrames extends Transform {
  constructor(kind, mtu, messages = false) {
    super({ readableObjectMode: messages });
    this.ip = kind === 'ip';
    this.limit = this.ip ? mtu : MAX_UDP;
    this.payloadBytes = 0;
    this.header = Buffer.alloc(2);
    this.used = 0;
    this.frame = null;
  }

  _transform(chunk, _, done) {
    try {
      let offset = 0;
      while (offset < chunk.length) {
        if (this.used < 2) {
          const n = chunk.copy(this.header, this.used, offset, offset + 2 - this.used);
          offset += n;
          this.used += n;
          if (this.used !== 2) break;
          const size = this.header.readUInt16BE();
          if (size > this.limit || (this.ip && size < 20)) throw protocolError(`数据报长度非法: ${size}`);
          this.frame = Buffer.allocUnsafe(size + 2);
          this.header.copy(this.frame);
        }
        const n = chunk.copy(this.frame, this.used, offset, offset + this.frame.length - this.used);
        this.used += n;
        offset += n;
        if (this.used !== this.frame.length) break;
        if (this.ip) validateIP(this.frame.subarray(2));
        this.payloadBytes += this.frame.length - 2;
        this.push(this.frame);
        this.frame = null;
        this.used = 0;
      }
    } catch (error) {
      done(error);
      return;
    }
    done();
  }

  _flush(done) {
    done(this.used ? protocolError('数据报被截断') : undefined);
  }
}

/** 管道因下游写满而停读时，心跳不能代替消费进度。 */
function watchDrain(source, tunnel, timeoutMs = DEFAULT_STALL_TIMEOUT_MS) {
  let timer;
  const clear = () => {
    clearTimeout(timer);
    timer = null;
  };
  source.on('pause', () => {
    if (source.readableEnded || source.destroyed || tunnel.destroyed) return;
    timer ??= setTimeout(() => tunnel.destroy(failure('ETIMEDOUT', '数据报排空超时')), timeoutMs).unref();
  });
  source.on('resume', clear);
  source.once('end', clear);
  source.once('close', clear);
  if (source !== tunnel) tunnel.once('close', clear);
}

/** 收到任一 END 后只允许排空，不能靠心跳无限保留另一方向和 TUN。 */
function monitor(tunnel, timeoutMs = DEFAULT_STALL_TIMEOUT_MS) {
  let timer;
  const ending = () => {
    if (tunnel.readableEnded && tunnel.writableFinished) {
      clearTimeout(timer);
      return;
    }
    timer = setTimeout(() => tunnel.destroy(failure('ETIMEDOUT', '等待数据报会话结束超时')), timeoutMs).unref();
  };
  tunnel.once('end', ending);
  tunnel.once('finish', ending);
  tunnel.once('close', () => clearTimeout(timer));
  tunnel.monitor();
}

module.exports = { PacketFrames, watchDrain, monitor };
