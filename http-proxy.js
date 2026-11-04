'use strict';

const http = require('node:http');
const { log, endSoon, writeTo, relay, rejectSocket, parseAuthority, formatTarget } = require('./util.js');
const { STATUS } = require('./tunnel.js');
const { openTunnel, tunnelFailure } = require('./client-tunnel.js');

const HTTP_HEAD_MAX_BYTES = 16 * 1024;
const SAFE_METHODS = new Set(['GET', 'HEAD', 'OPTIONS', 'TRACE']);
const HOP_HEADERS = new Set([
  'connection', 'proxy-connection', 'keep-alive', 'transfer-encoding',
  'te', 'trailer', 'upgrade', 'proxy-authenticate', 'proxy-authorization',
]);

function endToEndHeaders(headers) {
  const removed = new Set(HOP_HEADERS);
  for (const token of String(headers.connection ?? '').split(',')) removed.add(token.trim().toLowerCase());
  return Object.fromEntries(Object.entries(headers).filter(([name]) => !removed.has(name)));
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

/** HTTP 由内置解析器按请求分帧；代理连接的复用不等于复用同一目标隧道。 */
function createHttpProxy(config) {
  const sessions = new WeakMap();

  function sessionFor(client) {
    let session = sessions.get(client);
    if (session) return session;
    session = { pending: new Set(), safe: new Set(), barrier: Promise.resolve(), closing: false };
    sessions.set(client, session);
    client.once('close', () => {
      session.closing = true;
      for (const entry of session.pending) entry.finish();
    });
    return session;
  }

  function failResponse(response, status) {
    if (response.destroyed || response.writableFinished) return;
    const client = response.req.socket;
    sessionFor(client).closing = true;
    if (response.headersSent) {
      // 普通 FIN 会把 HTTP/1.0 的关闭分帧截断伪装成完整响应。
      rejectSocket(client);
      return;
    }
    response.writeHead(status, { connection: 'close', 'content-length': '0' });
    response.req.resume();
    response.end();
  }

  async function forward(request, response) {
    let target;
    try {
      target = parseTarget(request);
    } catch {
      failResponse(response, 400);
      return;
    }
    const client = request.socket;
    const peer = `${client.remoteAddress}:${client.remotePort}`;
    const { tunnel, error } = await openTunnel(config, target, peer, 'HTTP', client);
    if (tunnel === undefined) {
      failResponse(response, gatewayStatus(error));
      return;
    }
    if (client.destroyed || response.destroyed || tunnelFailure(tunnel)) {
      tunnel.destroy();
      if (!client.destroyed && !response.destroyed) failResponse(response, 502);
      return;
    }
    client.setTimeout(0);
    const headers = endToEndHeaders(request.headers);
    headers.host = target.authority;
    // IncomingMessage 已解分块；显式重建 framing，GET 等方法也可以有分块正文。
    if (request.headers['transfer-encoding']) headers['transfer-encoding'] = request.headers['transfer-encoding'];
    if (request.headers.trailer) headers.trailer = request.headers.trailer;
    let outgoing;
    try {
      outgoing = http.request({
        method: request.method,
        path: request.url,
        headers,
        // 请求首部限额不能顺带限制原本可透传的源站响应。
        maxHeaderSize: Number.MAX_SAFE_INTEGER,
        // agent:false 会创建默认 Agent，忽略此处的隧道连接工厂。
        createConnection: () => tunnel,
      });
    } catch (err) {
      tunnel.destroy();
      throw err;
    }
    outgoing.maxHeadersCount = 0;
    let released = false;
    const release = () => {
      if (released) return;
      released = true;
      // 先显式 unpipe，避免目的地稍后 close 时再次暂停正在排空的请求体。
      request.unpipe(outgoing);
      outgoing.destroy();
      tunnel.destroy();
      if (response.writableFinished && !client.destroyed && !request.destroyed) request.resume();
    };
    request.once('aborted', release);
    request.once('error', release);
    response.once('finish', release);
    response.once('close', release);
    outgoing.once('error', () => failResponse(response, 502));
    outgoing.once('response', (upstream) => {
      const abortResponse = () => {
        if (!response.writableFinished) {
          sessionFor(client).closing = true;
          rejectSocket(client);
        }
        release();
      };
      upstream.once('error', abortResponse);
      upstream.once('aborted', abortResponse);
      try {
        const responseHeaders = endToEndHeaders(upstream.headers);
        if (upstream.headers['transfer-encoding']) responseHeaders['transfer-encoding'] = upstream.headers['transfer-encoding'];
        if (upstream.headers.trailer) responseHeaders.trailer = upstream.headers.trailer;
        response.writeHead(upstream.statusCode, responseHeaders);
        upstream.once('end', () => response.addTrailers(upstream.trailers));
        upstream.pipe(response);
      } catch (err) {
        failResponse(response, 502);
        release();
      }
    });
    request.once('end', () => outgoing.addTrailers(request.trailers));
    request.pipe(outgoing);
    log(`隧道 [HTTP] ${peer} → ${formatTarget(target)}`);
  }

  function dispatch(request, response) {
    const client = request.socket;
    const session = sessionFor(client);
    let requestEnded = request.readableEnded;
    let responseEnded = response.writableFinished;
    let settled = false;
    let resolveDone;
    const done = new Promise((resolve) => { resolveDone = resolve; });
    const entry = {
      finish() {
        if (settled) return;
        settled = true;
        session.pending.delete(entry);
        request.off('end', onRequestEnd);
        request.off('aborted', onAbort);
        response.off('finish', onResponseEnd);
        response.off('close', onResponseClose);
        resolveDone();
      },
    };
    const settleIfComplete = () => {
      if (requestEnded && responseEnded) entry.finish();
    };
    const onRequestEnd = () => { requestEnded = true; settleIfComplete(); };
    const onResponseEnd = () => { responseEnded = true; settleIfComplete(); };
    const onAbort = () => {
      session.closing = true;
      rejectSocket(client);
      entry.finish();
    };
    const onResponseClose = () => {
      if (!response.writableFinished || client.destroyed) entry.finish();
      else { responseEnded = true; settleIfComplete(); }
    };
    session.pending.add(entry);
    request.once('end', onRequestEnd);
    request.once('aborted', onAbort);
    response.once('finish', onResponseEnd);
    response.once('close', onResponseClose);

    // 只有全部为 safe 的一组请求可并行；有副作用的方法隔开前后两组。
    const safe = SAFE_METHODS.has(request.method);
    const ready = safe ? session.barrier : Promise.all([session.barrier, ...session.safe]);
    if (safe) {
      session.safe.add(done);
      done.then(() => session.safe.delete(done));
    } else {
      session.safe.clear();
      session.barrier = done;
    }
    ready.then(() => {
      if (session.closing || client.destroyed || request.aborted || response.destroyed) {
        entry.finish();
        return;
      }
      forward(request, response).catch((err) => {
        log(`失败 [HTTP]: ${err.message}`);
        failResponse(response, 502);
      });
    });
  }

  async function connect(request, client, head) {
    // HTTP 解析器已摘下 data 监听；建链等待期间的乐观发送必须留在 socket 缓冲。
    client.pause();
    const session = sessionFor(client);
    // CONNECT 的原始状态行也不能插入尚未结束的普通 HTTP 响应。
    await Promise.all([session.barrier, ...session.safe]);
    if (session.closing || client.destroyed) return;
    let target;
    try {
      target = parseTarget(request);
    } catch {
      endSoon(client, 'HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n');
      return;
    }
    const peer = `${client.remoteAddress}:${client.remotePort}`;
    const { tunnel, error } = await openTunnel(config, target, peer, 'HTTP', client);
    if (tunnel === undefined || client.destroyed || tunnelFailure(tunnel)) {
      tunnel?.destroy();
      const status = gatewayStatus(error);
      endSoon(client, `HTTP/1.1 ${status} ${status === 504 ? 'Gateway Timeout' : 'Bad Gateway'}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n`);
      return;
    }
    client.setTimeout(0);
    writeTo(client, 'HTTP/1.1 200 Connection Established\r\n\r\n');
    if (head.length > 0) writeTo(tunnel, head);
    log(`隧道 [HTTP] ${peer} → ${formatTarget(target)}`);
    relay(tunnel, client);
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
    connect(request, client, head).catch((err) => {
      log(`失败 [HTTP CONNECT]: ${err.message}`);
      rejectSocket(client);
    });
  });
  server.on('clientError', (err, client) => {
    log(`拒绝 [HTTP]: ${err.message}`);
    const session = sessions.get(client);
    if (session?.pending.size) {
      session.closing = true;
      rejectSocket(client);
    } else {
      endSoon(client, 'HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n');
    }
  });

  return (client, reader) => {
    // 从首字节嗅探切换到 HTTP 解析器时暂停流动，完整交还已读的头和正文。
    client.pause();
    sessionFor(client);
    const initial = reader.release();
    for (let i = initial.length - 1; i >= 0; i--) client.unshift(initial[i]);
    server.emit('connection', client);
    client.resume();
  };
}

module.exports = { createHttpProxy };
