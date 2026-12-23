'use strict';

const { isLoopbackHost, parseAuthority } = require('../shared/address.js');
const { parseArgv } = require('../shared/cli.js');
const {
  HANDSHAKE_TIMEOUT_MS, assertSupportedRuntime, loadCommonConfig, loadToken, loadClientTrust,
} = require('../shared/config.js');
const { log, fail, installProcessGuards } = require('../shared/log.js');
const { startService } = require('../shared/service.js');
const { SocketReader } = require('../shared/socket-reader.js');
const { createHttpProxy } = require('./http-proxy.js');
const { SOCKS_VERSION, acceptSocks } = require('./socks5.js');

const DEFAULT_HOST = '127.0.0.1';
const DEFAULT_PORT = 57724;
const DEFAULT_SERVER_PORT = 57723;

const FLAGS = {
  '-s': 'server',
  '--server': 'server',
  '--token-file': 'tokenFile',
  '--ca-file': 'caFile',
  '--server-name': 'servername',
  '-p': 'port',
  '--port': 'port',
  '-h': 'host',
  '--host': 'host',
  '--connect-timeout': 'connectTimeoutMs',
  '--heartbeat-timeout': 'heartbeatTimeoutMs',
  '--stall-timeout': 'stallTimeoutMs',
  '--max-connections': 'maxConnections',
  '--help': 'help',
};

const HELP = [
  '用法: node client.js --server <主机[:端口]> --token-file <凭据文件> [选项]',
  '',
  '在同一端口提供 SOCKS5、普通 HTTP 和 CONNECT 代理，目标由出口服务器解析并连接。',
  '',
  '  -s, --server <主机[:端口]>  实际拨号地址，转发时填写入口本地转发端口（默认 57723）',
  '      --token-file <路径>    32 字节随机凭据的 base64url 文件（43 字符）',
  '      --ca-file <路径>       私有 CA 文件；省略时使用 Node.js 默认 CA 信任',
  '      --server-name <DNS名或IP> 预期 TLS 身份，独立于本地转发端口的地址',
  '  -p, --port <端口>           本地代理监听端口（默认 57724）',
  '  -h, --host <地址>           本地 SOCKS5/HTTP 监听地址（默认 127.0.0.1）',
  '      --connect-timeout <毫秒> 拨号、隧道握手与目标应答的共同期限（默认 15000）',
  '      --heartbeat-timeout <毫秒> 隧道存活超时（默认 90000）',
  '      --stall-timeout <毫秒> 背压、半关闭及普通 HTTP 无进展超时（默认 300000）',
  '      --max-connections <数量> 并发连接上限（默认 1024，0 表示不限制）',
  '      --help                  显示本帮助',
  '',
  '也可用 TUNNEL_TOKEN_FILE / TUNNEL_TOKEN / TUNNEL_TLS_CA_FILE / TUNNEL_TLS_SERVER_NAME，',
  '以及 TUNNEL_SERVER / TUNNEL_PORT / TUNNEL_HOST / TUNNEL_CONNECT_TIMEOUT_MS / TUNNEL_MAX_CONNECTIONS。',
  '存活与无进展期限可用 TUNNEL_HEARTBEAT_TIMEOUT_MS / TUNNEL_STALL_TIMEOUT_MS。',
  '仅接受 TLS 1.3 与 simple-tunnel/6，必须验证服务器身份并提供独立凭据。',
  '',
].join('\n');

function loadConfig(argv) {
  const args = parseArgv(argv, FLAGS);

  if (args.help) {
    process.stdout.write(HELP);
    process.exit(0);
  }
  assertSupportedRuntime();

  const serverText = args.server ?? process.env.TUNNEL_SERVER;
  if (serverText === undefined || serverText === '') {
    throw new Error('缺少服务器地址：--server <主机[:端口]>');
  }
  const server = parseAuthority(serverText, DEFAULT_SERVER_PORT);
  if (server === null) throw new Error(`服务器地址不合法: ${serverText}`);

  const common = loadCommonConfig(args, { defaultHost: DEFAULT_HOST, defaultPort: DEFAULT_PORT, portName: '本地代理端口' });
  return { ...common, server, token: loadToken(args), ...loadClientTrust(args, server) };
}

async function serve(client, config, acceptHttp) {
  const peer = `${client.remoteAddress}:${client.remotePort}`;
  client.setNoDelay(true);
  client.setTimeout(HANDSHAKE_TIMEOUT_MS, () => {
    log(`拒绝 ${peer}: 握手超时（${HANDSHAKE_TIMEOUT_MS}ms）`);
    config.metrics?.reject(client, undefined, 'ETIMEDOUT');
    client.destroy();
  });
  const reader = new SocketReader(client);

  // 两个解析器都需要看到用于分流的首字节。
  let first;
  try {
    first = await reader.read(1);
  } catch {
    // 空连接探测在首字节前发送 FIN，allowHalfOpen 下需主动释放这一侧。
    reader.release();
    client.destroy();
    return;
  }
  reader.unshift(first);
  if (first[0] === SOCKS_VERSION) return acceptSocks(client, reader, config, peer);
  acceptHttp(client, reader);
}

function main() {
  const desktop = process.connected && process.env.SIMPLE_TUNNEL_SUPERVISED === '1' &&
    process.env.SIMPLE_TUNNEL_DESKTOP === '1' ? require('../control/client.js').createDesktopClient() : null;
  let config;
  try {
    config = loadConfig(process.argv.slice(2));
  } catch (err) {
    return desktop ? desktop.startupError(err.message, err.code) : fail(err.message);
  }

  installProcessGuards(desktop?.logsSkipped);
  if (desktop) config.metrics = desktop.metrics;

  const acceptHttp = createHttpProxy(config);

  startService({
    host: config.host,
    port: config.port,
    maxConnections: config.maxConnections,
    serve: (client) => {
      desktop?.accept(client);
      return serve(client, config, acceptHttp);
    },
    onDrop: desktop?.dropped,
    onStartupError: desktop?.startupError,
    onListening: (port, address) => {
      // 监管每次重拉都可能得到不同的动态端口；不能在发布监听成功后才检查本机自指。
      if (desktop && require('../control/listener.js').conflicts(address, config.server)) {
        throw Object.assign(new Error('转发地址指向本地代理'), { code: 'ERR_SELF' });
      }
      desktop?.listening(address);
      log(
        `本地代理（SOCKS5/HTTP）已监听 ${config.host}:${port} → 加密隧道 ${config.server.text}（连接上限 ${
          config.maxConnections || '不限'
        }）`,
      );
      log(`传输: TLS 1.3 / simple-tunnel/6；建链 ${config.connectTimeoutMs}ms，存活 ${config.heartbeatTimeoutMs}ms，无进展 ${config.stallTimeoutMs}ms`);
      if (!isLoopbackHost(config.host)) {
        log('注意: 本地 SOCKS5/HTTP 代理监听非回环地址，且未启用认证，请确认可信网络。');
      }
    },
  });
}

module.exports = { main, loadConfig };
