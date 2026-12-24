'use strict';

const fs = require('node:fs');
const { join } = require('node:path');
const { execFileSync, spawnSync } = require('node:child_process');
const { openPacket } = require('../core/src/packet/client.js');
const { loadConfig } = require('../core/src/server/main.js');
const { root, bin, check, configFile, paths, readSettings, enabled, setup, environment, serverArgs, uuArgs } = require('./settings.js');
const { roles, logPath, uuStatus } = require('./services.js');
const { request, commands, serve, manage } = require('./control.js');
const { linkCommands } = require('./install.js');

const help = [
  '用法：twinferry <命令>，或 twinferry <server|uu|cloudflare> <命令>',
  '  install | uninstall          将本目录下的管理命令和出口程序链接到 ~/.local/bin，或撤销链接',
  '  setup [--name DNS或IP] [--identity 既有目录 | --new-identity] [--host IP] [--port 端口]',
  '        [--uu | --uu-config 文件] [--cloudflare-token 文件] [--udp] [--tun] [--mtu 1280..9000]',
  '        [--no-uu] [--no-cloudflare] [--no-udp] [--no-tun] [--allow-target 主机:端口 | --unrestricted]',
  '        [--max-connections N] [--dns-ttl 秒] [--connect-timeout 毫秒]',
  '        [--heartbeat-timeout 毫秒] [--stall-timeout 毫秒]',
  '  run                          前台监管（例如 systemd）',
  '  start | stop | restart        后台管理全部已启用组件或指定组件',
  '  status | logs                 查看本地状态或最近 80 行日志',
  '  uu login                     在交互终端扫码登录',
  '  ip status                    查看 TUN、转发和接口状态（不修改网络）',
  '  doctor                       检查配置和运行组件；已监听时验证出口 TLS、认证与能力',
  '  version                      查看软件包与组件版本',
].join('\n');

function print(value) {
  console.log(JSON.stringify(value, null, 2));
}

function version() {
  const part = (program, command) => execFileSync(bin(program), [command], { env: {}, encoding: 'utf8' }).trim();
  return {
    twinferry: fs.readFileSync(join(root, 'VERSION'), 'utf8').trim(),
    arch: process.arch, node: process.version, uu: part('uu-host', 'version'),
    cloudflared: part('cloudflared', '--version'),
  };
}

function ipStatus(config) {
  const sysctl = (file) => fs.readFileSync('/proc/sys/net/' + file, 'utf8').trim() === '1';
  const mtu = '/sys/class/net/twinferry0/mtu';
  const check = config.tun && spawnSync(bin('twinferry-tun'), ['--check'], { env: {}, encoding: 'utf8' });
  return {
    configured: config.tun, maxMTU: config.mtu,
    helperReady: config.tun ? check.status === 0 : undefined,
    helperError: check?.error?.message || check?.stderr?.trim() || undefined,
    tunDevice: fs.existsSync('/dev/net/tun'), activeMTU: fs.existsSync(mtu) ? Number(fs.readFileSync(mtu)) : null,
    forward4: sysctl('ipv4/ip_forward'), forward6: sysctl('ipv6/conf/all/forwarding'),
  };
}

async function probe(config, listening) {
  const { token } = loadConfig(serverArgs(config));
  const { ca } = paths(config.identity);
  const host = ({ '0.0.0.0': '127.0.0.1', '::': '::1' })[listening.host] ?? listening.host;
  return openPacket({
    server: { host, port: listening.port }, servername: config.name, token, connectTimeoutMs: 5000,
    ca: fs.existsSync(ca) ? fs.readFileSync(ca) : undefined,
  }, { kind: 'probe' });
}

async function doctor() {
  const config = readSettings();
  const status = await manage('status');
  const checks = {};
  for (const role of roles) {
    if (!enabled(config, role)) continue;
    try {
      checks[role] = await check(config, role);
      if (status.manager && ['failed', 'backoff'].includes(status.components[role].state)) process.exitCode = 1;
      if (role === 'server' && status.components.server.listening) {
        checks.server.authenticated = await probe(config, status.components.server.listening);
      }
    } catch (error) {
      checks[role] = { error: error.message };
      process.exitCode = 1;
    }
  }
  if (config.tun) {
    checks.ip = ipStatus(config);
    if (!checks.ip.helperReady) process.exitCode = 1;
  }
  print({ configFile, checks, ...status });
}

async function main(args) {
  const role = roles.includes(args[0]) ? args.shift() : undefined;
  const action = args.shift() ?? 'status';
  if (!role && action === 'setup') {
    if (await request('status')) throw new Error('配置前请先用 twinferry stop 停止服务');
    return print(await setup(args));
  }
  if (!role && action === 'ip' && args.length === 1 && args[0] === 'status') return print(ipStatus(readSettings()));
  if (args.length) throw new Error(help);
  if (!role && ['install', 'uninstall'].includes(action)) {
    if (await request('status')) throw new Error('切换安装目录前请先停止服务');
    return print(linkCommands(action));
  }
  if (!role && ['help', '--help', '-h'].includes(action)) return console.log(help);
  if (!role && action === 'version') return print(version());
  if (!role && action === 'doctor') return doctor();
  if (!role && action === 'run') {
    return serve(undefined, (result) => {
      print(result);
      if (!result.manager && result.errors.length) process.exitCode = 1;
    });
  }
  if (role === 'uu' && action === 'login') {
    const config = readSettings();
    const result = spawnSync(bin('uu-host'), uuArgs(config, 'login'), { env: environment('uu'), stdio: 'inherit' });
    if (result.error) throw result.error;
    process.exitCode = result.status ?? 1;
    return;
  }
  if (action === 'logs') {
    const logs = (role ? [role] : roles).map(logPath).filter((file) => fs.existsSync(file));
    if (logs.length) execFileSync('tail', ['-n', '80', '--', ...logs], { stdio: 'inherit' });
    return;
  }
  if (!commands.includes(action)) throw new Error(help);
  const result = await manage(action, role);
  if (action === 'status' && role === 'uu' && !result.components.uu?.pid) {
    result.unmanagedUU = uuStatus(readSettings(true) || {});
  }
  print(result);
  if (result.errors.length) process.exitCode = 1;
  else if (action !== 'stop') {
    const active = Object.values(result.components).filter((item) => item.enabled);
    if (!active.length || active.every((item) => item.state === 'stopped')) process.exitCode = 3;
    else if (!active.every((item) => ['listening', 'running'].includes(item.state))) process.exitCode = 1;
  }
}

main(process.argv.slice(2)).catch((error) => {
  console.error('twinferry: ' + error.message);
  process.exitCode = 1;
});
