'use strict';

const { createHash } = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const { gunzipSync } = require('node:zlib');
const { createPolicy, installDatabase } = require('../policy');
const { assets } = require('../policy/source.js');
const { matchesSuffix, siteGroup } = require('../policy/domains.js');
const { downloadRecommended } = require('./recommended-source.js');

const bundled = path.join(__dirname, '../../rules/database.json');
const source = 'Loyalsoldier/v2ray-rules-dat';
const url = 'https://api.github.com/repos/' + source + '/releases/latest';
const fileLimit = 32 * 1024 * 1024;
const smart = { mode: 'smart', unknownAction: 'proxy' };

// 接管域名由本地预设和用户选择确定；更新分类库不得扩大系统 DNS 作用范围。
const ai = ['openai.com', 'chatgpt.com', 'oaiusercontent.com', 'oaistatic.com',
  'anthropic.com', 'claude.ai', 'claude.com', 'generativelanguage.googleapis.com',
  'gemini.google.com', 'ai.google.dev', 'aistudio.google.com', 'perplexity.ai'];
const ads = ['doubleclick.net', 'googleadservices.com', 'googlesyndication.com',
  'adservice.google.com', 'ads.yahoo.com', 'ads.twitter.com', 'adsystem.com', 'adsrvr.org'];
const development = ['github.com', 'github.io', 'githubusercontent.com', 'githubassets.com',
  'ghcr.io', 'docker.com', 'docker.io'];
const media = ['google.com', 'googleapis.com', 'googleusercontent.com', 'gstatic.com',
  'googlevideo.com', 'youtube.com', 'youtube-nocookie.com', 'youtu.be', 'ytimg.com'];
// 仅显式大陆域名，不能从 Apple 应用或 CDN 地址推断其他服务也应直连。
const appleCN = ['apple.com.cn', 'apple.cn', 'icloud.com.cn'];
const sites = [...development, ...media, ...appleCN, ...ai, ...ads,
  'reddit.com', 'wikipedia.org', 'stackoverflow.com', 'bilibili.com', 'baidu.com', 'taobao.com', 'zhihu.com'];
const domains = sites.filter((item) => !sites.some((other) => other !== item && matchesSuffix(item, other)));
const stableSites = siteGroup(ai);
const adSites = siteGroup(ads);
const developerSites = siteGroup(development);
const mediaSites = siteGroup(media);
const mainlandApple = siteGroup(appleCN);

function digest(bytes) {
  return createHash('sha256').update(bytes).digest('hex');
}

function stamp(file) {
  if (!path.isAbsolute(file) || path.basename(file) !== 'recommended.json') throw new Error('推荐规则路径无效');
  const stat = fs.lstatSync(file, { throwIfNoEntry: false });
  if (!stat) return 'bundled';
  if (!stat.isFile() || stat.size > fileLimit) throw new Error('推荐规则文件无效');
  return [stat.dev, stat.ino, stat.mtimeMs, stat.size].join(':');
}

function decode(bytes, packaged) {
  const { snapshotDigest, ...data } = JSON.parse(bytes);
  if (data.repository !== source || data.format !== 'twinferry.geo/1' || !/^\d{12}$/.test(data.version) ||
      !assets.every((name) => /^sha256:[0-9a-f]{64}$/.test(data.digests?.[name])) ||
      (!packaged && snapshotDigest !== digest(JSON.stringify(data)))) {
    throw new Error('推荐规则摘要或版本无效');
  }
  return data;
}

let builtIn;
function snapshot(file) {
  if (!builtIn) {
    const bytes = fs.readFileSync(bundled);
    builtIn = { bytes, data: decode(bytes, true), bundled: true };
  }
  if (stamp(file) === 'bundled') return builtIn;
  const bytes = fs.readFileSync(file);
  const data = decode(bytes, false);
  return data.version > builtIn.data.version ? { bytes, data, bundled: false } : builtIn;
}

