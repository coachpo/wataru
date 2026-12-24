'use strict';

const net = require('node:net');
const { DEFAULT_STALL_TIMEOUT_MS } = require('./config.js');
const { log } = require('./log.js');

const pausedReaders = new WeakSet();
const PAUSED_READ_CHECK_MS = 250;

function isWritable(socket) {
  return !socket.destroyed && !socket.writableEnded;
}

function inputFull(socket) {
  return socket.isPaused() && socket.readableLength >= socket.readableHighWaterMark;
}

/**
 * 停读到达高水位后，读侧可能收不到对端的复位。仅在普通 TCP 写侧空闲时以空写促使
 * 本机交付已有错误，不消费数据、不判断 FIN、不刷新进展期限。HTTP 多个请求共用一个
 * 观察者；只有最先登记的调用方负责提前释放，否则随 socket 收尾。
 */
function watchPausedReads(socket) {
  if (!(socket instanceof net.Socket) || socket.encrypted || !isWritable(socket) ||
      socket.readableEnded || pausedReaders.has(socket)) return;
  pausedReaders.add(socket);
  let timer;
  let pending = false;
  const check = () => {
    if (pending || !socket.writable || socket.writableCorked || socket.writableLength || !inputFull(socket)) return;
    pending = true;
    socket.write(Buffer.alloc(0), (error) => {
      pending = false;
      if (error) socket.destroy(error);
    });
  };
  const update = () => {
    if (socket.isPaused()) {
      timer ??= setInterval(check, PAUSED_READ_CHECK_MS).unref();
    } else {
      clearInterval(timer);
      timer = undefined;
    }
  };
  const release = () => {
    clearInterval(timer);
    socket.off('pause', update);
    socket.off('resume', update);
    socket.off('close', release);
    socket.off('end', release);
    socket.off('finish', release);
    pausedReaders.delete(socket);
  };
  socket.on('pause', update);
  socket.on('resume', update);
  socket.once('close', release);
  socket.once('end', release);
  socket.once('finish', release);
  update();
  return release;
}

/** 仅用于有限的协商数据，连续正文由流的背压机制发送。 */
function writeTo(socket, payload) {
  if (!isWritable(socket)) return;
  socket.write(payload);
}

/** 发送最后一段数据后尽快关闭，避免半开连接占着文件描述符。 */
function endSoon(socket, payload) {
  if (!isWritable(socket)) {
    socket.destroy();
    return;
  }
  const timer = setTimeout(() => socket.destroy(), 2000);
  timer.unref();
  const done = () => {
    clearTimeout(timer);
    socket.destroy();
  };
  socket.once('close', () => clearTimeout(timer));
  if (payload) socket.end(payload, done);
  else socket.end(done);
}

/** TLS 可以先于应用消费完毕关闭，排空和半关闭的期限必须跟随实际的 TCP 端点。 */
function pipeToPeer(source, socket, timeoutMs, abort) {
  if (!(socket instanceof net.Socket) || socket.encrypted) {
    source.pipe(socket);
    return;
  }
  let timer;
  const clear = () => {
    clearTimeout(timer);
    timer = null;
  };
  const wait = (reason) => {
    if (timer || socket.destroyed) return;
    timer = setTimeout(() => {
      const error = Object.assign(new Error(`${reason}（${timeoutMs}ms）`), { code: 'ETIMEDOUT' });
      if (source.destroyed) log(`转发中断 ${socket.remoteAddress}:${socket.remotePort}: ${error.message}`);
      abort(source, socket, error);
      source.destroy(error);
    }, timeoutMs).unref();
  };
  source.on('pause', () => {
    if (socket.writableNeedDrain) wait('TCP 写入背压未解除');
  });
  source.once('end', () => {
    if (!isWritable(socket)) return;
    if (socket.writableLength === 0) {
      socket.end();
      return;
    }
    // 空写的回调排在所有正文之后。未排空前保持可 reset，避免先 end() 再超时
    // destroy() 让 TCP 以普通 FIN 交付截断的前缀。
    wait('TCP 写入未排空');
    socket.write(Buffer.alloc(0), (error) => {
      if (error || !isWritable(socket)) return;
      socket.end();
    });
  });
  socket.on('drain', () => { if (!source.readableEnded) clear(); });
  socket.once('finish', () => {
    clear();
    if (socket.readableEnded) return;
    wait('半关闭后无数据进展');
    socket.on('data', () => timer?.refresh());
    socket.once('end', clear);
  });
  socket.once('close', clear);
  source.pipe(socket, { end: false });
}

/** 正常结束由 pipe 排空，异常关闭清理另一侧。onError 观察转发错误，包括源端已关闭后的排空超时。 */
function relay(a, b, stallTimeoutMs = DEFAULT_STALL_TIMEOUT_MS, onError) {
  watchPausedReads(a);
  watchPausedReads(b);
  const failPeer = (source, peer, err) => {
    // 已关闭的流不再报告错误，TCP reset 也不携带触发复位的原因。
    onError?.(err);
    source.unpipe(peer);
    peer.unpipe(source);
    if (peer.destroyed) {
      // 分帧流可能正等待 TLS close；再次 destroy 仍须能取消该等待。
      peer.destroy(err);
      return;
    }
    if (peer instanceof net.Socket && !peer.encrypted && !peer.writableEnded && typeof peer.resetAndDestroy === 'function') {
      // 普通 destroy(err) 仍可能在 TCP 线上发送 FIN；用 RST 告知应用数据不完整。
      // end() 已请求 shutdown 时不能再 reset；libuv 不支持两者混用。
      try { peer.resetAndDestroy(); }
      catch { peer.destroy(err); }
    } else {
      peer.destroy(err);
    }
  };
  const onClose = (source, peer, hadError) => {
    // 源连接已正常结束，不代表对端已排空最后一次写入或认证结束记录。
    const graceful = !hadError && !source.errored && source.readableEnded && source.writableFinished;
    if (!graceful) peer.destroy();
  };
  a.on('error', (err) => failPeer(a, b, err));
  b.on('error', (err) => failPeer(b, a, err));
  a.on('close', (hadError) => onClose(a, b, hadError));
  b.on('close', (hadError) => onClose(b, a, hadError));
  pipeToPeer(a, b, stallTimeoutMs, failPeer);
  pipeToPeer(b, a, stallTimeoutMs, failPeer);
}

/** 只对尚未请求 shutdown 的普通 TCP 使用 RST。 */
function rejectSocket(socket) {
  if (socket.destroyed) return;
  if (!socket.encrypted && !socket.writableEnded && typeof socket.resetAndDestroy === 'function') socket.resetAndDestroy();
  else socket.destroy();
}

module.exports = { writeTo, endSoon, relay, rejectSocket, inputFull, watchPausedReads };
