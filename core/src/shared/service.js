'use strict';

const net = require('node:net');
const { KEEPALIVE_INITIAL_DELAY_MS } = require('./config.js');
const { log, fail, DROP_LOG_INTERVAL_MS } = require('./log.js');

/** 达到连接上限后被拒的连接按窗口聚合记一行，避免洪峰刷爆日志。 */
function attachDropLog(server, maxConnections = server.maxConnections, onDrop) {
  let dropped = 0;
  let timer = null;
  server.on('drop', () => {
    dropped += 1;
    if (timer !== null) return;
    timer = setTimeout(() => {
      log(`连接数已达上限 ${maxConnections}，${dropped} 个新连接被拒绝`);
      onDrop?.(dropped);
      dropped = 0;
      timer = null;
    }, DROP_LOG_INTERVAL_MS);
    timer.unref();
  });
}

/**
 * 两端共用的监听与生命周期管理：连接上限、被拒日志聚合、启动期/运行期错误分级、信号退出。
 * 每个连接的常驻 error 监听和 ``serve`` 的异常兜底也在这里，两端行为保持一致。
 */
function startService({ host, port, maxConnections, serve, onListening, serverFactory, onDrop, onStartupError = fail }) {
  const connections = new Set();
  const track = (client) => {
    if (connections.has(client)) return;
    client.on('error', () => {});
    connections.add(client);
    client.once('close', () => connections.delete(client));
  };
  const accept = (client) => {
    track(client);
    const trackUpstream = (upstream) => {
      // 双向 END 可早于目标 TCP 的最后一次 drain。此时仍占用一个出口名额。
      client.once('close', () => {
        if (upstream.destroyed) return;
        track(upstream);
        if (maxConnections > 0) {
          server.maxConnections--;
          upstream.once('close', () => { server.maxConnections++; });
        }
      });
    };
    Promise.resolve()
      .then(() => serve(client, trackUpstream))
      .catch((err) => {
        log(`会话异常 ${client.remoteAddress}: ${err.message}`);
        client.destroy();
      });
  };
  const server = serverFactory ? serverFactory(accept) : net.createServer(
    { keepAlive: true, keepAliveInitialDelay: KEEPALIVE_INITIAL_DELAY_MS, allowHalfOpen: true }, accept,
  );
  // TLS 工厂在安全握手后交付 TLSSocket；不要持有被 TLSWrap 接管的原始 socket。
  // 未完成的 TLS 握手由 TLSServer 的 handshakeTimeout 管理；退出进程也会关闭其 fd。

  // Node 的 0 会拒绝全部连接，CLI 配置为 0 时保留未设置的状态。
  if (maxConnections > 0) server.maxConnections = maxConnections;
  attachDropLog(server, maxConnections, onDrop);

  let listening = false; // 已成功监听；用于区分启动期与运行期错误

  server.on('listening', () => {
    listening = true;
    const address = server.address();
    try {
      onListening(address.port, address);
    } catch (err) {
      server.close();
      onStartupError(err.message, err.code);
      return;
    }
    if (process.connected) {
      process.send({ type: 'listening', host, port: address.port, boundAddress: address.address, boundFamily: address.family });
    }
  });

  // 启动失败交给监管者处理。运行中的单次 accept 错误不能中断其他会话。
  server.on('error', (err) => {
    if (!listening) {
      onStartupError(err.code === 'EADDRINUSE' ? `端口 ${port} 已被占用` : err.message, err.code);
      return;
    }
    log(`监听错误 ${err.code || err.message}（已忽略，继续服务）`);
  });

  server.listen(port, host);

  const shutdown = (signal) => {
    log(`收到 ${signal}，正在关闭…`);
    server.close();
    for (const client of connections) client.destroy();
    process.exit(0);
  };
  process.on('SIGINT', () => shutdown('SIGINT'));
  process.on('SIGTERM', () => shutdown('SIGTERM'));
  if (process.env.SIMPLE_TUNNEL_SUPERVISED === '1' && process.send) {
    if (!process.connected) return shutdown('disconnect');
    process.once('disconnect', () => shutdown('disconnect'));
  }

  return server;
}

module.exports = { startService };
