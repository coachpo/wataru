'use strict';

/**
 * 按需读取的 socket 读取器：按固定字节数读取，握手阶段解析用。
 * 解析完成后调用 release() 摘掉监听器并交还剩余字节，之后 socket 可安全地进入 pipe 或加密隧道。
 */
class SocketReader {
  constructor(socket) {
    this.socket = socket;
    this.chunks = [];
    this.length = 0;
    this.error = socket.errored ?? null;
    this.ended = socket.readableEnded || socket.destroyed;
    this.waiter = null;

    this.onData = (chunk) => {
      this.chunks.push(chunk);
      this.length += chunk.length;
      this.settle();
    };
    this.onError = (err) => {
      this.error = this.error || err;
      this.settle();
    };
    this.onEnd = () => {
      this.ended = true;
      this.settle();
    };

    socket.on('data', this.onData);
    socket.on('error', this.onError);
    socket.on('end', this.onEnd);
    socket.on('close', this.onEnd);
  }

  buffered() {
    return this.chunks.length === 1 ? this.chunks[0] : Buffer.concat(this.chunks, this.length);
  }

  take(n) {
    const all = this.buffered();
    const head = Buffer.from(all.subarray(0, n));
    const tail = all.subarray(n);
    this.chunks = tail.length > 0 ? [Buffer.from(tail)] : [];
    this.length = tail.length;
    return head;
  }

  /** 让协议解析器完整读到用于分流的首字节。 */
  unshift(chunk) {
    this.chunks.unshift(chunk);
    this.length += chunk.length;
  }

  settle() {
    const waiter = this.waiter;
    if (!waiter) return;
    if (this.error) {
      this.waiter = null;
      waiter.reject(this.error);
      return;
    }
    let chunk = null;
    try {
      chunk = waiter.take();
    } catch (err) {
      this.waiter = null;
      waiter.reject(err);
      return;
    }
    if (chunk !== null) {
      this.waiter = null;
      waiter.resolve(chunk);
      return;
    }
    if (this.ended) {
      this.waiter = null;
      waiter.reject(new Error('连接在读取完成前关闭'));
    }
  }

  /** 等待 take() 取到数据；take() 返回 null 表示还需要更多字节。 */
  waitFor(take) {
    if (this.error) return Promise.reject(this.error);
    return new Promise((resolve, reject) => {
      this.waiter = { take, resolve, reject };
      this.settle();
    });
  }

  read(n) {
    return this.waitFor(() => (this.length >= n ? this.take(n) : null));
  }

  /** 摘掉监听器并返回尚未消费的字节；之后这个 socket 可安全地交给别人（pipe / 加密隧道）。 */
  release() {
    this.socket.off('data', this.onData);
    this.socket.off('error', this.onError);
    this.socket.off('end', this.onEnd);
    this.socket.off('close', this.onEnd);
    const leftover = this.chunks;
    this.chunks = [];
    this.length = 0;
    return leftover;
  }
}

module.exports = { SocketReader };
