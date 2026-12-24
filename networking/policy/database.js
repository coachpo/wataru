'use strict';

const { randomUUID } = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const { gunzipSync } = require('node:zlib');
const { V6, coalesce, parseRange } = require('./address.js');
const { siteGroup } = require('./domains.js');
const { fetchRelease } = require('./source.js');

const indexes = new WeakMap();
const names = ['cn', 'foreign'];
let bundled;
let cached;

function decodeRanges(text) {
  const ranges = [];
  let previous = -1n;
  for (let at = 0; at < text.length;) {
    const split = text.indexOf('-', at);
    if (split < at) throw new Error('GeoIP 地址范围缺少分隔符');
    let stop = text.indexOf('\n', split + 1);
    if (stop === -1) stop = text.length;
    const start = BigInt('0x' + text.slice(at, split));
    const end = BigInt('0x' + text.slice(split + 1, stop));
    if (start < previous || end <= start || (start < V6 ? end > (1n << 32n) : end > V6 * 2n)) {
      throw new Error('GeoIP 地址范围无效');
    }
    previous = end;
    ranges.push({ start, end });
    at = stop + 1;
  }
  return ranges;
}

function groups(data, convert, lazy = false) {
  const result = new Map();
  function get(name) {
    if (!names.includes(name)) return;
    if (!result.has(name)) result.set(name, convert(data[name], name));
    return result.get(name);
  }
  for (const name of names) {
    if (!Array.isArray(data?.[name]) || !data[name].length) throw new Error('规则库缺少分类：' + name);
    if (!lazy) get(name);
  }
  return { get };
}

function databaseIndex(data, lazy = false) {
  const existing = indexes.get(data);
  if (existing) return existing;
  const { version, format } = data;
  if (typeof version !== 'string' || !version.trim()) throw new Error('缺少规则版本');
  if (format !== undefined) {
    if (format !== 'twinferry.geo/1') throw new Error('未知规则库格式');
    const unpack = (type, decode) => (chunks, name) => {
      const text = gunzipSync(Buffer.from(chunks.join(''), 'base64')).toString('utf8');
      const header = version + ' ' + type + ':' + name + '\n';
      if (!text.startsWith(header) || text.length === header.length) throw new Error('规则库版本或分组不一致');
      return decode(text.slice(header.length));
    };
    return {
      version,
      geosite: groups(data.geosite, unpack('geosite', (text) => siteGroup(text.split('\n'))), lazy),
      geoip: groups(data.geoip, unpack('geoip', decodeRanges), lazy),
    };
  }
  return { version, geosite: groups(data.geosite, siteGroup),
    geoip: groups(data.geoip, (entries) => coalesce(entries.map(parseRange))) };
}

function validated(data, lazy = false) {
  try {
    const index = databaseIndex(typeof data === 'string' ? JSON.parse(data) : data, lazy);
    const handle = Object.freeze({ version: index.version });
    indexes.set(handle, index);
    return handle;
  } catch (error) {
    throw Object.assign(new Error('规则库无效：' + error.message), { code: 'ERR_POLICY_DATABASE', field: 'policy' });
  }
}

function cacheKey(file, stat) {
  return [file, stat.ino, stat.mtimeMs, stat.size].join(':');
}

/** 返回同进程可复用的只读版本句柄。原子替换会改变 inode；旧句柄仍代表完整的旧快照。 */
function readDatabase(file) {
  const stat = file && fs.statSync(file, { throwIfNoEntry: false });
  if (!stat) {
    // 随包快照生成时已经过全量验证；仅命中覆盖规则时无需解压任一地理分组。
    bundled ??= validated(fs.readFileSync(path.join(__dirname, '../../rules/database.json'), 'utf8'), true);
    return bundled;
  }
  const key = cacheKey(file, stat);
  if (cached?.key !== key) cached = { key, handle: validated(fs.readFileSync(file, 'utf8')) };
  return cached.handle;
}

/** 校验全部分类之后才替换同一目录下的文件。读者只会见到更新前或更新后的完整规则。 */
function installDatabase(file, data) {
  const text = typeof data === 'string' ? data : JSON.stringify(data, null, 2) + '\n';
  const handle = validated(text);
  fs.mkdirSync(path.dirname(file), { recursive: true });
  const temp = file + '.' + randomUUID() + '.tmp';
  try {
    fs.writeFileSync(temp, text, { flag: 'wx', flush: true });
    const key = cacheKey(file, fs.statSync(temp));
    fs.renameSync(temp, file);
    cached = { key, handle };
  } catch (error) {
    fs.rmSync(temp, { force: true });
    throw error;
  }
  return handle;
}

async function updateDatabase(file, { signal } = {}) {
  signal?.throwIfAborted();
  const data = await fetchRelease(signal, readDatabase(file).version);
  signal?.throwIfAborted();
  // 下载期间另一次更新可能已经成功。较早的下载不能覆盖已生效的新版本。
  const current = readDatabase(file);
  if (!data || (/^\d{12}$/.test(current.version) && current.version >= data.version)) return current;
  return installDatabase(file, data);
}

module.exports = { databaseIndex, readDatabase, installDatabase, updateDatabase };
