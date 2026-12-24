'use strict';

const fs = require('node:fs');
const { isIP } = require('node:net');
const { join, resolve, isAbsolute } = require('node:path');
const { parseArgs } = require('node:util');
const { domainToASCII } = require('node:url');
const { once } = require('node:events');
const { randomBytes, randomUUID, X509Certificate } = require('node:crypto');
const { execFileSync } = require('node:child_process');
const { loadConfig } = require('../core/src/server/main.js');
const { loadClientTrust } = require('../core/src/shared/config.js');
const { parsePort, parseNonNegativeInt } = require('../core/src/shared/cli.js');
const { DEFAULT_MTU, validMtu } = require('../core/src/packet/protocol.js');
const { createTlsServer, dialTls } = require('../core/src/tunnel/tls-transport.js');

const root = resolve(__dirname, '..');
const configDir = join(process.env.XDG_CONFIG_HOME, 'twinferry');
const state = join(process.env.XDG_STATE_HOME, 'twinferry');
const configFile = join(configDir, 'config.json');
const bin = (name) => join(root, 'bin', name);
const paths = (name) => ({
  cert: join(name, 'server-chain.pem'), key: join(name, 'server-key.pem'),
  token: join(name, 'client.token'), ca: join(name, 'ca.pem'),
});
const defaults = {
  name: 'exit.twinferry.test', identity: join(configDir, 'identity'),
  host: '127.0.0.1', port: 57723, udp: false, tun: false, mtu: DEFAULT_MTU, uu: false,
};
const advanced = ['connect-timeout', 'heartbeat-timeout', 'stall-timeout', 'max-connections', 'dns-ttl'];
const options = Object.fromEntries([
  ...['name', 'identity', 'host', 'port', 'allow-target', 'mtu', 'uu-config', 'cloudflare-token', ...advanced]
    .map((key) => [key, { type: 'string' }]),
  ...['uu', 'cloudflare', 'udp', 'tun'].map((key) => [key, { type: 'boolean' }]),
]);

function readSettings(optional = false) {
  if (optional && !fs.existsSync(configFile)) return;
  if (!fs.existsSync(configFile)) throw new Error('请先运行 twinferry setup');
  const config = JSON.parse(fs.readFileSync(configFile, 'utf8'));
  for (const key of Object.keys(config)) {
    if (!Object.hasOwn(options, key)) throw new Error('未知配置项：' + key);
    const type = ['port', 'mtu'].includes(key) ? 'number' : options[key].type;
    if (typeof config[key] !== type) throw new Error('配置项类型不正确：' + key);
  }
  for (const key of Object.keys(defaults)) {
    if (config[key] === undefined) throw new Error('配置缺失：' + key);
  }
  return config;
}

function enabled(config, role) {
  return role === 'server' || Boolean(config[role]);
}

function serverArgs(c) {
  const { cert, key, token } = paths(c.identity);
  const args = ['--host', c.host, '--port', String(c.port),
    '--cert-file', cert, '--key-file', key, '--token-file', token];
  for (const key of ['allow-target', ...advanced]) {
    if (c[key] !== undefined) args.push('--' + key, c[key]);
  }
  if (c.udp) args.push('--udp', '1');
  if (c.tun) args.push('--tun-helper', bin('twinferry-tun'), '--mtu', String(c.mtu));
  return args;
}

function uuArgs(config, command) {
  return config['uu-config'] ? [command, '--config', config['uu-config']] : [command];
}

function environment(role) {
  const { PATH, LANG, TERM, HOME, XDG_STATE_HOME } = process.env;
  if (role === 'uu') return { PATH, LANG, TERM, HOME, XDG_STATE_HOME };
  if (role === 'cloudflare') return { PATH, LANG, HOME: join(state, 'cloudflare') };
  return { PATH, LANG, SIMPLE_TUNNEL_SUPERVISED: '1' };
}

function checkName(name) {
  if (isIP(name) && !name.includes('%')) return;
  const label = /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/i;
  if (name.length > 253 || name.split('.').some((part) => !label.test(part)) ||
      domainToASCII(name) !== name.toLowerCase()) {
    throw new Error('--name 需要有效的证书 DNS 名或 IP，国际化域名请使用 Punycode');
  }
}

// 仅凭证书和私钥匹配不能证明分给客户端的 CA 能验证这条链。使用与客户端相同的
// TLS 策略，在回环临时端口完成一次握手；不监听业务端口、不发送 AUTH 或 OPEN。
async function checkTrust(config, cert, key, caFile) {
  const trust = loadClientTrust({ caFile, servername: config.name }, {});
  const server = createTlsServer({ cert, key, handshakeTimeout: 5000 }, (socket) => socket.destroy());
  const host = '127.0.0.1';
  server.listen(0, host);
  await once(server, 'listening');
  try {
    const socket = await dialTls({ host, port: server.address().port, ...trust, timeoutMs: 5000 });
    socket.destroy();
  } catch (error) {
    if (error.code === 'ERR_TLS_CERT_ALTNAME_INVALID') {
      throw new Error('证书身份不符，请用 --name 指定证书的 DNS 名或 IP');
    }
    throw new Error('客户端 TLS 信任校验失败：' + (error.code ?? error.message));
  } finally {
    await new Promise((resolve) => server.close(resolve));
  }
}

