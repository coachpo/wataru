'use strict';

const { X509Certificate } = require('node:crypto');
const { conflicts } = require('../shared/listener.js');
const { loadConfig } = require('../client/main.js');
const { loadToken, loadClientTrust } = require('../shared/config.js');
const { formatTarget } = require('../shared/address.js');

function fieldError(field, message) {
  return Object.assign(new Error(message), { code: 'ERR_CONFIG', field });
}

function checkCA(bytes) {
  if (!bytes) return;
  // OpenSSL 配置信任集合时可能直接忽略无法解析的 PEM，表单要能立即指出错误文件。
  const certs = bytes.toString('ascii').match(/-----BEGIN CERTIFICATE-----[\s\S]*?-----END CERTIFICATE-----/g);
  if (!certs) throw fieldError('caFile', '请选择 PEM 格式的信任证书。');
  for (const cert of certs) new X509Certificate(cert);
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

function preflight(config) {
  const { listenHost, listenPort, dialHost, dialPort, tokenFile, caFile, serverName, fixedTarget,
    connectTimeoutMs, heartbeatTimeoutMs, stallTimeoutMs, maxConnections } = config;
  if (conflicts({ address: listenHost, port: listenPort }, { host: dialHost, port: dialPort })) {
    throw fieldError('dialPort', '转发端口与本地监听端口冲突。');
  }
  const args = [
    '--host', listenHost, '--port', String(listenPort),
    '--server', formatTarget({ host: dialHost, port: dialPort }),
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
    checkCA(loadConfig(args).ca);
  } catch (error) {
    checkIdentity(config);
    throw error;
  }
  return args;
}

module.exports = { checkIdentity, preflight };
