'use strict';

const tls = require('node:tls');
const { Duplex } = require('node:stream');
const { ipv6ToString } = require('../shared/address.js');
const { ALPN_PROTOCOL, PACKET_ALPN, BRIDGE_ALPN, STATUS, ConnectError } = require('./protocol.js');
const ATYP_IPV4 = 0x01;
const ATYP_DOMAIN = 0x03;
const ATYP_IPV6 = 0x04;
const FRAME_DATA = 0x00;
const FRAME_END = 0x01;
const FRAME_HEARTBEAT = 0x02;
const FRAME_PACKET_CANCEL = 0x03;
const CANCEL_DRAIN_MS = 2000;
const FRAME_HEADER_LENGTH = 3;
const MAX_PAYLOAD_LENGTH = 16 * 1024;
const PLAIN_HIGH_WATER = 256 * 1024;
const PLAIN_LOW_WATER = 64 * 1024;

function assertTlsChannel(raw, client = false, alpn = ALPN_PROTOCOL) {
  if (!(raw instanceof tls.TLSSocket) || !raw.encrypted || raw.getProtocol() !== 'TLSv1.3') {
    throw new Error('隧道只接受 TLS 1.3 连接');
  }
  if (![ALPN_PROTOCOL, PACKET_ALPN, BRIDGE_ALPN].includes(alpn) || raw.alpnProtocol !== alpn) {
    throw new Error('隧道 ALPN 不匹配');
  }
  if (client && !raw.authorized) throw new Error('隧道服务器证书未通过验证');
}

/** TLS 负责认证与加密。控制帧始终留在分帧层，应用流只能读到 DATA 和单向 EOF。 */
class FramedSocket extends Duplex {
  constructor(raw, initial, heartbeatMs, peerMs, alpn) {
    assertTlsChannel(raw, false, alpn);
    super({ allowHalfOpen: true });

    // 握手和 relay 接管之间也可能收到 RST，常驻监听避免异步错误无人接收。
    this.on('error', () => {});

    this.raw = raw;

    this.pending = Buffer.alloc(0); // 已到达但尚未成帧的 TLS 明文
    this.plainChunks = []; // 已解密、尚未被消费的明文
    this.plainLength = 0;
    this.exactWaiters = [];
    this.flowStarted = false; // 是否已进入流式读取（之后不允许精确读取）
    this.receivedEnd = false;
    this.localEndQueued = false;
    this.localEndFlushed = false;
    this.remoteEnded = false;
    this.rawClosed = false;
    this.readEnded = false;
    this.rawPaused = false;
    this.failure = null;
    this.traffic = null;
    this.cancelWrite = null;
    this.cancelFinal = null;
    this.destroyCallback = null;
    this.timeoutMs = heartbeatMs;
    this.peerMs = peerMs;
    this.heartbeat = null;
    this.silence = null;
    this.closeTimer = null;
    this.controlPending = false;

    this.onRawData = (chunk) => {
      try {
        this.silence?.refresh();
        this.feed(chunk);
      } catch (err) {
        this.fail(err);
      }
    };
    this.onRawEnd = () => {
      if (this.pending.length > 0 || !this.receivedEnd || !this.localEndQueued) {
        this.fail(new Error('隧道被截断：双向应用 END 完成前 TLS 已结束'));
        return;
      }
      this.remoteEnded = true;
    };
    this.onRawClose = () => {
      this.rawClosed = true;
      if (!this.remoteEnded || !raw.writableFinished) {
        this.fail(this.failure ?? new Error('隧道连接在应用关闭完成前关闭'));
        return;
      }
      this.detachRaw();
      this.completeDestroy();
      // 正常 TLS close 时上层可能仍未消费完明文，交给 Duplex 排空后自动销毁。
    };
    this.onRawError = (err) => this.fail(err);

    raw.on('data', this.onRawData);
    raw.on('end', this.onRawEnd);
    raw.on('close', this.onRawClose);
    raw.on('error', this.onRawError);
    // 握手用的是 'data' 监听（流动模式），这里继续流动，避免中间出现无人接管的窗口。
    raw.resume();

    try {
      if (initial && initial.length > 0) this.feed(initial);
      if (raw.readableEnded) this.onRawEnd();
      if (raw.destroyed) this.onRawClose();
    } catch (err) {
      this.destroy(err);
      throw err;
    }
  }

