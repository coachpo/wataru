'use strict';

const net = require('node:net');
const { KEEPALIVE_INITIAL_DELAY_MS } = require('./config.js');

/**
 * 连接一个 TCP 目标，超时后销毁并抛出带 code='ETIMEDOUT' 的错误。
 * 失败的 errno 由调用方用 protocol.js 的 mapConnectError 转成状态码。
 */
function dial({ host, port, timeoutMs, lookup, signal }) {
  return new Promise((resolve, reject) => {
    const abortError = () => signal.reason ?? Object.assign(new Error('连接已取消'), { code: 'ABORT_ERR' });
    if (signal?.aborted) {
      reject(abortError());
      return;
    }

    let socket;
    let lookupController;
    let resolving = false;
    try {
      socket = net.connect({
        host,
        port,
        keepAlive: true,
        keepAliveInitialDelay: KEEPALIVE_INITIAL_DELAY_MS,
        lookup: lookup && ((hostname, options, callback) => {
          // 共享解析器使用第四个参数解除单次等待，其他查询仍能继续。
          lookupController = new AbortController();
          resolving = true;
          return lookup(hostname, options, (...args) => {
            resolving = false;
            callback(...args);
          }, lookupController.signal);
        }),
        // 对端 FIN 只关闭它那一半：不自动 end 我们的写侧，否则后续写入会变成 EPIPE 销毁。
        allowHalfOpen: true,
      });
    } catch (err) {
      lookupController?.abort();
      reject(err);
      return;
    }

    // 常驻 error 监听：socket 的异步错误（对端 RST、EPIPE 等）不能变成未捕获异常。
    socket.on('error', () => {});

    const cleanup = () => {
      clearTimeout(timer);
      socket.off('connect', onConnect);
      socket.off('error', onError);
      signal?.removeEventListener('abort', onAbort);
    };
    const onConnect = () => {
      cleanup();
      socket.setNoDelay(true);
      resolve(socket);
    };
    const onError = (err) => {
      cleanup();
      socket.destroy();
      lookupController?.abort();
      reject(err);
    };
    const onAbort = () => onError(abortError());

    const timer = setTimeout(() => {
      const err = new Error(`${host}:${port} 连接超时（${timeoutMs}ms）`);
      err.code = 'ETIMEDOUT';
      if (resolving) err.stage = 'DNS';
      onError(err);
    }, timeoutMs);

    socket.once('connect', onConnect);
    socket.once('error', onError);
    signal?.addEventListener('abort', onAbort, { once: true });
    // 自定义 lookup 可能在 net.connect 返回前同步取消。
    if (signal?.aborted) onAbort();
  });
}

module.exports = { dial };
