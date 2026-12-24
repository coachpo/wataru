'use strict';

const { X509Certificate } = require('node:crypto');
const { conflicts } = require('../shared/listener.js');
const { loadConfig } = require('../client/main.js');
const { loadToken, loadClientTrust } = require('../shared/config.js');
const { formatTarget, parseFixedTarget } = require('../shared/address.js');
const { checkHelper } = require('./uu.js');

function fieldError(field, message) {
  return Object.assign(new Error(message), { code: 'ERR_CONFIG', field });
}

function checkCA(bytes) {
  if (!bytes) return;
  // 用单字节文本配对边界（含 UTF-8 BOM），以免漏掉证书束中途或末尾截断的证书。
  // 每段都从上一张证书结束处交给 OpenSSL，保留前缀、缩进和行尾的原始字节。
  const text = bytes.toString('latin1');
  const boundary = /^(?:\xef\xbb\xbf)?[ \t]*-----(BEGIN|END) (?:X509 |TRUSTED )?CERTIFICATE-----[^\n]*(?:\n|$)/gm;
  const invalid = () => fieldError('caFile', '请选择 PEM 格式的信任证书。');
  let start = 0;
  let expected = 'BEGIN';
  for (const match of text.matchAll(boundary)) {
    if (match[1] !== expected) throw invalid();
    if (expected === 'BEGIN') {
      expected = 'END';
      continue;
    }
    const end = match.index + match[0].length;
    new X509Certificate(bytes.subarray(start, end));
    start = end;
    expected = 'BEGIN';
  }
  if (!start || expected === 'END') throw invalid();
}

function checkIdentity({ tokenFile, caFile, serverName }) {
  try {
    loadToken({ tokenFile });
  } catch {
    throw fieldError('tokenFile', '客户端凭据不可读或格式不正确，请重新选择。');
  }
  try {
    checkCA(loadClientTrust({ caFile, servername: serverName }, {}).ca);
  } catch (error) {
    if (error.field === 'serverName') throw fieldError('serverName', error.message);
    throw fieldError('caFile', '无法读取信任证书，请检查 PEM 文件。');
  }
}

async function checkTransport({ helper, stateDir, deviceID, exitHost, exitPort }, listenPort) {
  if (typeof deviceID !== 'string' || !deviceID.trim()) throw fieldError('device', '请选择 UU 设备。');
  const target = formatTarget({ host: exitHost, port: exitPort });
  try {
    parseFixedTarget(target);
  } catch {
    throw fieldError('exitHost', '出口端点不正确，请填写 Linux 设备上隧道服务的主机和端口。');
  }
  await checkHelper({ helper, stateDir });
  return { helper, stateDir, deviceID, target, listenPort };
}

/** 返回客户端参数。受管 UU 的拨号端点在启动时才分配，此时另外返回传输所需的配置。 */
async function preflight(config) {
  const { listenHost, listenPort, dialHost, dialPort, tokenFile, caFile, serverName, fixedTarget, uu,
    connectTimeoutMs, heartbeatTimeoutMs, stallTimeoutMs, maxConnections } = config;
  if (!uu && conflicts({ address: listenHost, port: listenPort }, { host: dialHost, port: dialPort })) {
    throw fieldError('dialPort', '转发端口与本地监听端口冲突。');
  }
  const transport = uu && await checkTransport(uu, listenPort);
  const server = ['--server', uu ? '127.0.0.1:1' : formatTarget({ host: dialHost, port: dialPort })];
  const args = [
    '--host', listenHost, '--port', String(listenPort),
    '--server-name', serverName, '--token-file', tokenFile,
    '--connect-timeout', String(connectTimeoutMs), '--heartbeat-timeout', String(heartbeatTimeoutMs),
    '--stall-timeout', String(stallTimeoutMs), '--max-connections', String(maxConnections),
  ];
  if (caFile) args.push('--ca-file', caFile);
  if (fixedTarget != null) {
    if (typeof fixedTarget !== 'string' || !fixedTarget) throw fieldError('fixedTarget', '请填写固定 TCP 目标。');
    args.push('--target', fixedTarget);
  }
  try {
    checkCA(loadConfig([...args, ...server]).ca);
  } catch (error) {
    checkIdentity(config);
    throw error;
  }
  return uu ? { args, uu: transport } : { args: [...args, ...server] };
}

module.exports = { checkIdentity, preflight };
