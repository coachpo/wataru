'use strict';

const http = require('node:http');
const https = require('node:https');
const tls = require('node:tls');
const { assets, fetchRelease } = require('../policy/source.js');

const hosts = new Set(['api.github.com', 'github.com', 'objects.githubusercontent.com',
  'release-assets.githubusercontent.com']);
const MiB = 1024 * 1024;

function validateURL(value) {
  const url = new URL(value);
  if (!hosts.has(url.hostname) || url.protocol !== 'https:' || url.port || url.username || url.password) {
    throw new Error('规则下载地址不受支持');
  }
}

// CONNECT 只把受信任的发行主机名交给指定入口，不用可能已被接管的本机 DNS。
// TLS 仍由本进程与 GitHub 握手。代理拒绝、断线或证书失败均不允许改走直连。
function tunnel(port, signal, { host }, complete) {
  const target = host + ':443';
  const request = http.request({
    method: 'CONNECT', host: '127.0.0.1', port, path: target, agent: false, signal,
    headers: { Host: target },
  });
  const timer = setTimeout(() => request.destroy(new Error('等待更新代理超时')), 10_000);
  request.once('close', () => clearTimeout(timer));
  request.once('error', complete);
  request.once('connect', (response, socket, head) => {
    if (response.statusCode !== 200 || head.length) {
      socket.destroy();
      complete(new Error('更新代理建链失败'));
      return;
    }
    complete(null, tls.connect({ socket, servername: host, rejectUnauthorized: true }));
  });
  request.end();
}

// 大文件支持分块。分块、重试和原样返回完整文件共用同一预算。
function limitedReader() {
  let remaining = 128 * MiB;
  return async (stream, headers) => {
    const metadata = !headers?.Accept;
    const limit = metadata ? MiB : 64 * MiB;
    const parts = [];
    let length = 0;
    for await (const part of stream) {
      remaining -= part.length;
      length += part.length;
      if (remaining < 0 || length > limit) throw new Error('推荐规则超过下载上限');
      parts.push(part);
    }
    const body = Buffer.concat(parts);
    if (metadata) {
      const release = JSON.parse(body);
      for (const name of assets) {
        const matches = release.assets.filter((entry) => entry.name === name);
        const item = matches[0];
        if (matches.length !== 1 || !Number.isSafeInteger(item.size) || item.size <= 0 ||
            item.size > 64 * MiB || !/^sha256:[0-9a-f]{64}$/.test(item.digest)) {
          throw new Error('推荐规则发行清单无效');
        }
      }
    }
    return body;
  };
}

async function downloadRecommended(version, port, signal) {
  if (!Number.isInteger(port) || port < 1 || port > 65535) throw new Error('更新代理端口无效');
  const agent = new https.Agent({ keepAlive: true, maxSockets: 8 });
  const pending = new AbortController();
  agent.createConnection = (options, complete) => tunnel(port, pending.signal, options, complete);
  try {
    return await fetchRelease(signal, version, { agent, validateURL, readBody: limitedReader() });
  } finally {
    pending.abort();
    agent.destroy();
  }
}

module.exports = { downloadRecommended };
