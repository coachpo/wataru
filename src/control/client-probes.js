'use strict';

// 固定检查到目标接通即有结论，但直接销毁会让出口误报截断，甚至复位健康目标。
// 发送 EOF 后丢弃可能的欢迎语；另一方向不肯结束时，仍受本项原始总期限限制。
function drain(outbound, client, remainingMs) {
  const timer = setTimeout(() => {
    outbound.destroy();
    client.destroy();
  }, remainingMs).unref();
  let pending = 2;
  const closed = () => {
    if (--pending === 0) clearTimeout(timer);
  };
  outbound.once('close', closed);
  client.once('close', closed);
  outbound.resume();
  outbound.end();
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
        function release(remainingMs) {
          if (released) return;
          released = true;
          outbound.off('close', abort);
          signal.removeEventListener('abort', abort);
          check.onStage = () => {};
          if (remainingMs) drain(outbound, client, remainingMs);
          else client.destroy();
        }
        // accept 可能先于 connect，后者失败时调用方尚未拿到 release。
        outbound.once('close', abort);
        signal.addEventListener('abort', abort, { once: true });
        resolve(release);
      });
      outbound.once('close', cancel);
    });
  }

  return { accept, register, get: (client) => bound.get(client) };
}

module.exports = { createProbeRegistry };