  /** 仅在目标接通后启动。TCP 保活只能触达本地转发器，不能代替对端的 TLS 流量。 */
  monitor() {
    // 单向大流量时，等待对端回包会把探测排在整个发送队列后面。
    // 两个方向独立发送，即使持续收到数据也要向对端报告存活。
    const interval = Math.max(1, Math.floor(Math.min(this.timeoutMs, this.peerMs) / 3));
    this.heartbeat = setInterval(() => this.sendHeartbeat(), interval).unref();
    this.silence = setTimeout(() => {
      // 本地主动停读期间由 TCP 排空或 HTTP 请求期限负责，恢复时重新计时。
      if (this.rawPaused) return;
      this.fail(Object.assign(new Error(`隧道未收到对端数据（${this.timeoutMs}ms）`), { code: 'ETIMEDOUT' }));
    }, this.timeoutMs).unref();
  }

  stopMonitor() {
    this.heartbeat?.[Symbol.dispose]();
    this.silence?.[Symbol.dispose]();
    this.heartbeat = null;
    this.silence = null;
  }

  sendHeartbeat() {
    // 控制帧可以在应用 END 后发送，但不能排到 TLS FIN 后。背压时合并在途控制写。
    if (this.raw.writableEnded || this.raw.destroyed || this.controlPending) return;
    this.controlPending = true;
    try {
      this.raw.write(this.encodeFrame(FRAME_HEARTBEAT, Buffer.alloc(0)), (err) => {
        this.controlPending = false;
        if (err && !this.raw.destroyed) this.fail(err);
      });
    } catch (err) {
      this.fail(err);
    }
  }

  /** 精确读取 n 字节分帧后的明文；取剩的字节留在内部队列，之后 pipe 仍按序拿到。 */
  readExactly(n) {
    if (this.flowStarted || this.listenerCount('data') > 0 || this.listenerCount('readable') > 0) {
      return Promise.reject(new Error('隧道已进入流式读取，不能再精确读取'));
    }
    if (n <= 0) return Promise.resolve(Buffer.alloc(0));
    return new Promise((resolve, reject) => {
      this.exactWaiters.push({ n, resolve, reject });
      this.settleExact();
      // 精确读取也可能先耗尽高水位队列；未进入流式阶段时不会有 _read() 唤醒它。
      if (this.rawPaused && (this.exactWaiters.length || this.plainLength <= PLAIN_LOW_WATER)) this.resumeRaw();
    });
  }

  /** 读取目标请求头（服务器侧）：| atyp | addr | port(2) |。 */
  async readTarget() {
    const [addressType] = await this.readExactly(1);

    let host;
    if (addressType === ATYP_IPV4) {
      host = Array.from(await this.readExactly(4)).join('.');
    } else if (addressType === ATYP_IPV6) {
      host = ipv6ToString(await this.readExactly(16));
    } else if (addressType === ATYP_DOMAIN) {
      const [nameLength] = await this.readExactly(1);
      if (nameLength === 0) throw new Error('目标域名为空');
      const nameBytes = await this.readExactly(nameLength);
      host = nameBytes.toString('utf8');
    } else {
      throw new ConnectError(STATUS.ADDRESS_TYPE_NOT_SUPPORTED, `不支持的目标地址类型 0x${addressType.toString(16)}`);
    }

    const portBytes = await this.readExactly(2);
    const port = portBytes.readUInt16BE(0);
    if (port === 0) throw new ConnectError(STATUS.GENERAL_FAILURE, '目标端口为 0');
    return { host, port };
  }

