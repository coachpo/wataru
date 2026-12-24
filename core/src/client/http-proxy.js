'use strict';

const http = require('node:http');
const { duplexPair } = require('node:stream');
const { parseAuthority, formatTarget } = require('../shared/address.js');
const { DEFAULT_STALL_TIMEOUT_MS } = require('../shared/config.js');
const { log } = require('../shared/log.js');
const { endSoon, writeTo, relay, rejectSocket, watchPausedReads } = require('../shared/relay.js');
const { STATUS } = require('../tunnel/protocol.js');
const { openTunnel, claimTunnel } = require('./open-tunnel.js');

const HTTP_HEAD_MAX_BYTES = 16 * 1024;
const MAX_ACTIVE_REQUESTS = 4;
const SAFE_METHODS = new Set(['GET', 'HEAD', 'OPTIONS', 'TRACE']);
const HOP_HEADERS = new Set([
  'connection', 'proxy-connection', 'keep-alive', 'transfer-encoding',
  'te', 'trailer', 'upgrade', 'proxy-authenticate', 'proxy-authorization',
]);

function forwardHeaders(headers) {
  const removed = new Set(HOP_HEADERS);
  for (const token of String(headers.connection ?? '').split(',')) removed.add(token.trim().toLowerCase());
  const forwarded = Object.fromEntries(Object.entries(headers).filter(([name]) => !removed.has(name)));
  // IncomingMessage 已解分块，重建报文时需要保留分块和尾部声明，GET 也可能有正文。
  if (headers['transfer-encoding']) forwarded['transfer-encoding'] = headers['transfer-encoding'];
  if (headers.trailer) forwarded.trailer = headers.trailer;
  return forwarded;
}

function parseTarget(request) {
  if (request.method === 'CONNECT') {
    const target = parseAuthority(request.url, 443);
    if (target === null) throw new Error('CONNECT 目标不合法');
    return target;
  }
  const url = new URL(request.url);
  if (url.protocol !== 'http:') throw new Error('仅支持 http:// 绝对地址');
  // WHATWG URL 保留 IPv6 方括号；隧道地址编码需要裸 IP，而非带括号的域名。
  const host = url.hostname.startsWith('[') ? url.hostname.slice(1, -1) : url.hostname;
  return { host, port: Number(url.port || 80), authority: url.host };
}

function gatewayStatus(status) {
  return status === STATUS.TTL_EXPIRED ? 504 : 502;
}

// Node 的 HTTP 解析器在响应错误或 EOF 时可直接 destroy() 连接。单项检查独占隧道，
// 让解析器只销毁自己的流，实际隧道仍通过 END 收尾，等待和取消由检查登记器负责。
function probeConnection(tunnel) {
  const [socket, bridge] = duplexPair();
  socket.on('error', () => {});
  bridge.on('error', (err) => socket.destroy(err));
  tunnel.once('close', () => {
    if (tunnel.errored || !tunnel.readableEnded) socket.destroy(tunnel.errored);
  });
  socket.once('close', () => {
    tunnel.unpipe(bridge);
    bridge.destroy();
    if (!tunnel.destroyed) tunnel.resume().end();
  });
  bridge.pipe(tunnel, { end: false });
  tunnel.pipe(bridge);
  return socket;
}