function ruleCount(data) {
  // 计数是规范化后的域名条目和地址区间，不是原始 CIDR 规模。
  let count = 0;
  for (const kind of ['geosite', 'geoip']) {
    for (const name of ['cn', 'foreign']) {
      const packed = Buffer.from(data[kind][name].join(''), 'base64');
      const rows = gunzipSync(packed, { maxOutputLength: 64 * 1024 * 1024 });
      for (let i = 0; i < rows.length; i++) if (rows[i] === 10) count++;
    }
  }
  return count;
}

function save(file, data) {
  const next = { ...data, snapshotDigest: digest(JSON.stringify(data)) };
  if (Buffer.byteLength(JSON.stringify(next, null, 2)) + 1 > fileLimit) throw new Error('推荐规则文件过大');
  // 先按读取端的上限核对，installDatabase 校验全部分类后原子替换。
  ruleCount(next);
  installDatabase(file, next);
}

function match(id, destination) {
  return { destination, ruleID: 'recommended:' + id, sourceID: 'recommended', reason: 'recommended' };
}

function createRecommended({ recommended }, groups) {
  if (!recommended?.enabled) return;
  const { proxy, stable, path: file, blockAds } = recommended;
  if (recommended.enabled !== true || (blockAds !== undefined && typeof blockAds !== 'boolean') ||
      [proxy, stable].some((id) => !id || id === 'direct' || id === 'reject')) {
    throw new Error('推荐代理和稳定出口必须绑定代理入口或策略组');
  }
  groups.validate(proxy);
  groups.validate(stable);
  let generation = stamp(file);
  let policy = createPolicy(smart, snapshot(file).data);
  return {
    choose({ host }) {
      // 只在新连接上换表；若读取中断或文件损坏，仍使用上一份完整索引。
      try {
        const next = stamp(file);
        if (next !== 'bundled' && next !== generation) {
          generation = next;
          policy = createPolicy(smart, snapshot(file).data);
        }
      } catch { /* 不能把读取失败当作未命中，尤其不能落到外层默认直连。 */ }
      if (blockAds && adSites.has(host)) return match('ads', 'reject');
      if (stableSites.has(host)) return match('stable', stable);
      if (developerSites.has(host)) return match('development', proxy);
      if (mediaSites.has(host)) return match('media', proxy);
      if (mainlandApple.has(host)) return match('apple-cn', 'direct');
      const { action } = policy.decide({ host });
      return match(action, action === 'direct' ? 'direct' : proxy);
    },
  };
}

async function manage({ action, path: file, port }, signal) {
  const baseline = stamp(file);
  if (action === 'restore') {
    // 即使缓存已损坏，也只从包内规则恢复；不读取或覆盖用户的自定义订阅。
    const data = decode(fs.readFileSync(bundled), true);
    save(file, data);
  } else if (action === 'update') {
    const current = snapshot(file);
    const data = await downloadRecommended(current.data.version, port, signal);
    signal?.throwIfAborted();
    if (baseline !== stamp(file)) throw new Error('推荐规则已更改，请重新检查');
    if (data) save(file, data);
  } else if (action !== 'status') {
    throw new Error('未知推荐规则操作');
  }
  const current = snapshot(file);
  const { data, bytes } = current;
  const count = ruleCount(data);
  createPolicy(smart, data);
  return { ok: true, source, url, version: data.version, digest: digest(bytes), count,
    bundled: current.bundled, domains };
}

async function main() {
  process.umask(0o077);
  let body = '';
  for await (const chunk of process.stdin.setEncoding('utf8')) {
    body += chunk;
    if (body.length > 16384) throw new Error('请求过长');
  }
  const request = JSON.parse(body);
  const result = await manage(request);
  process.stdout.write(JSON.stringify(result) + '\n');
}

if (require.main === module) main().catch(() => {
  process.stdout.write(JSON.stringify({ ok: false, error: '无法读取或更新推荐规则，请检查更新线路和快照。' }) + '\n');
});

module.exports = { createRecommended, manage };
