'use strict';

const { encodeTarget, STATUS, STATUS_LABEL } = require('../tunnel/protocol.js');

const KIND = { probe: 0, udp: 1, ip: 2 };
const TUN_FAILURE = 9;
const DNS_FAILURE = 10;
const DEFAULT_MTU = 1280;

function failure(code, message) {
  return Object.assign(new Error(message), { code });
}

function protocolError(message) {
  return failure('ERR_PACKET_PROTOCOL', message);
}

function validMtu(mtu) {
  return Number.isInteger(mtu) && mtu >= DEFAULT_MTU && mtu <= 9000;
}

function encodeRequest({ kind, target, mtu = DEFAULT_MTU }) {
  if (!Object.hasOwn(KIND, kind)) throw protocolError('未知数据报请求');
  const header = Buffer.alloc(3);
  header[0] = KIND[kind];
  if (kind === 'ip') {
    if (!validMtu(mtu)) throw protocolError('IP 隧道 MTU 必须为 1280 至 9000');
    header.writeUInt16BE(mtu, 1);
  }
  if (kind !== 'udp') return header;
  if (!target?.host || !Number.isInteger(target.port) || target.port < 1 || target.port > 65535) {
    throw protocolError('UDP 需要目标主机与端口');
  }
  return Buffer.concat([header, encodeTarget(target.host, target.port)]);
}

async function readRequest(tunnel) {
  const header = await tunnel.readExactly(3);
  const mtu = header.readUInt16BE(1);
  if (header[0] === KIND.ip && validMtu(mtu)) return { kind: 'ip', mtu };
  if (header[0] === KIND.udp && !mtu) return { kind: 'udp', target: await tunnel.readTarget() };
  if (header[0] === KIND.probe && !mtu) return { kind: 'probe' };
  throw protocolError('不支持的数据报请求或 MTU');
}

function encodeResult(status, config, mtu = config.mtu) {
  const result = Buffer.alloc(4);
  result[0] = status;
  result[1] = (config.udp ? KIND.udp : 0) | (config.tunHelper ? KIND.ip : 0);
  if (config.tunHelper) result.writeUInt16BE(mtu, 2);
  return result;
}

function decodeResult(result, { kind, mtu: requested = DEFAULT_MTU }) {
  const [status, mask] = result;
  const mtu = result.readUInt16BE(2);
  const capabilities = { udp: Boolean(mask & KIND.udp), ip: Boolean(mask & KIND.ip) };
  if (mask & ~(KIND.udp | KIND.ip) || (capabilities.ip ? !validMtu(mtu) : mtu !== 0)) {
    throw protocolError('出口返回了非法能力或 MTU');
  }
  if (status === STATUS.COMMAND_NOT_SUPPORTED) {
    const feature = { udp: 'UDP', ip: 'IP 隧道', probe: '能力探测' }[kind];
    throw failure('ERR_TUNNEL_CAPABILITY', `该出口未启用${feature}`);
  }
  if (status === TUN_FAILURE) throw failure('ERR_TUN_DEVICE', '出口虚拟接口未就绪，请检查占用、权限及双栈转发设置');
  if (status === DNS_FAILURE) throw failure('ERR_TARGET_DNS', '出口无法解析 UDP 目标');
  if (status !== STATUS.OK) {
    if (!STATUS_LABEL[status]) throw protocolError('未知数据报应答');
    throw Object.assign(failure('ERR_TARGET', `数据报目标连接失败：${STATUS_LABEL[status]}`), { status });
  }
  if ((kind !== 'probe' && !capabilities[kind]) || (kind === 'ip' && mtu > requested)) {
    throw protocolError('出口应答与请求不匹配');
  }
  return { capabilities, mtu };
}

module.exports = {
  DEFAULT_MTU, TUN_FAILURE, DNS_FAILURE, validMtu, failure, protocolError,
  encodeRequest, readRequest, encodeResult, decodeResult,
};
