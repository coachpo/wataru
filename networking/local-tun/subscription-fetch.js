'use strict';

// 只接收用户确认的一条地址。不给命令行、环境、日志或后续重定向暴露原订阅 URL。
const dns = require('node:dns/promises');
const http = require('node:http');
const https = require('node:https');
const tls = require('node:tls');
const { isIP } = require('node:net');
const { V6, parseIP, parseRange, contains, coalesce } = require('../policy/address.js');

const MAX = 8 * 1024 * 1024;
const blocked = coalesce([
  '0.0.0.0/8', '10.0.0.0/8', '100.64.0.0/10', '127.0.0.0/8', '169.254.0.0/16',
  '172.16.0.0/12', '192.0.0.0/24', '192.0.2.0/24', '192.88.99.0/24', '192.168.0.0/16',
  '198.18.0.0/15', '198.51.100.0/24', '203.0.113.0/24', '224.0.0.0/3',
  '2001::/23', '2001:db8::/32', '2002::/16', '3fff::/20',
].map(parseRange));
const global6 = [parseRange('2000::/3')];

class SubscriptionError extends Error {}

function reject(message) { throw new SubscriptionError(message); }

function safeAddress(address) {
  const ip = parseIP(address);
  return ip !== undefined && !address.includes('%') && !contains(blocked, ip) &&
    (ip < V6 || contains(global6, ip));
}