  takePlain(n) {
    const parts = [];
    let need = n;
    while (need > 0) {
      const chunk = this.plainChunks[0];
      if (chunk.length <= need) {
        this.plainChunks.shift();
        this.plainLength -= chunk.length;
        parts.push(chunk);
        need -= chunk.length;
      } else {
        parts.push(chunk.subarray(0, need));
        this.plainChunks[0] = chunk.subarray(need);
        this.plainLength -= need;
        need = 0;
      }
    }
    return parts.length === 1 ? parts[0] : Buffer.concat(parts, n);
  }

  settleExact() {
    while (this.exactWaiters.length > 0) {
      const waiter = this.exactWaiters[0];
      if (this.plainLength >= waiter.n) {
        this.exactWaiters.shift();
        waiter.resolve(this.takePlain(waiter.n));
        continue;
      }
      if (this.failure || this.receivedEnd) {
        this.exactWaiters.shift();
        waiter.reject(this.failure ?? new Error('隧道在读取完成前关闭'));
        continue;
      }
      return;
    }
  }

  feed(chunk) {
    this.pending = this.pending.length === 0 ? chunk : Buffer.concat([this.pending, chunk]);
    let offset = 0;
    while (this.pending.length - offset >= FRAME_HEADER_LENGTH) {
      const type = this.pending[offset];
      if (this.receivedEnd && type !== FRAME_HEARTBEAT) throw new Error('应用 END 之后仍有数据');
      const length = this.pending.readUInt16BE(offset + 1);
      if (length > MAX_PAYLOAD_LENGTH) throw new Error(`隧道帧长度非法: ${length}`);
      if (type === FRAME_HEARTBEAT) {
        if (length !== 0) throw new Error('心跳帧的载荷必须为空');
        offset += FRAME_HEADER_LENGTH;
        continue;
      }
      if (type === FRAME_PACKET_CANCEL && this.raw.alpnProtocol === PACKET_ALPN) {
        if (length !== 0) throw new Error('会话取消帧的载荷必须为空');
        throw Object.assign(new Error('对端取消数据报会话'), { code: 'ERR_PACKET_CANCELLED' });
      }
      if (type !== FRAME_DATA && type !== FRAME_END) throw new Error(`未知帧类型 0x${type.toString(16)}`);
      if (type === FRAME_END && length !== 0) throw new Error('应用 END 的载荷必须为空');
      if (this.pending.length - offset < FRAME_HEADER_LENGTH + length) break;
      const body = Buffer.from(this.pending.subarray(offset + FRAME_HEADER_LENGTH, offset + FRAME_HEADER_LENGTH + length));
      offset += FRAME_HEADER_LENGTH + length;
      if (type === FRAME_END) {
        this.receivedEnd = true;
      } else if (body.length > 0) {
        this.plainChunks.push(body);
        this.plainLength += body.length;
        this.settleExact();
        this.pump();
      }
    }
    if (offset > 0) this.pending = Buffer.from(this.pending.subarray(offset));
    if (this.receivedEnd && this.pending.length > 0 && this.pending[0] !== FRAME_HEARTBEAT) {
      throw new Error('应用 END 之后仍有数据');
    }
    // 先验证整批帧，再交付逻辑 EOF；同批 END 后的非法字节不能先变成正常结束。
    if (this.receivedEnd) {
      // 之后只允许控制帧，滞留的明文不应挡住底层关闭。
      this.resumeRaw();
      this.settleExact();
      this.pump();
      this.endRaw();
    }
    if (!this.destroyed && !this.exactWaiters.length && this.plainLength > PLAIN_HIGH_WATER) this.pauseRaw();
  }

  encodeFrame(type, payload) {
    const header = Buffer.alloc(FRAME_HEADER_LENGTH);
    header[0] = type;
    header.writeUInt16BE(payload.length, 1);
    return Buffer.concat([header, payload]);
  }

  pauseRaw() {
    if (this.rawPaused || this.receivedEnd) return;
    this.rawPaused = true;
    this.raw.pause();
  }

  resumeRaw() {
    if (!this.rawPaused) return;
    this.rawPaused = false;
    this.silence?.refresh();
    this.raw.resume();
  }

  /** 由入口交接业务时启用。精确读取的 RESULT 不经过 pump，同批早到的业务数据才计入。 */
  measureTraffic() {
    this.traffic = { upBytes: 0, downBytes: 0 };
    return this.traffic;
  }

