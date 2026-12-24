'use strict';

const net = require('node:net');
const { ipv6ToString } = require('../../core/src/shared/address.js');

function check(valid) {
  if (!valid) throw Object.assign(new Error('DNS 报文无效或与查询不匹配'), { code: 'ERR_DNS_PACKET' });
}

// 第一条问题前没有可压缩的域名。其他位置只需要定位记录边界，不沿指针展开别名。
function nameEnd(packet, start, labels) {
  let at = start;
  for (;;) {
    const size = packet[at++];
    if (size === 0) return at;
    if (!labels && size >= 0xc0) {
      check(at < packet.length);
      const pointer = ((size & 0x3f) << 8) | packet[at];
      check(pointer >= 12 && pointer < start);
      return at + 1;
    }
    check(size <= 63 && at + size <= packet.length && at + size - start < 255);
    if (labels) {
      const label = packet.toString('latin1', at, at + size);
      check(/^[A-Za-z0-9_*-]+$/.test(label));
      labels.push(label.toLowerCase());
    }
    at += size;
  }
}

function question(packet, response) {
  check(Buffer.isBuffer(packet) && packet.length >= 12 && packet.length <= 65535);
  const flags = packet.readUInt16BE(2);
  check((flags & 0xf800) === (response ? 0x8000 : 0) && packet.readUInt16BE(4) === 1);
  const labels = [];
  const at = nameEnd(packet, 12, labels);
  check(at + 4 <= packet.length);
  return {
    id: packet.readUInt16BE(0), flags, host: labels.join('.') || '.',
    type: packet.readUInt16BE(at), cls: packet.readUInt16BE(at + 2), end: at + 4,
  };
}

function reverseIP(host) {
  if (host.endsWith('.in-addr.arpa')) {
    const address = host.slice(0, -'.in-addr.arpa'.length).split('.').reverse().join('.');
    if (net.isIPv4(address)) return address;
  }
  if (/^(?:[0-9a-f]\.){32}ip6\.arpa$/.test(host)) {
    const digits = host.split('.').slice(0, 32).reverse().join('');
    return ipv6ToString(Buffer.from(digits, 'hex'));
  }
}

function record(packet, start) {
  const at = nameEnd(packet, start);
  const data = at + 10;
  check(data <= packet.length);
  const type = packet.readUInt16BE(at);
  const length = packet.readUInt16BE(at + 8);
  const end = data + length;
  check(end <= packet.length);
  const cls = packet.readUInt16BE(at + 2);
  if (cls === 1) {
    if (type === 1) check(length === 4);
    if (type === 28) check(length === 16);
  }
  return { type, cls, data, end, offset: at + 4, ttl: packet.readUInt32BE(at + 4) };
}

function parseQuery(packet) {
  const query = question(packet, false);
  check(!(query.flags & 0x0200) && !packet.readUInt16BE(6) && !packet.readUInt16BE(8));
  const additional = packet.readUInt16BE(10);
  let at = query.end;
  for (let i = 0; i < additional; i++) {
    const rr = record(packet, at);
    if (rr.type === 41) {
      check(!query.edns && packet[at] === 0);
      query.edns = { size: Math.max(512, rr.cls), do: rr.ttl & 0x8000 };
    }
    at = rr.end;
  }
  check(at === packet.length);
  if (query.type === 12) query.ip = reverseIP(query.host);
  query.cacheable = additional === 0;
  return query;
}

// 出口 TCP DNS 可能返回超过 UDP 请求者声明容量的整包。不裁半条 RR；
// 仅交还问题和 TC 标志，让请求者自行决定是否以 TCP 重查。
function truncated(packet, result, query, opt) {
  const header = Buffer.from(packet.subarray(0, result.end));
  header.writeUInt16BE(result.flags | 0x0200, 2);
  header.fill(0, 6, 12);
  if (!query.edns) return header;
  header.writeUInt16BE(1, 10);
  if (!opt || header.length + opt.length > query.edns.size) {
    opt = Buffer.alloc(11);
    opt.writeUInt16BE(41, 1);
    opt.writeUInt16BE(512, 3);
    opt.writeUInt32BE(query.edns.do, 5);
  }
  return Buffer.concat([header, opt]);
}

/** 校验事务和问题，返回原始或截断的应答，以及可整包复用的秒数和 TTL 位置。 */
function inspectResponse(packet, query, protocol) {
  const result = question(packet, true);
  check(result.id === query.id && result.host === query.host && result.type === query.type && result.cls === query.cls);
  const oversize = protocol === 'udp' && packet.length > Math.min(65507, query.edns?.size ?? 512);
  if (result.flags & 0x0200) return { packet: oversize ? truncated(packet, result, query) : packet };
  const answers = packet.readUInt16BE(6);
  const authority = packet.readUInt16BE(8);
  const additional = packet.readUInt16BE(10);
  const offsets = [];
  let ttl = Infinity;
  let opt;
  let hasAnswer = false;
  let hasSOA = false;
  let at = result.end;
  for (let i = 0; i < answers + authority + additional; i++) {
    const rr = record(packet, at);
    if (rr.type === 41) {
      check(!opt && i >= answers + authority && packet[at] === 0);
      opt = packet.subarray(at, rr.end);
    }
    at = rr.end;
    if (rr.ttl > 0x7fffffff) ttl = 0;
    if (i < answers && (rr.type === query.type || query.type === 255)) hasAnswer = true;
    if (i >= answers && i < answers + authority && rr.type === 6) {
      // RFC 2308：负缓存不得超过 SOA 本身的 TTL 和 SOA.MINIMUM 中的较小值。
      check(nameEnd(packet, nameEnd(packet, rr.data)) + 20 === rr.end);
      rr.ttl = Math.min(rr.ttl, packet.readUInt32BE(rr.end - 4));
      hasSOA = true;
    }
    ttl = Math.min(ttl, rr.ttl);
    offsets.push([rr.offset, rr.ttl]);
  }
  check(at === packet.length);
  if (oversize) return { packet: truncated(packet, result, query, opt) };
  // OPT 的此位置不是 TTL，签名也不能改写；带附加记录的事务原样转交，不保存。
  if (!query.cacheable || additional || !ttl) return { packet };
  const code = result.flags & 15;
  if (code === 2 || code === 5) return { packet, ttl: 1, offsets }; // SERVFAIL / REFUSED，避免连续重查。
  if ((code === 0 && (hasAnswer || hasSOA)) || (code === 3 && hasSOA)) return { packet, ttl, offsets };
  return { packet };
}

module.exports = { parseQuery, inspectResponse };
