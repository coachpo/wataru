'use strict';

const { createHash } = require('node:crypto');
const https = require('node:https');
const { buffer } = require('node:stream/consumers');
const { gzipSync } = require('node:zlib');
const { V6, prefixRange, subtract } = require('./address.js');

const repository = 'Loyalsoldier/v2ray-rules-dat';
const releases = 'https://api.github.com/repos/' + repository + '/releases/';
const assets = ['direct-list.txt', 'proxy-list.txt', 'geoip.dat'];
const PART = 512 * 1024;
const INITIAL = 64 * 1024;
const CONCURRENCY = 8;
const TRANSIENT = new Set(['ECONNRESET', 'ETIMEDOUT', 'EAI_AGAIN']);

// 只读取 GeoIPList → GeoIP(country_code, cidr*) → CIDR(ip, prefix)。
// 上游格式发生变化时整批拒绝，不让半解析的数据替换上一次的有效索引。
function decodeGeoIP(bytes) {
  let at = 0;
  const cn = [];
  const foreign = [];
  function check(condition) {
    if (!condition) throw new Error('GeoIP 文件无效或版本不受支持');
  }
  function uint(limit) {
    let value = 0;
    for (let shift = 0; shift <= 28; shift += 7) {
      check(at < limit);
      const byte = bytes[at++];
      value += (byte & 127) * (2 ** shift);
      if (byte < 128) return value;
    }
    throw new Error('GeoIP 整数过长');
  }
  function endOf(field, limit) {
    check(at < limit && bytes[at++] === field);
    const end = uint(limit) + at;
    check(end <= limit);
    return end;
  }
  // 每个地区只保留当前前缀，按地址归并后立即合并相邻范围。不在内存中展开上百万条 CIDR。
  const pending = [];
  function advance(item) {
    at = item.at;
    const stop = endOf(0x12, item.end);
    const ipEnd = endOf(0x0a, stop);
    const size = ipEnd - at;
    check(size === 4 || size === 16);
    const key = size === 4 ? BigInt(bytes.readUInt32BE(at))
      : V6 + (bytes.readBigUInt64BE(at) << 64n) + bytes.readBigUInt64BE(at + 8);
    at = ipEnd;
    check(at < stop && bytes[at++] === 0x10);
    const prefix = uint(stop);
    check(at === stop && prefix > 0);
    const next = prefixRange(key, prefix);
    check(next.start === key && next.start >= item.start);
    item.start = next.start;
    item.limit = next.end;
    item.at = at;

    let lo = 0;
    let hi = pending.length;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1;
      if (pending[mid].start > item.start) lo = mid + 1;
      else hi = mid;
    }
    pending.splice(lo, 0, item);
  }
  while (at < bytes.length) {
    const end = endOf(0x0a, bytes.length);
    const nameEnd = endOf(0x0a, end);
    const name = bytes.toString('latin1', at, nameEnd);
    at = nameEnd;
    // 排除 ASN、服务商、PRIVATE 等可能和国家/地区重叠的特殊分组。
    if (!/^[A-Z]{2}$/.test(name)) {
      at = end;
      continue;
    }
    if (at < end) advance({ target: name === 'CN' ? cn : foreign, at, end, start: -1n });
    at = end;
  }
  while (pending.length) {
    const item = pending.pop();
    const { target, start, limit } = item;
    const last = target.at(-1);
    if (!last || start > last.end) target.push({ start, end: limit });
    else if (limit > last.end) last.end = limit;
    if (item.at < item.end) advance(item);
  }
  return { cn, foreign: subtract(foreign, cn) };
}

function siteList(bytes) {
  // 规则语言只有精确/后缀，不执行上游正则表达式，也不把正则当作普通域名。
  return bytes.toString('utf8').trim().split(/\r?\n/).filter((entry) => !entry.startsWith('regexp:'));
}

function releaseVersion(metadata) {
  const version = metadata.tag_name;
  if (typeof version !== 'string' || !/^\d{12}$/.test(version)) throw new Error('规则版本无效');
  return version;
}

function buildRelease(metadata, files) {
  const version = releaseVersion(metadata);
  const digests = {};
  for (const name of assets) {
    const asset = metadata.assets.find((entry) => entry.name === name);
    const data = files[name];
    if (!asset || !data || asset.size !== data.length ||
        asset.digest !== 'sha256:' + createHash('sha256').update(data).digest('hex')) {
      throw new Error('规则完整性校验失败：' + name);
    }
    digests[name] = asset.digest;
  }
  function pack(key, entries) {
    const text = version + ' ' + key + '\n' + entries.join('\n');
    return gzipSync(text).toString('base64').match(/.{1,4096}/g);
  }
  const geosite = {
    cn: pack('geosite:cn', siteList(files['direct-list.txt'])),
    foreign: pack('geosite:foreign', siteList(files['proxy-list.txt'])),
  };
  const geoip = {};
  for (const [name, ranges] of Object.entries(decodeGeoIP(files['geoip.dat']))) {
    geoip[name] = pack('geoip:' + name, ranges.map(({ start, end }) => start.toString(16) + '-' + end.toString(16)));
  }
  return { version, repository, digests, format: 'twinferry.geo/1', geosite, geoip };
}