  pump() {
    if (!this.flowStarted || this.readEnded) return;
    while (this.plainChunks.length > 0) {
      const chunk = this.plainChunks.shift();
      this.plainLength -= chunk.length;
      if (this.traffic) this.traffic.downBytes += chunk.length;
      if (!this.push(chunk)) {
        this.pauseRaw();
        return;
      }
    }
    // _read() 可能在高水位时已经调用，排空至低水位后必须主动恢复底层读取。
    if (this.rawPaused && this.plainLength <= PLAIN_LOW_WATER) this.resumeRaw();
    if (this.plainChunks.length === 0 && this.receivedEnd) {
      this.readEnded = true;
      this.push(null);
    }
  }

  _read() {
    if (this.exactWaiters.length > 0) {
      this.destroy(new Error('精确读取未完成时不能同时读取流'));
      return;
    }
    // 第一次被读取即视为进入流式阶段：之后的明文按序 push，禁止精确读取。
    this.flowStarted = true;
    if (this.rawPaused && this.plainLength <= PLAIN_LOW_WATER && this.readableLength < this.readableHighWaterMark) {
      this.resumeRaw();
    }
    this.pump();
  }

  _write(chunk, encoding, callback) {
    const payload = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk, encoding);

    // 底层写满时保留尚未发送的数据；销毁必须同时取消 drain 并完成此写入。
    let offset = 0;
    let completed = false;
    const finish = (err) => {
      if (completed) return;
      completed = true;
      this.raw.off('drain', writeRemainingFrames);
      if (this.cancelWrite === finish) this.cancelWrite = null;
      callback(err);
    };
    const writeRemainingFrames = () => {
      if (completed) return;
      if (this.destroyed || this.raw.destroyed) {
        finish(this.failure ?? new Error('隧道已关闭，无法继续写入'));
        return;
      }
      try {
        while (offset < payload.length) {
          const end = Math.min(offset + MAX_PAYLOAD_LENGTH, payload.length);
          const frame = this.encodeFrame(FRAME_DATA, payload.subarray(offset, end));
          offset = end;
          // false 也表示本帧已被接收；排队但未交给 TLS 的后续帧不能提前计数。
          const ready = this.raw.write(frame);
          if (this.traffic) this.traffic.upBytes += frame.length - FRAME_HEADER_LENGTH;
          if (!ready) {
            if (!completed) this.raw.once('drain', writeRemainingFrames);
            return;
          }
        }
      } catch (err) {
        finish(err);
        return;
      }
      finish();
    };

