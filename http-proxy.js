'use strict';

const http = require('node:http');
const { log, endSoon, writeTo, relay, parseAuthority, formatTarget } = require('./util.js');
const { STATUS } = require('./tunnel.js');
const { openTunnel } = require('./client-tunnel.js');

const HTTP_HEAD_MAX_BYTES = 16 * 1024;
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

function failResponse(response, status) {
  if (response.destroyed) return;
  if (response.headersSent) {
    response.destroy();
    return;
  }
  response.writeHead(status, { connection: 'close', 'content-length': '0' });
  response.end();
}

function gatewayStatus(status) {
  return status === STATUS.TTL_EXPIRED ? 504 : 502;
}

/** HTTP 由内置解析器按请求分帧；代理连接的复用不等于复用同一目标隧道。 */
function createHttpProxy(config) {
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
    if (client.destroyed || response.destroyed) {
      tunnel.destroy();
      return;
    }
    client.setTimeout(0);
    const headers = endToEndHeaders(request.headers);
    headers.host = target.authority;
    // IncomingMessage 已解分块；显式重建 framing，GET 等方法也可以有分块正文。
    if (request.headers['transfer-encoding']) headers['transfer-encoding'] = request.headers['transfer-encoding'];
    if (request.headers.trailer) headers.trailer = request.headers.trailer;
    const outgoing = http.request({
      method: request.method,
      path: request.url,
      headers,
      // 首部 16 KiB 限额属于代理请求，不给原本可透传的源站响应添加相同限制。
      maxHeaderSize: Number.MAX_SAFE_INTEGER,
      // 不用 agent:false：它会创建默认 Agent 并忽略此处的隧道连接工厂。
      createConnection: () => tunnel,
    });
    outgoing.maxHeadersCount = 0;
    const cancel = () => {
      outgoing.destroy();
      tunnel.destroy();
    };
    request.once('aborted', cancel);
    request.once('error', cancel);
    response.once('close', cancel);
    outgoing.once('error', () => failResponse(response, 502));
    outgoing.once('response', (upstream) => {
      const responseHeaders = endToEndHeaders(upstream.headers);
      if (upstream.headers['transfer-encoding']) responseHeaders['transfer-encoding'] = upstream.headers['transfer-encoding'];
      if (upstream.headers.trailer) responseHeaders.trailer = upstream.headers.trailer;
      response.writeHead(upstream.statusCode, responseHeaders);
      upstream.once('error', () => response.destroy());
      upstream.once('aborted', () => response.destroy());
      upstream.once('end', () => response.addTrailers(upstream.trailers));
      upstream.pipe(response);
    });
    request.once('end', () => outgoing.addTrailers(request.trailers));
    request.pipe(outgoing);
    log(`隧道 [HTTP] ${peer} → ${formatTarget(target)}`);
  }

  async function connect(request, client, head) {
    // HTTP 解析器已摘下 data 监听；建链等待期间的乐观发送必须留在 socket 缓冲。
    client.pause();
    let target;
    try {
      target = parseTarget(request);
    } catch {
      endSoon(client, 'HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n');
      return;
    }
    const peer = `${client.remoteAddress}:${client.remotePort}`;
    const { tunnel, error } = await openTunnel(config, target, peer, 'HTTP', client);
    if (tunnel === undefined) {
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
  }, (request, response) => {
    forward(request, response).catch((err) => {
      log(`失败 [HTTP]: ${err.message}`);
      failResponse(response, 502);
    });
  });
  server.maxHeadersCount = 0;
  // net 的 allowHalfOpen 不够：HTTP 层也不能在应用 FIN 时结束仍等待隧道的响应。
  server.httpAllowHalfOpen = true;
  server.on('connect', (request, client, head) => {
    connect(request, client, head).catch((err) => {
      log(`失败 [HTTP CONNECT]: ${err.message}`);
      client.destroy();
    });
  });
  server.on('clientError', (err, client) => {
    log(`拒绝 [HTTP]: ${err.message}`);
    endSoon(client, 'HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n');
  });

  return (client, reader) => {
    // 从首字节嗅探切换到 HTTP 解析器时暂停流动，完整交还已读的头和正文。
    client.pause();
    const initial = reader.release();
    for (let i = initial.length - 1; i >= 0; i--) client.unshift(initial[i]);
    server.emit('connection', client);
    client.resume();
  };
}

module.exports = { createHttpProxy };
