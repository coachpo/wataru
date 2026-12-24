'use strict';

const { X509Certificate } = require('node:crypto');
const { conflicts } = require('../shared/listener.js');
const { loadConfig } = require('../client/main.js');
const { loadToken, loadClientTrust } = require('../shared/config.js');
const { formatTarget, parseFixedTarget, parseAuthority } = require('../shared/address.js');
const { checkHelper } = require('./uu.js');
const { checkCloudflare } = require('./cloudflare.js');
const { isIP } = require('node:net');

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

// 线路携带的身份必须与所属出口一致。助手只接收自己的配置，绝不接收内层身份文件。
async function checkRoutes(config, rulesFile) {
  const { routes, endpointID, selectedRouteID, capture, routePolicy, policy = {}, dnsServers, bypass } = config;
  const { createPolicy, readDatabase } = require('../../../networking/policy');
  const { parseRange } = require('../../../networking/policy/address.js');
  const compiled = createPolicy(policy, readDatabase(rulesFile));
  if ([routePolicy, ...Object.values(config.routePolicies ?? {})].some((value) =>
    !['automatic', 'preferUU', 'preferCloudflare', 'locked'].includes(value))) {
    throw fieldError('routePolicy', '请选择线路策略。');
  }
  if (!['manual', 'system', 'transparent', 'tun'].includes(capture?.mode) ||
      (config.fixedTarget && (capture.mode !== 'manual' || capture.dnsProxy))) {
    throw fieldError('capture', '固定 TCP 映射只支持手动入口。');
  }
  if (capture.mode === 'tun' && !require('../packet/protocol.js').validMtu(capture.mtu)) {
    throw fieldError('mtu', 'MTU 必须为 1280 至 9000。');
  }
  if (dnsServers?.some((address) => !isIP(address))) throw fieldError('dnsServers', '请使用 DNS 服务器 IP。');
  try { bypass?.forEach(parseRange); } catch { throw fieldError('bypass', '排除路由需要 IP 或 CIDR。'); }
  if (capture.mode === 'tun') {
    const { tunnelResolvers } = require('../../../networking/routing');
    const addresses = routes.filter((route) => route.kind === 'tcp' && isIP(route.dialHost))
      .map((route) => route.dialHost.split('%')[0]);
    if (addresses.length !== routes.length && !capture.dnsProxy) {
      throw fieldError('capture', 'TUN 外层线路需要引导解析，请明确启用独立 DNS 代理，避免隧道断线后无法重连。');
    }
    const plan = compiled.routes({ bypass: [...bypass ?? [], ...addresses], tunnelDNS: tunnelResolvers(config) });
    if (plan.unsupported.length) {
      const positions = policy.rules.flatMap((rule, index) =>
        plan.unsupported.includes(rule.id) ? [`${index + 1}（${rule.type}）`] : []);
      throw fieldError('policy', '地址式 TUN 无法表达这些规则，请改用透明代理：' + positions.join('、'));
    }
    if (!plan.included.length) throw fieldError('policy', '没有需要通过 TUN 的目标，请选用手动直连或配置代理网段。');
  }
  const selected = routes.find((r) => r.id === selectedRouteID);
  if (!selected || !endpointID || selected.endpointID !== endpointID || new Set(routes.map((r) => r.id)).size !== routes.length) {
    throw fieldError('routes', '请核对所选出口和线路标识。');
  }
  const identity = (r) => JSON.stringify([r.serverName, r.caFile || null, r.tokenFile]);
  const identities = new Map([[endpointID, identity(config)]]);
  const paths = [];
  for (const route of [selected, ...routes.filter((r) => r !== selected)]) {
    try {
      paths.push(await checkRoute(route, config, identities, identity));
    } catch (error) {
      error.routeID = route.id;
      throw error;
    }
  }
  for (const [index, rule] of (policy.rules ?? []).entries()) {
    if (rule.enabled === false || !(rule.routeID || rule.endpointID)) continue;
    const matches = paths.filter((r) => (!rule.routeID || rule.routeID === r.id) &&
      (!rule.endpointID || rule.endpointID === r.endpointID));
    if (!matches.length || (routePolicy === 'locked' && !matches.includes(paths[0]))) {
      throw fieldError('policy', `规则 ${index + 1} 指定的线路不存在或与锁定线路冲突。`);
    }
  }
  return { routes: paths, endpointID, selectedRouteID, routePolicy, routePolicies: config.routePolicies,
    policy, capture, dnsServers, bypass, fixed: !!config.fixedTarget,
    networkID: config.networkID };
}

async function checkRoute(route, config, identities, identity) {
  const { id, endpointID, kind, dialHost, dialPort, serverName, caFile, tokenFile } = route;
  if (!id || !endpointID || (identities.has(endpointID) && identities.get(endpointID) !== identity(route))) {
    throw fieldError('routes', '同一出口的线路必须使用同一份身份。');
  }
  if (!identities.has(endpointID)) checkIdentity(route);
  identities.set(endpointID, identity(route));
  const path = { id, endpointID, kind, serverName, caFile, tokenFile };
  if (kind === 'uu' && route.uu) {
    path.uu = await checkTransport(route.uu, config.listenPort);
  } else if (kind === 'cloudflare' && route.cloudflare) {
    await checkCloudflare(route.cloudflare);
    path.cloudflare = route.cloudflare;
  } else if (kind === 'tcp' && dialHost && Number.isInteger(dialPort)) {
    if (!parseAuthority(formatTarget({ host: dialHost, port: dialPort }), null)) {
      throw fieldError('dialHost', '转发地址或端口不合法。');
    }
    if (conflicts({ address: config.listenHost, port: config.listenPort }, { host: dialHost, port: dialPort })) {
      throw fieldError('dialPort', '转发端口与本地监听端口冲突。');
    }
    Object.assign(path, { dialHost, dialPort });
  } else throw fieldError('routes', '缺少线路所需的连接参数。');
  return path;
}

/** 返回客户端参数。受管 UU 的拨号端点在启动时才分配，此时另外返回传输所需的配置。 */
async function preflight(config, rulesFile) {
  const { listenHost, listenPort, dialHost, dialPort, tokenFile, caFile, serverName, fixedTarget, uu,
    connectTimeoutMs, heartbeatTimeoutMs, stallTimeoutMs, maxConnections } = config;
  const managed = Array.isArray(config.routes);
  if (!managed && !uu && conflicts({ address: listenHost, port: listenPort }, { host: dialHost, port: dialPort })) {
    throw fieldError('dialPort', '转发端口与本地监听端口冲突。');
  }
  const transport = !managed && uu && await checkTransport(uu, listenPort);
  const server = managed || uu ? [] : ['--server', formatTarget({ host: dialHost, port: dialPort })];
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
    checkCA(loadConfig([...args, ...server], managed || !!uu).ca);
  } catch (error) {
    checkIdentity(config);
    throw error;
  }
  if (managed) return { args, network: await checkRoutes(config, rulesFile) };
  return uu ? { args, uu: transport } : { args: [...args, ...server] };
}

module.exports = { checkIdentity, preflight };