    this.cancelWrite = finish;
    writeRemainingFrames();
  }

  _final(callback) {
    if (this.raw.destroyed) {
      callback(new Error('底层连接已关闭，无法发送应用 END'));
      return;
    }
    let completed = false;
    const finish = (err) => {
      if (completed) return;
      completed = true;
      if (this.cancelFinal === finish) this.cancelFinal = null;
      if (!err) {
        this.localEndFlushed = true;
        this.endRaw();
        err = this.failure ?? undefined;
      }
      callback(err);
    };
    this.cancelFinal = finish;
    this.localEndQueued = true;
    try {
      // END 只结束应用写侧；TLS 保持可写，半关闭后的取消仍能形成提前 TLS EOF。
      this.raw.write(this.encodeFrame(FRAME_END, Buffer.alloc(0)), finish);
    } catch (err) {
      finish(err);
    }
  }

  endRaw() {
    if (!this.localEndFlushed || !this.receivedEnd || this.raw.writableEnded || this.raw.destroyed) return;
    this.stopMonitor();
    // 即使应用 Duplex 已自动销毁，TLS 关闭阶段也必须有且仅有一个最终期限。
    this.closeTimer = setTimeout(() => {
      this.fail(Object.assign(new Error(`等待 TLS 关闭超时（${this.timeoutMs}ms）`), { code: 'ETIMEDOUT' }));
    }, this.timeoutMs).unref();
    try { this.raw.end(); }
    catch (err) { this.fail(err); }
  }

  detachRaw() {
    this.stopMonitor();
    // TLS 关闭可能迟于上层会话结束，释放各定时器本身，不经下一会话的计时环境。
    this.closeTimer?.[Symbol.dispose]();
    this.closeTimer = null;
    this.raw.off('data', this.onRawData);
    this.raw.off('end', this.onRawEnd);
    this.raw.off('close', this.onRawClose);
    this.raw.off('error', this.onRawError);
  }

  completeDestroy(err) {
    const callback = this.destroyCallback;
    if (callback === null) return;
    this.destroyCallback = null;
    this.detachRaw();
    if (err && !this.raw.destroyed) this.raw.destroy(err);
    callback(err);
  }

  fail(err) {
    this.failure = err;
    this.settleExact();
    // 自动销毁期间重复调用 destroy(error) 无效；延迟的回调仍须传播 TLS / 尾随帧错误。
    if (this.destroyCallback !== null) this.completeDestroy(err);
    else this.destroy(err);
  }

  destroy(err) {
    // 自动销毁只是在等待 TLS 关闭，调用方仍可取消这段等待并释放底层连接。
    if (this.destroyCallback) {
      this.fail(err ?? new Error('已取消隧道关闭等待'));
      return this;
    }
    return super.destroy(err);
  }

  // 外层端口映射不一定传播 TCP FIN。v6 以提前的 TLS close_notify 表示取消，绝不补应用 END；
  // v7 使用专用取消帧。两种写入都有期限，完成不代表对端已经清理。
  sendCancellation(err, callback) {
    let completed = false;
    const finish = () => {
      if (completed) return;
      completed = true;
      timer[Symbol.dispose]();
      this.raw.off('close', finish);
      this.raw.destroy(err);
      callback(err);
    };
    const timer = setTimeout(finish, Math.min(this.timeoutMs, CANCEL_DRAIN_MS)).unref();
    this.raw.once('close', finish);
    try {
      if (this.raw.alpnProtocol === PACKET_ALPN) this.raw.write(this.encodeFrame(FRAME_PACKET_CANCEL, Buffer.alloc(0)), finish);
      else this.raw.end(finish);
    } catch { finish(); }
  }

  _destroy(err, callback) {
    if (!err && !this.failure && this.receivedEnd && this.localEndFlushed && this.readableEnded && this.writableFinished) {
      // finished() 仍等待 close；逻辑双向 EOF 不得提前掩盖尚未完成的 TLS 关闭错误。
      this.destroyCallback = callback;
      if (this.rawClosed) this.completeDestroy();
      else this.endRaw();
      return;
    }
    // 仅主动取消可请求 TLS 结束。不得为关闭通知而强制 uncork 或排空尚在等待的 DATA / END。
    const closeNotify = this.raw.alpnProtocol === ALPN_PROTOCOL && !this.failure &&
      !this.raw.writableCorked && !this.cancelWrite && !this.cancelFinal;
    this.failure = err ?? new Error('隧道已关闭');
    this.settleExact();
    this.detachRaw();
    // 未完成双向 END 的 TLS EOF 是取消，即使一方已合法半关闭也不会被误作正常完成。
    const packetCancel = this.raw.alpnProtocol === PACKET_ALPN && !this.localEndQueued &&
      this.failure.code !== 'ERR_PACKET_CANCELLED';
    const notify = (closeNotify || packetCancel) && this.raw.writable && !this.raw.readableEnded;
    if (!notify && !this.raw.destroyed) this.raw.destroy(err);
    // 完成在途 _write 后，Writable 才能以错误释放排队写入和 end 等待者。
    const cancelWrite = this.cancelWrite;
    this.cancelWrite = null;
    if (cancelWrite !== null) cancelWrite(this.failure);
    const cancelFinal = this.cancelFinal;
    this.cancelFinal = null;
    if (cancelFinal !== null) cancelFinal(this.failure);
    if (notify) this.sendCancellation(err, callback);
    else callback(err);
  }
}

module.exports = { FramedSocket, assertTlsChannel };
