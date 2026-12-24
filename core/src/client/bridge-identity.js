'use strict';

const { generateKeyPairSync, randomBytes, sign, X509Certificate } = require('node:crypto');

// Node 26 可读取但不签发 X.509。这里只编码固定的回环叶证书结构（RFC 5280 §4），
// 不接受外部名称、用途或扩展；密钥、SPKI、签名和证书解析均由 node:crypto 完成。
function der(tag, ...fields) {
  const value = Buffer.concat(fields);
  const n = value.length;
  const length = n < 128 ? [n] : n < 256 ? [0x81, n] : [0x82, n >> 8, n & 255];
  return Buffer.concat([Buffer.from([tag, ...length]), value]);
}

const sequence = (...items) => der(0x30, ...items);
const oid = (bytes) => der(0x06, Buffer.from(bytes, 'hex'));
const critical = der(0x01, Buffer.of(0xff));
const ecdsaWithSHA256 = sequence(oid('2a8648ce3d040302'));
const name = sequence(der(0x31, sequence(oid('550403'), der(0x0c, Buffer.from('TwinFerry Loopback')))));
const extensions = der(0xa3, sequence(
  sequence(oid('551d13'), critical, der(0x04, sequence())), // basicConstraints: CA=false
  sequence(oid('551d0f'), critical, der(0x04, der(0x03, Buffer.of(7, 0x80)))), // digitalSignature
  sequence(oid('551d25'), der(0x04, sequence(oid('2b06010505070301')))), // serverAuth
  sequence(oid('551d11'), der(0x04, sequence(der(0x87, Buffer.of(127, 0, 0, 1))))), // iPAddress
));

function time(milliseconds) {
  const date = new Date(milliseconds);
  const stamp = date.toISOString().slice(0, 19).replace(/\D/g, '') + 'Z';
  return date.getUTCFullYear() < 2050 ? der(0x17, Buffer.from(stamp.slice(2))) : der(0x18, Buffer.from(stamp));
}

/** 仅由本代监管者持有；私钥只经父子 IPC 交给入口，绝不随桥配置交给扩展。 */
function createBridgeIdentity() {
  const { publicKey, privateKey } = generateKeyPairSync('ec', { namedCurve: 'prime256v1' });
  const now = Date.now();
  const day = 86_400_000;
  const tbs = sequence(
    der(0xa0, der(0x02, Buffer.of(2))), // X.509 v3
    der(0x02, Buffer.of(1), randomBytes(16)),
    ecdsaWithSHA256, name, sequence(time(now - day), time(now + 365 * day)), name,
    publicKey.export({ type: 'spki', format: 'der' }), extensions,
  );
  const signature = sign('sha256', tbs, privateKey);
  const leaf = new X509Certificate(sequence(tbs, ecdsaWithSHA256, der(0x03, Buffer.of(0), signature)));
  return {
    key: privateKey.export({ type: 'pkcs8', format: 'pem' }),
    cert: leaf.toString(), certificate: leaf.raw.toString('base64'), token: randomBytes(32).toString('base64'),
  };
}

module.exports = { createBridgeIdentity };