function target(value, base) {
  if (typeof value !== 'string' || Buffer.byteLength(value) > 4096 ||
      /[\x00-\x20\x7f\\#]/.test(value)) reject('订阅地址无效。');
  const url = URL.parse(value, base);
  if (!url || url.protocol !== 'https:' || url.port || url.username || url.password ||
      (base && url.origin !== base.origin)) {
    reject('仅支持无登录信息的 HTTPS 标准端口，且不允许跨站重定向。');
  }
  const host = url.hostname.replace(/^\[|\]$/g, '');
  if (isIP(host)) {
    if (!safeAddress(host)) reject('订阅地址不是公网地址。');
  } else if (host.length > 253 || !host.includes('.') ||
             !host.split('.').every((s) => /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/i.test(s)) ||
             /\.(?:localhost|local|internal|localdomain|home\.arpa)$/i.test(host)) {
    reject('请使用完整的公网主机名。');
  }
  return url;
}

function direct(url, { signal, lookup, get }, headers) {
  return new Promise((resolve, fail) => {
    const req = get(url, {
      signal, agent: false, rejectUnauthorized: true, maxHeaderSize: 16384,
      headers,
      // 验证和实际拨号必须使用同一次解析的结果，不能先检查后再由 HTTP 客户端自行解析。
      lookup(host, options, callback) {
        lookup(host, { all: true }).then((addresses) => {
          if (!addresses.length || addresses.some(({ address }) => !safeAddress(address))) {
            reject('订阅域名未解析到安全的公网地址。');
          }
          if (options.all) callback(null, addresses);
          else callback(null, addresses[0].address, addresses[0].family);
        }).catch(callback);
      },
    }, resolve);
    req.once('error', fail);
  });
}

// CONNECT 的请求行只含已核对的 IP 和 443。地址校验后不再让代理对不可信域名做第二次解析。
async function tunnel(url, address, { port, signal, secure }, headers) {
  const endpoint = (isIP(address) === 6 ? '[' + address + ']' : address) + ':443';
  const socket = await new Promise((resolve, fail) => {
    const request = http.request({
      method: 'CONNECT', host: '127.0.0.1', port, agent: false, signal,
      path: endpoint, headers: { Host: endpoint }, maxHeaderSize: 16384,
    });
    request.once('error', fail);
    request.once('connect', (response, sock, head) => {
      if (response.statusCode !== 200 || head.length) {
        sock.destroy();
        return fail(new SubscriptionError('所选代理未能建立 HTTPS 隧道，未改为直连。'));
      }
      resolve(sock);
    });
    request.end();
  });
  const host = url.hostname.replace(/^\[|\]$/g, '');
  const agent = new https.Agent({ keepAlive: false });
  agent.createConnection = () => secure({
    socket, host, servername: isIP(host) ? undefined : host, rejectUnauthorized: true,
    checkServerIdentity: (_, cert) => tls.checkServerIdentity(host, cert),
  });
  try {
    return await new Promise((resolve, fail) => {
      https.get(url, { signal, agent, headers, maxHeaderSize: 16384 }, resolve).once('error', fail);
    });
  } catch (error) {
    socket.destroy();
    throw error;
  }
}

async function readBody(res, limit) {
  if (res.statusCode !== 200 || res.headers['content-range']) reject('服务器没有返回完整文件。');
  if (res.headers['content-encoding'] && res.headers['content-encoding'] !== 'identity') {
    reject('服务器应直接返回原始文件。');
  }
  const tooBig = limit === MAX ? '订阅超过 8 MiB。' : '加密 DNS 应答过大。';
  if (Number(res.headers['content-length']) > limit) reject(tooBig);
  const chunks = [];
  let size = 0;
  for await (const chunk of res) {
    size += chunk.length;
    if (size > limit) reject(tooBig);
    chunks.push(chunk);
  }
  if (!res.complete || !size) reject('响应为空或下载不完整。');
  return Buffer.concat(chunks, size);
}

// 仅在明确选择此解析器和下载入口后使用。固定 IP 引导，问题只含主机名，禁止重定向。
async function resolvePublic(host, options) {
  if (isIP(host)) return host;
  const addresses = [];
  for (const [type, code] of [['A', 1], ['AAAA', 28]]) {
    const url = new URL('https://cloudflare-dns.com/dns-query');
    url.searchParams.set('name', host);
    url.searchParams.set('type', type);
    const res = await tunnel(url, '1.1.1.1', options, { Accept: 'application/dns-json', 'Accept-Encoding': 'identity' });
    try {
      const body = JSON.parse(await readBody(res, 65536));
      const question = body.Question?.[0];
      if (body.Status !== 0 || body.TC || body.Question?.length !== 1 || question?.type !== code ||
          question.name?.toLowerCase().replace(/\.$/, '') !== host) reject('加密 DNS 应答与问题不符。');
      for (const answer of body.Answer ?? []) {
        if (answer.type !== 1 && answer.type !== 28) continue;
        if (answer.type !== code || isIP(answer.data) !== (code === 1 ? 4 : 6) || !safeAddress(answer.data)) {
          reject('订阅域名未解析到安全的公网地址。');
        }
        addresses.push(answer.data);
      }
    } finally { res.destroy(); }
  }
  if (!addresses.length) reject('加密 DNS 没有返回可用的订阅地址。');
  return addresses[0];
}

function validators(etag, lastModified) {
  const result = {};
  if (typeof etag === 'string' && /^(?:W\/)?"[\x21\x23-\x7e]{0,256}"$/.test(etag)) result.etag = etag;
  if (typeof lastModified === 'string' && lastModified.length === 29 &&
      new Date(lastModified).toUTCString() === lastModified) result.lastModified = lastModified;
  return result;
}

async function download(value, {
  lookup = dns.lookup, get = https.get, secure = tls.connect, signal = AbortSignal.timeout(20000),
  port, resolver, cache,
} = {}) {
  try {
    if (port !== undefined || resolver !== undefined) {
      if (resolver !== 'cloudflare' || !Number.isInteger(port) || port < 1 || port > 65535) {
        reject('请先确认下载入口和加密 DNS。');
      }
    }
    const options = { lookup, get, secure, port, signal };
    const stored = validators(cache?.etag, cache?.lastModified);
    let url = target(value);
    for (let redirects = 0;; redirects++) {
      const requestHeaders = { 'Accept-Encoding': 'identity' };
      if (!redirects && stored.etag) requestHeaders['If-None-Match'] = stored.etag;
      if (!redirects && stored.lastModified) requestHeaders['If-Modified-Since'] = stored.lastModified;
      const res = port === undefined ? await direct(url, options, requestHeaders) :
        await tunnel(url, await resolvePublic(url.hostname.replace(/^\[|\]$/g, ''), options), options, requestHeaders);
      const { statusCode, headers } = res;
      try {
        if ([301, 302, 303, 307, 308].includes(statusCode)) {
          if (redirects >= 2 || !headers.location) reject('订阅重定向次数过多或目的地无效。');
          url = target(headers.location, url);
          continue;
        }
        if (statusCode === 304 && !redirects && (stored.etag || stored.lastModified)) {
          return { notModified: true, cache: stored };
        }
        const data = await readBody(res, MAX);
        // 不把另一个路径的验证器交给原地址，也不保存服务器不允许缓存的响应头。
        const next = redirects || /\bno-store\b/i.test(headers['cache-control']) ||
          headers.vary === '*' ? {} : validators(headers.etag, headers['last-modified']);
        return { data, cache: next };
      } finally {
        res.destroy();
      }
    }
  } catch (error) {
    if (error instanceof SubscriptionError) throw error;
    if (signal.aborted) reject('下载超时。');
    reject(port === undefined ? '下载失败，请检查网络和服务器证书。' : '代理下载失败，请检查所选入口、加密 DNS 与证书。未改为直连。');
  }
}

async function main() {
  const input = [];
  let size = 0;
  for await (const chunk of process.stdin) {
    size += chunk.length;
    if (size > 16384) reject('订阅地址过长。');
    input.push(chunk);
  }
  const { url, port, resolver, cache } = JSON.parse(Buffer.concat(input));
  const result = await download(url, { port, resolver, cache });
  return { ...result, data: result.data?.toString('base64') };
}

if (require.main === module) {
  main().catch((error) => ({ error: error instanceof SubscriptionError ? error.message : '订阅请求无效。' }))
    .then((result) => process.stdout.write(JSON.stringify(result)));
}

module.exports = { download };