/** 同一代理连接上的每个请求独立选择目标并建立隧道。 */
function createHttpProxy(config) {
  const sessions = new WeakMap();
  const idleMs = config.stallTimeoutMs ?? DEFAULT_STALL_TIMEOUT_MS;

  function attach(client) {
    // 排队中的请求或 CONNECT 会让整个入口停读，即使当前没有正在建链的请求。
    watchPausedReads(client);
    const session = {
      active: new Set(), waiting: [], exclusive: false, closing: false,
      paused: false, upgrade: null, idle: null, receivedHeader: false,
    };
    sessions.set(client, session);
    // 解析器可能同批交付多条请求，也会在上一条正文读完时自动 resume。
    // 仅在已有完整请求头排队时暂停下一批输入，避免截断当前在途的上传。
    const holdQueue = () => {
      if ((session.waiting.length || session.upgrade || session.closing) && !client.isPaused()) {
        session.paused = true;
        client.pause();
      }
    };
    const afterBatch = () => {
      session.idle?.refresh();
      holdQueue();
    };
    client.on('data', afterBatch);
    client.on('resume', holdQueue);
    session.detach = () => {
      client.off('data', afterBatch);
      client.off('resume', holdQueue);
    };
    client.once('close', () => {
      session.closing = true;
      clearTimeout(session.idle);
      session.waiting.length = 0;
      session.upgrade = null;
      // CONNECT 已摘除 HTTP 解析器时，后序响应未必收到 close。
      for (const entry of session.active) entry.finish();
    });
  }

  function beginRequest(client) {
    client.setTimeout(0);
    const session = sessions.get(client);
    session.receivedHeader = true;
    clearTimeout(session.idle);
    session.idle = null;
    return session;
  }

  function failResponse(response, status) {
    if (response.destroyed || response.writableFinished) return;
    const client = response.req.socket;
    sessions.get(client).closing = true;
    if (response.headersSent) {
      // 普通 FIN 会把 HTTP/1.0 的关闭分帧截断伪装成完整响应。
      rejectSocket(client);
      return;
    }
    response.writeHead(status, { connection: 'close', 'content-length': '0' });
    response.req.resume();
    response.end();
  }

  async function forward(entry) {
    const { request, response, progress } = entry;
    let target;
    try {
      target = parseTarget(request);
    } catch {
      config.metrics?.reject(request.socket, 'HTTP', 'ERR_HTTP_TARGET');
      failResponse(response, 400);
      return;
    }
    const client = request.socket;
    const peer = `${client.remoteAddress}:${client.remotePort}`;
    entry.route = `${peer} → ${formatTarget(target)}`;
    const result = await openTunnel(config, target, peer, 'HTTP', client);
    const tunnel = claimTunnel(result, client, response);
    if (!tunnel) {
      if (!client.destroyed && !response.destroyed) failResponse(response, gatewayStatus(result.error));
      return;
    }
    entry.trace = result.trace;
    const headers = forwardHeaders(request.headers);
    headers.host = target.authority;
    const connection = entry.trace?.isProbe ? probeConnection(tunnel) : tunnel;
    let outgoing;
    try {
      outgoing = http.request({
        method: request.method,
        path: request.url,
        headers,
        // 请求首部限额不适用于源站响应。
        maxHeaderSize: Number.MAX_SAFE_INTEGER,
        // agent:false 会创建默认 Agent，忽略此处的隧道连接工厂。
        createConnection: () => connection,
      });
    } catch (err) {
      connection.destroy();
      throw err;
    }
    outgoing.maxHeadersCount = 0;
    entry.release = () => {
      if (entry.released) return;
      entry.released = true;
      // 先显式 unpipe，避免目的地稍后 close 时再次暂停正在排空的请求体。
      request.unpipe(outgoing);
      tunnel.off('data', progress);
      outgoing.off('drain', progress);
      outgoing.destroy();
      connection.destroy();
      if (response.writableEnded && !client.destroyed && !request.destroyed) request.resume();
    };
    const fail = (code = 'ERR_INCOMPLETE_RESPONSE') => {
      if (entry.released) return;
      entry.trace?.responseFailed(code);
      failResponse(response, 502);
      entry.release();
    };
    entry.watch();
    // HTTP 解析器接手后再监听应用字节，既计入拆包响应头，也不把隧道心跳算作进展。
    outgoing.once('socket', () => {
      if (!entry.released) tunnel.on('data', progress);
    });
    outgoing.on('drain', progress);
    outgoing.once('error', () => fail());
    outgoing.once('response', (upstream) => sendResponse(entry, upstream, fail));
    request.once('end', () => {
      if (!entry.released) outgoing.addTrailers(request.trailers);
    });
    request.pipe(outgoing);
    log(`隧道 [HTTP] ${entry.route}`);
  }

  function sendResponse(entry, upstream, fail) {
    const { response } = entry;
    upstream.once('error', () => fail());
    upstream.once('aborted', fail);
    try {
      response.writeHead(upstream.statusCode, forwardHeaders(upstream.headers));
    } catch {
      fail();
      return;
    }
    // CONNECT 会让 Node 摘掉普通 HTTP 的 socket drain 转发。
    // 写满后由该块的写回调唤醒源站读取。
    upstream.on('data', (chunk) => {
      if (entry.released) return;
      const ready = response.write(chunk, (err) => {
        if (entry.released) return;
        if (err) return fail('ABORT_ERR');
        entry.progress();
        if (!ready) {
          entry.blocked = false;
          upstream.resume();
        }
      });
      if (!ready) {
        entry.blocked = true;
        upstream.pause();
      }
    });
    upstream.once('end', () => {
      if (entry.released) return;
      response.addTrailers(upstream.trailers);
      response.end();
    });
  }

  function start(entry, session) {
    const { request, response } = entry;
    const client = request.socket;
    let timer;
    let requestEnded = request.readableEnded;
    let responseEnded = response.writableFinished;
    const onAbort = () => {
      session.closing = true;
      rejectSocket(client);
      entry.finish();
    };
    const onRequestEnd = () => {
      requestEnded = true;
      entry.progress();
      if (responseEnded) entry.finish();
    };
    const onResponseEnd = () => {
      responseEnded = true;
      entry.progress();
      entry.release?.();
      if (requestEnded) entry.finish();
    };
    const onResponseClose = () => {
      if (!response.writableFinished) onAbort();
    };
    const expire = () => {
      // 尚未分配 socket 的后序响应若已收齐或正在等待前序写入，由前序请求控制停顿。
      if (!responseEnded && !response.socket && (response.writableEnded || entry.blocked)) {
        entry.progress();
        return;
      }
      log(`失败 [HTTP] ${entry.route}: 请求无进展（${idleMs}ms）`);
      entry.trace?.responseFailed('ETIMEDOUT');
      if (response.headersSent) onAbort();
      else {
        failResponse(response, 504);
        entry.release();
      }
    };
    entry.progress = () => timer?.refresh();
    entry.watch = () => {
      timer = setTimeout(expire, idleMs);
      request.on('data', entry.progress);
    };
    entry.finish = () => {
      if (!session.active.delete(entry)) return;
      // 请求方可能直接断开（含 HTTP 解析器已摘除的场景）。提前完整响应后排空上传不算取消。
      if (!entry.released && !response.writableFinished) entry.trace?.responseFailed('ABORT_ERR');
      clearTimeout(timer);
      timer = null;
      request.off('data', entry.progress);
      request.off('end', onRequestEnd);
      request.off('aborted', onAbort);
      response.off('finish', onResponseEnd);
      response.off('close', onResponseClose);
      entry.release?.();
      entry.trace?.requestFinished?.();
      session.exclusive = false;
      advance(client, session);
    };
    request.once('end', onRequestEnd);
    request.once('aborted', onAbort);
    response.once('finish', onResponseEnd);
    response.once('close', onResponseClose);
    forward(entry).catch((err) => {
      log(`失败 [HTTP]: ${err.message}`);
      entry.trace?.responseFailed('ERR_INCOMPLETE_RESPONSE');
      failResponse(response, 502);
      entry.release?.();
    });
  }

  function advance(client, session) {
    if (client.destroyed || client.writableEnded || session.closing) return;
    // 仅连续的安全方法可以并行。非安全方法独占，响应完成且请求体排空才让位。
    while (session.waiting.length && !session.exclusive && session.active.size < MAX_ACTIVE_REQUESTS) {
      const entry = session.waiting[0];
      if (!entry.safe && session.active.size) break;
      session.waiting.shift();
      session.active.add(entry);
      session.exclusive = !entry.safe;
      start(entry, session);
      if (session.closing) return;
    }
    if (session.waiting.length) return;
    if (session.upgrade) {
      if (!session.active.size) {
        session.detach();
        session.upgrade();
        session.upgrade = null;
      }
      return;
    }
    if (session.paused) {
      session.paused = false;
      client.resume();
    }
    if (!session.active.size) session.idle = setTimeout(() => client.destroy(), idleMs);
  }

  function dispatch(request, response) {
    const session = beginRequest(request.socket);
    if (session.closing) return;
    session.waiting.push({ request, response, safe: SAFE_METHODS.has(request.method) });
    advance(request.socket, session);
  }

  async function connect(request, client, head) {
    let target;
    try {
      target = parseTarget(request);
    } catch {
      config.metrics?.reject(client, 'CONNECT', 'ERR_HTTP_TARGET');
      endSoon(client, 'HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n');
      return;
    }
    const peer = `${client.remoteAddress}:${client.remotePort}`;
    const result = await openTunnel(config, target, peer, 'CONNECT', client);
    const tunnel = claimTunnel(result, client);
    if (!tunnel) {
      const status = gatewayStatus(result.error);
      endSoon(client, `HTTP/1.1 ${status} ${status === 504 ? 'Gateway Timeout' : 'Bad Gateway'}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n`);
      return;
    }
    writeTo(client, 'HTTP/1.1 200 Connection Established\r\n\r\n');
    if (head.length > 0) writeTo(tunnel, head);
    log(`隧道 [CONNECT] ${peer} → ${formatTarget(target)}`);
    relay(tunnel, client, config.stallTimeoutMs, result.trace?.relayFailed);
  }

  const server = http.createServer({
    maxHeaderSize: HTTP_HEAD_MAX_BYTES,
    requestTimeout: 0,
    headersTimeout: 0,
    keepAliveTimeout: 0,
  }, dispatch);
  server.maxHeadersCount = 0;
  // net 的 allowHalfOpen 不够：HTTP 层也不能在应用 FIN 时结束仍等待隧道的响应。
  server.httpAllowHalfOpen = true;
  server.on('connect', (request, client, head) => {
    // CONNECT 只能接在所有普通响应之后，等候时保留同批和随后到达的乐观发送。
    client.pause();
    const session = beginRequest(client);
    session.upgrade = () => {
      connect(request, client, head).catch((err) => {
        log(`失败 [HTTP CONNECT]: ${err.message}`);
        rejectSocket(client);
      });
    };
    advance(client, session);
  });
  server.on('clientError', (err, client) => {
    const session = sessions.get(client);
    // 首部尚未收全的连接还没有业务请求承接错误。在途请求由 close 收尾，复用空闲期的复位不是新的拒绝。
    if (client.errored === err) {
      if (!session?.receivedHeader) config.metrics?.reject(client, 'HTTP', err.code ?? 'ERR_HTTP_REQUEST');
      log(`中断 [HTTP]: ${err.message}`);
      client.destroy();
      return;
    }
    config.metrics?.reject(client, 'HTTP', err.code ?? 'ERR_HTTP_REQUEST');
    log(`拒绝 [HTTP]: ${err.message}`);
    if (session?.active.size) {
      session.closing = true;
      rejectSocket(client);
    } else {
      endSoon(client, 'HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n');
    }
  });

  return (client, reader) => {
    // 从首字节嗅探切换到 HTTP 解析器时暂停流动，完整交还已读的头和正文。
    client.pause();
    const initial = reader.release();
    for (let i = initial.length - 1; i >= 0; i--) client.unshift(initial[i]);
    server.emit('connection', client);
    attach(client);
    client.resume();
  };
}

module.exports = { createHttpProxy };