// 发行件是固定版本的公开静态资源。慢链路上一次 GET 可能超过控制台期限，
// 支持 Range 时只重取中断的分块，最后仍须通过完整文件的大小和摘要检查。
async function download(get, { id, size } = {}) {
  if (!Number.isSafeInteger(id) || !Number.isSafeInteger(size) || size <= 0) throw new Error('缺少规则文件信息');
  let url = releases + 'assets/' + id;
  const headers = { Accept: 'application/octet-stream' };
  if (size <= PART) return (await get(url, headers)).bytes;
  const chunks = [];
  async function part(index) {
    const start = index ? INITIAL + (index - 1) * PART : 0;
    const end = Math.min(index ? start + PART : INITIAL, size) - 1;
    const range = start + '-' + end;
    const { status, contentRange, finalURL, bytes } = await get(url, { ...headers, Range: 'bytes=' + range });
    if (status === 200 && !index) return bytes;
    if (status !== 206 || contentRange !== 'bytes ' + range + '/' + size ||
        bytes.length !== end - start + 1) throw new Error('规则分块不完整');
    // 对同一个发行件复用 GitHub 返回的临时下载地址，不写入磁盘或错误信息。
    if (!index) url = finalURL;
    chunks[index] = bytes;
  }
  const complete = await part(0);
  if (complete) return complete;
  let next = 1;
  const count = Math.ceil((size - INITIAL) / PART) + 1;
  await Promise.all(Array.from({ length: Math.min(count - 1, CONCURRENCY) }, async () => {
    while (next < count) await part(next++);
  }));
  return Buffer.concat(chunks);
}

// 使用内置 HTTPS 解析器，规则下载不依赖无 JIT 运行时禁用的 WebAssembly。
async function request(url, headers, signal, { agent, validateURL, readBody = buffer } = {}) {
  for (let redirects = 0;; redirects++) {
    validateURL?.(url);
    const response = await new Promise((resolve, reject) => {
      const req = https.get(url, { agent, signal, headers: { 'User-Agent': 'TwinFerry', ...headers } }, resolve);
      const timer = setTimeout(() => req.destroy(Object.assign(new Error('等待规则响应超时'), { code: 'ETIMEDOUT' })), 10_000);
      req.once('response', () => clearTimeout(timer));
      req.once('close', () => clearTimeout(timer));
      req.on('error', reject);
    });
    const { statusCode: status, headers: fields } = response;
    if ([301, 302, 303, 307, 308].includes(status) && fields.location) {
      response.destroy();
      const next = URL.parse(fields.location, url);
      if (redirects >= 5 || next?.protocol !== 'https:' || next.username || next.password) {
        throw new Error('规则下载重定向无效');
      }
      url = next.href;
      continue;
    }
    if (status < 200 || status >= 300) {
      response.destroy();
      throw new Error('获取规则失败：HTTP ' + status);
    }
    return { status, contentRange: fields['content-range'], finalURL: url, bytes: await readBody(response, headers) };
  }
}

async function fetchRelease(signal, current, transport) {
  const controller = new AbortController();
  const combined = AbortSignal.any([controller.signal, AbortSignal.timeout(150_000), ...(signal ? [signal] : [])]);
  async function get(url, headers) {
    for (let attempt = 0;; attempt++) {
      try {
        return await request(url, headers, combined, transport);
      } catch (error) {
        combined.throwIfAborted();
        const code = error.code;
        if (!TRANSIENT.has(code) || attempt >= 3) {
          if (!code) throw error;
          throw new Error('获取规则失败：' + code, { cause: error });
        }
      }
    }
  }
  try {
    const metadata = JSON.parse((await get(releases + 'latest')).bytes);
    const version = releaseVersion(metadata);
    if (/^\d{12}$/.test(current) && current >= version) return;
    const files = await Promise.all(assets.map(async (name) => {
      const asset = metadata.assets.find((entry) => entry.name === name);
      return [name, await download(get, asset)];
    }));
    combined.throwIfAborted();
    return buildRelease(metadata, Object.fromEntries(files));
  } finally {
    controller.abort();
  }
}

module.exports = { assets, buildRelease, fetchRelease };
