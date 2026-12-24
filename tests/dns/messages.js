'use strict';

const resolver = { host: '192.0.2.1', port: 53, protocol: 'udp' };
const database = {
  version: 'test',
  geosite: { cn: ['domestic.test'], foreign: ['overseas.test'] },
  geoip: { cn: ['203.0.113.0/24', '2001:db8:1::/48'], foreign: ['192.0.2.0/24', '2001:db8::/48'] },
};

function query(host = 'target.test', type = 1, id = 321) {
  const header = Buffer.alloc(12);
  header.writeUInt16BE(id);
  header.writeUInt16BE(0x0100, 2);
  header.writeUInt16BE(1, 4);
  const fields = Buffer.alloc(5);
  fields.writeUInt16BE(type, 1);
  fields.writeUInt16BE(1, 3);
  const labels = host === '.' ? [] : host.split('.').map((label) => Buffer.from(String.fromCharCode(label.length) + label));
  return Buffer.concat([header, ...labels, fields]);
}

function rr(type, bytes, ttl = 60) {
  const record = Buffer.alloc(12);
  record.writeUInt16BE(0xc00c);
  record.writeUInt16BE(type, 2);
  record.writeUInt16BE(1, 4);
  record.writeUInt32BE(ttl, 6);
  record.writeUInt16BE(bytes.length, 10);
  return Buffer.concat([record, bytes]);
}

function address(version = 4, suffix = 1, ttl = 60) {
  if (version === 4) return rr(1, Buffer.from([192, 0, 2, suffix]), ttl);
  const ip = Buffer.alloc(16);
  ip.writeUInt32BE(0x20010db8);
  ip[15] = suffix;
  return rr(28, ip, ttl);
}

function response(packet, answers = [address()], authority = [], flags = 0x8180) {
  const reply = Buffer.concat([packet, ...answers, ...authority]);
  reply.writeUInt16BE(flags, 2);
  reply.writeUInt16BE(answers.length, 6);
  reply.writeUInt16BE(authority.length, 8);
  return reply;
}

module.exports = { database, resolver, query, rr, address, response };
