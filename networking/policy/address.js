'use strict';

const net = require('node:net');
const { ipv6ToString } = require('../../core/src/shared/address.js');

// 两族使用互不相邻的整数空间；所有范围都是左闭右开。mapped IPv6 是同一个 IPv4 目标。
const V6 = 1n << 128n;
const MAPPED = 0xffffn << 32n;

function ipv4(address) {
  return address.split('.').reduce((n, octet) => (n << 8n) | BigInt(octet), 0n);
}

function parseIP(address) {
  if (net.isIPv4(address)) return ipv4(address);
  if (!net.isIPv6(address)) return;
  const text = address.split('%', 1)[0].replace(/[0-9.]+$/, (part) => {
    if (!part.includes('.')) return part;
    const tail = ipv4(part);
    return (tail >> 16n).toString(16) + ':' + (tail & 0xffffn).toString(16);
  });
  const [head, tail] = text.split('::').map((part) => part ? part.split(':') : []);
  const groups = head.concat(Array(8 - head.length - (tail?.length ?? 0)).fill('0'), tail ?? []);
  const n = BigInt('0x' + groups.map((group) => group.padStart(4, '0')).join(''));
  return n >> 32n === 0xffffn ? n - MAPPED : V6 + n;
}

function formatIP(n) {
  if (n < V6) return [24n, 16n, 8n, 0n].map((shift) => (n >> shift) & 255n).join('.');
  return ipv6ToString(Buffer.from((n - V6).toString(16).padStart(32, '0'), 'hex'));
}

function prefixRange(key, length) {
  const bits = key >= V6 ? 128 : 32;
  if (length < 0 || length > bits) throw new RangeError('网段前缀长度无效');
  const size = 1n << BigInt(bits - length);
  const start = key & -size;
  return { start, end: start + size };
}

function parseRange(text) {
  if (typeof text !== 'string' || text.includes('%')) throw new Error('需要 IP 或 CIDR');
  const [address, length, ...extra] = text.split('/');
  const key = parseIP(address);
  if (key === undefined || extra.length) throw new Error('IP 或 CIDR 格式错误');
  if (length === undefined) return { start: key, end: key + 1n };
  if (!/^(0|[1-9]\d{0,2})$/.test(length)) throw new Error('CIDR 前缀格式错误');
  const mapped = key < V6 && net.isIPv6(address);
  return prefixRange(key, Number(length) - (mapped ? 96 : 0));
}

function coalesce(ranges) {
  const merged = [];
  for (const { start, end } of ranges.toSorted((a, b) => a.start < b.start ? -1 : a.start > b.start ? 1 : 0)) {
    const last = merged.at(-1);
    if (!last || start > last.end) merged.push({ start, end });
    else if (end > last.end) last.end = end;
  }
  return merged;
}

function contains(ranges, key) {
  if (key === undefined) return false;
  let low = 0;
  let high = ranges.length;
  while (low < high) {
    const mid = (low + high) >>> 1;
    if (ranges[mid].start > key) high = mid;
    else if (ranges[mid].end <= key) low = mid + 1;
    else return true;
  }
  return false;
}

function subtract(ranges, removed) {
  if (!removed.length || !ranges.length) return ranges;
  const result = [];
  let i = 0;
  for (const range of ranges) {
    let { start, end } = range;
    while (i < removed.length && removed[i].end <= start) i++;
    while (i < removed.length && removed[i].start < end) {
      if (removed[i].start > start) result.push({ start, end: removed[i].start });
      start = removed[i].end;
      if (start >= end) break;
      i++;
    }
    if (start < end) result.push(start === range.start ? range : { start, end });
  }
  return result;
}

function overlaps(a, b) {
  let i = 0;
  let j = 0;
  while (i < a.length && j < b.length) {
    if (a[i].end <= b[j].start) i++;
    else if (b[j].end <= a[i].start) j++;
    else return true;
  }
  return false;
}

// 每步取起点允许且不越过终点的最大对齐块。先做集合差，再输出路由，
// 避免依赖系统对重叠 included/excluded 前缀的解析次序。
function cidrs(ranges) {
  const result = [];
  for (let { start, end } of ranges) {
    const bits = start >= V6 ? 128 : 32;
    while (start < end) {
      let size = (start & -start) || (1n << 32n);
      while (start + size > end) size >>= 1n;
      result.push(formatIP(start) + '/' + (bits + 1 - size.toString(2).length));
      start += size;
    }
  }
  return result;
}

module.exports = { V6, parseIP, formatIP, prefixRange, parseRange, coalesce, contains, overlaps, subtract, cidrs };