async function check(config, role) {
  if (role === 'server') {
    checkName(config.name);
    if (!isIP(config.host) || !parsePort(config.port, '监听端口')) throw new Error('请指定监听 IP 和非零端口');
    if (!isAbsolute(config.identity)) throw new Error('请指定绝对身份目录');
    if (!validMtu(config.mtu)) throw new Error('MTU 应为 1280 到 9000');
    const { cert, key } = loadConfig(serverArgs(config));
    const { ca, token } = paths(config.identity);
    const caFile = fs.existsSync(ca) ? ca : undefined;
    await checkTrust(config, cert, key, caFile);
    const leaf = new X509Certificate(cert);
    return {
      address: config.host, port: config.port, serverName: config.name, expires: leaf.validToDate,
      tokenFile: token, caFile,
      fingerprint: leaf.fingerprint256, udp: config.udp, tun: config.tun, mtu: config.tun ? config.mtu : undefined,
    };
  }
  if (role === 'uu') {
    fs.accessSync(bin('uu-host'), fs.constants.X_OK);
    return JSON.parse(execFileSync(bin('uu-host'), uuArgs(config, 'check-config'), { env: environment('uu') }));
  }
  fs.accessSync(bin('cloudflared'), fs.constants.X_OK);
  const token = config['cloudflare-token'];
  if (!token || !isAbsolute(token)) throw new Error('需要 --cloudflare-token FILE');
  fs.accessSync(token, fs.constants.R_OK);
  const info = fs.statSync(token);
  if (!info.isFile() || !info.size) throw new Error('Cloudflare 连接器令牌文件为空或不是普通文件');
  const { token: clientToken, key } = paths(config.identity);
  for (const secret of [clientToken, key]) {
    const identity = fs.statSync(secret);
    if (identity.dev === info.dev && identity.ino === info.ino) {
      throw new Error('连接器不能使用隧道客户端凭据或出口私钥');
    }
  }
  return { tokenFile: token, readable: true };
}

async function setup(args) {
  if (![state, configDir].every(isAbsolute)) throw new Error('XDG 目录必须是绝对路径');
  const { values } = parseArgs({
    options: { ...options, unrestricted: { type: 'boolean' }, 'new-identity': { type: 'boolean' } },
    args, allowNegative: true,
  });
  const { 'new-identity': renew, unrestricted, ...edits } = values;
  const previous = readSettings(true);
  const config = { ...defaults, ...previous, ...edits };
  for (const key of ['identity', 'uu-config', 'cloudflare-token']) {
    if (values[key] !== undefined) config[key] = resolve(values[key]);
  }
  if (values['uu-config']) config.uu = values.uu ?? true;
  if (values['cloudflare-token']) config.cloudflare = values.cloudflare ?? true;
  if (unrestricted && values['allow-target'] !== undefined) throw new Error('不能同时限制和解除目标限制');
  if (unrestricted) delete config['allow-target'];
  if (renew && values.identity !== undefined) throw new Error('--identity 与 --new-identity 不能同时使用');
  if (renew) config.identity = join(configDir, 'identity-' + randomUUID());
  if (values.port !== undefined) config.port = parsePort(values.port, '监听端口');
  if (values.mtu !== undefined) config.mtu = parseNonNegativeInt(values.mtu, 'MTU');
  checkName(config.name);

  fs.mkdirSync(configDir, { recursive: true, mode: 0o700 });
  const stage = fs.mkdtempSync(join(configDir, '.setup-'));
  // 旧配置的路径失效时不能静默换一套身份；首次生成也不得覆盖同名文件。
  const fresh = renew || (!previous && values.identity === undefined && !fs.existsSync(config.identity));
  try {
    let identity = config.identity;
    if (fresh) {
      identity = join(stage, 'identity');
      fs.mkdirSync(identity, { mode: 0o700 });
      execFileSync(join(root, 'lib', 'twinferry-identity'), [config.name], { cwd: identity, env: {} });
      fs.writeFileSync(paths(identity).token, randomBytes(32).toString('base64url') + '\n',
        { flag: 'wx', mode: 0o600 });
    }
    const pending = { ...config, identity };
    const verified = await check(pending, 'server');
    for (const role of ['uu', 'cloudflare']) {
      if (enabled(config, role)) await check(pending, role);
    }
    const candidate = join(stage, 'config.json');
    fs.writeFileSync(candidate, JSON.stringify(config, null, 2) + '\n', { mode: 0o600 });
    if (fresh) fs.renameSync(identity, config.identity);
    fs.renameSync(candidate, configFile);
    const { ca, token } = paths(config.identity);
    return {
      configFile, ...verified, tokenFile: token, caFile: verified.caFile && ca,
      uu: config.uu, cloudflare: Boolean(config.cloudflare),
      previousIdentity: renew ? previous?.identity : undefined,
    };
  } finally {
    fs.rmSync(stage, { recursive: true, force: true });
  }
}

module.exports = {
  root, bin, state, configFile, paths, readSettings, setup, enabled, check, serverArgs, uuArgs, environment,
};
