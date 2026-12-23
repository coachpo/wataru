'use strict';

// connect 和 accept 的先后顺序不固定。两端都登记后才允许检查写入首字节；
// 取消或本地接入上限拒绝时，不能把迟到的检查当成业务连接。
function createProbeRegistry() {
  const incoming = new Map();
  const waiting = new Map();
  const bound = new WeakMap();

  function accept(client) {
    const key = [client.remoteAddress, client.remotePort, client.localAddress, client.localPort].join('|');
    const resolve = waiting.get(key);
    if (resolve) {
      resolve(client);
      return;
    }
    incoming.set(key, client);
    client.once('close', () => {
      if (incoming.get(key) === client) incoming.delete(key);
    });
  }

  async function register(outbound, { signal, onStage }) {
    signal.throwIfAborted();
    const key = [outbound.localAddress, outbound.localPort, outbound.remoteAddress, outbound.remotePort].join('|');
    const client = incoming.get(key) ?? await new Promise((resolve, reject) => {
      const clear = () => {
        waiting.delete(key);
        outbound.off('close', cancel);
        signal.removeEventListener('abort', cancel);
      };
      const cancel = () => {
        clear();
        reject(signal.reason ?? Object.assign(new Error('本地代理未接入检查连接'), { code: 'ECONNRESET' }));
      };
      if (outbound.destroyed) return cancel();
      waiting.set(key, (socket) => {
        clear();
        resolve(socket);
      });
      outbound.once('close', cancel);
      signal.addEventListener('abort', cancel, { once: true });
    });
    incoming.delete(key);
    const check = { onStage };
    bound.set(client, check);
    return () => {
      check.onStage = () => {};
      client.destroy();
    };
  }

  return { accept, register, get: (client) => bound.get(client) };
}

module.exports = { createProbeRegistry };
