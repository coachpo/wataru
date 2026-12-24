'use strict';

// 本地 socket 关闭时隧道可能仍在等待双向 END 和 TLS 关闭。排空只影响资源回收，
// 不改变已校验的响应，也不把固定目标的欢迎语计入业务。
async function drain(socket, client, tunnel, signal, remainingMs) {
  const streams = [socket, client, tunnel];
  const destroy = () => streams.forEach((stream) => stream.destroy());
  const timer = setTimeout(destroy, remainingMs).unref();
  signal.addEventListener('abort', destroy, { once: true });
  try {
    const closed = streams.map((stream) => stream.closed || new Promise((resolve) => stream.once('close', resolve)));
    if (!socket.destroyed) socket.resume().end();
    await Promise.all(closed);
  } finally {
    clearTimeout(timer);
    signal.removeEventListener('abort', destroy);
  }
}

// 检查端在 connect 前已绑定源端口。accept 不必等首字节或 connect 回调，也不会阻塞普通业务。
function createProbeRegistry() {
  const waiting = new Map();
  const bound = new WeakMap();

  function accept(client) {
    if (!waiting.size) return;
    const key = [client.remoteAddress, client.remotePort, client.localAddress, client.localPort].join('|');
    waiting.get(key)?.(client);
  }

  function register(outbound, { host, port, signal, onStage }) {
    const key = [outbound.localAddress, outbound.localPort, host, port].join('|');
    return new Promise((resolve, reject) => {
      const cancel = () => {
        waiting.delete(key);
        reject(signal.reason ?? Object.assign(new Error('本地监听未接入检查连接'), { code: 'ECONNRESET' }));
      };
      waiting.set(key, (client) => {
        waiting.delete(key);
        outbound.off('close', cancel);
        if (outbound.destroyed || signal.aborted) {
          client.destroy();
          return cancel();
        }
        const check = { onStage };
        bound.set(client, check);
        const abort = () => release();
        let released = false;
        function release({ socket, remainingMs } = {}) {
          if (released) return;
          released = true;
          outbound.off('close', abort);
          signal.removeEventListener('abort', abort);
          check.onStage = () => {};
          // 是否需要排空取决于实际交接。目标 TLS 或 HTTP 解析失败时，出口仍可能占用名额。
          if (socket && check.tunnel) return drain(socket, client, check.tunnel, signal, remainingMs);
          socket?.destroy();
          client.destroy();
          check.tunnel?.destroy();
        }
        // accept 可能先于 connect，后者失败时调用方尚未拿到 release。
        if (outbound.connecting) {
          outbound.once('close', abort);
          outbound.once('connect', () => outbound.off('close', abort));
        }
        signal.addEventListener('abort', abort, { once: true });
        resolve(release);
      });
      outbound.once('close', cancel);
    });
  }

  return { accept, register, get: (client) => bound.get(client) };
}

module.exports = { createProbeRegistry };
