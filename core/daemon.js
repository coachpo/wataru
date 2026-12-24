#!/usr/bin/env node
'use strict';

const { spawn } = require('node:child_process');
const fs = require('node:fs');
const net = require('node:net');
const path = require('node:path');
const { log: writeLog, fail } = require('./src/shared/log.js');
const { parseTimeout } = require('./src/shared/cli.js');
const { readPid, clearStale, controlAddress, connectControl } = require('./src/control/channel.js');
const { DesktopSession } = require('./src/control/session.js');
const { UUTransport } = require('./src/control/uu.js');

const DEFAULT_ENTRY = path.join(__dirname, 'server.js');
const ROLE_ENTRIES = new Set([DEFAULT_ENTRY, path.join(__dirname, 'client.js')]);
// 快速退出时逐步延长等待，避免端口占用等持续错误造成密集重启。
const FAST_EXIT_MS = 10_000;
const MAX_BACKOFF_STEPS = 10;
const SHUTDOWN_GRACE_MS = 5_000;
const STARTUP_TIMEOUT_MS = 15_000;

const HELP = [
  '用法: node daemon.js [守护参数] [-- 隧道程序参数]',
  '',
  '  --entry <路径>           要守护的脚本（默认同目录 server.js；客户端可传 client.js）',
  '  --restart-delay <毫秒>   重启延迟基值（默认 1000，快速失败时加倍）',
  '  --max-delay <毫秒>       反复快速失败时的退避上限（默认 30000）',
  '  --detach                 转入后台运行（内置角色等待首次监听）',
  '  --status                 查询该 pid 文件与入口对应的监管状态',
  '  --stop                   请求对应的守护进程停止并等待子进程退出',
  '  --log <路径>             后台模式的日志文件（默认 /tmp/simple-tunnel.log）',
  '  --pid-file <路径>        pid 文件（默认 /tmp/simple-tunnel-daemon.pid）',
  '  --help                   显示本帮助',
  '',
  '示例:',
  '  node daemon.js                                     # 前台守护服务器，环境提供凭据和证书',
  '  node daemon.js -- --port 57723 --token-file /path/to/token --cert-file /path/to/cert --key-file /path/to/key',
  '  node daemon.js --entry client.js -- --server proxy.example.com:57723 --token-file /path/to/token',
  '  node daemon.js --detach                            # 后台守护',
  '  node daemon.js --stop                              # 停止同一入口及 pid 文件对应的守护进程',
  '',
].join('\n');

function log(message) {
  writeLog(`[daemon] ${message}`);
}

function parseArgs(argv) {
  const config = {
    entry: DEFAULT_ENTRY,
    proxyArgs: [],
    restartDelayMs: 1_000,
    maxDelayMs: 30_000,
    action: null,
    logFile: '/tmp/simple-tunnel.log',
    pidFile: '/tmp/simple-tunnel-daemon.pid',
    help: false,
  };

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === '--') {
      config.proxyArgs = argv.slice(i + 1);
      break;
    }

    const eq = arg.indexOf('=');
    const flag = eq === -1 ? arg : arg.slice(0, eq);
    const inline = eq === -1 ? undefined : arg.slice(eq + 1);
    const takeValue = () => {
      if (inline !== undefined) return inline;
      i += 1;
      if (i >= argv.length) throw new Error(`参数 ${flag} 缺少取值`);
      return argv[i];
    };

    switch (flag) {
      case '--entry':
        config.entry = path.resolve(takeValue());
        break;
      case '--restart-delay':
        config.restartDelayMs = parseTimeout(takeValue(), '首次重启延迟');
        break;
      case '--max-delay':
        config.maxDelayMs = parseTimeout(takeValue(), '退避上限');
        break;
      case '--log':
        config.logFile = takeValue();
        break;
      case '--pid-file':
        config.pidFile = path.resolve(takeValue());
        break;
      case '--detach':
      case '--status':
      case '--stop':
        if (config.action || inline !== undefined) throw new Error('监管操作只接受一个无参数的 --detach、--status 或 --stop');
        config.action = flag;
        break;
      case '-h':
      case '--help':
        config.help = true;
        break;
      default:
        throw new Error(`未知参数 ${flag}`);
    }
  }

  if (config.maxDelayMs < config.restartDelayMs) {
    throw new Error('退避上限不能小于首次重启延迟');
  }
  return config;
}

function readMessage(socket, receive) {
  let body = '';
  const timeout = () => socket.destroy(new Error('监管通信超时'));
  socket.setTimeout(SHUTDOWN_GRACE_MS + 3000, timeout);
  socket.setEncoding('utf8');
  const done = () => {
    socket.off('data', read);
    socket.off('end', done);
    socket.setTimeout(0);
    socket.off('timeout', timeout);
    receive(body);
  };
  const read = (text) => {
    body += text;
    // 命令行以 FIN 结束请求；桌面请求用换行分帧，保留 FIN 表示诊断调用方取消。
    if (body.endsWith('\n')) done();
  };
  socket.on('data', read);
  socket.once('end', done);
}

// PID 只用于定位。停止请求只由核对过入口和 pid 文件的 daemon 接收，不能向复用 PID 的进程发信号。
function command(config, action) {
  return JSON.stringify([config.pidFile, config.entry, action]);
}

function control(config, pid, action) {
  return new Promise((resolve, reject) => {
    const socket = connectControl(config.pidFile, pid);
    let connected = false;
    socket.once('connect', () => {
      connected = true;
      socket.end(command(config, action));
    });
    socket.on('error', (err) => {
      // PID 可被复用。只有明确不存在监听者才视为失效，超时和权限错误要交给调用方。
      if (!connected && (err.code === 'ENOENT' || err.code === 'ECONNREFUSED')) resolve(null);
      else reject(new Error(`无法联系守护进程 pid=${pid}: ${err.message}`));
    });
    readMessage(socket, (body) => {
      if (!/^[01] /.test(body)) reject(new Error('守护进程应答无效'));
      else resolve({ code: Number(body[0]), text: body.slice(2) });
    });
  });
}

function detachSelf(config, argv) {
  const out = fs.openSync(config.logFile, 'a');
  const daemon = spawn(process.execPath, [__filename, ...argv], {
    detached: true,
    stdio: ['ignore', out, out, 'ipc'],
  });
  fs.closeSync(out);
  const timeout = setTimeout(() => {
    process.stderr.write(`等待后台启动超过 ${STARTUP_TIMEOUT_MS}ms\n`);
    daemon.kill('SIGTERM');
  }, STARTUP_TIMEOUT_MS);
  daemon.on('error', (err) => fail(err.message));
  daemon.once('exit', () => fail(`后台启动失败，详见 ${config.logFile}`));
  daemon.once('message', ({ status }) => {
    if (daemon.killed) return;
    clearTimeout(timeout);
    daemon.disconnect();
    daemon.unref();
    process.stdout.write(`${path.basename(config.entry, '.js')} 已转入后台: ${status}\n日志: ${config.logFile}\n`);
  });
}

function supervise(config, desktop) {
  const cwd = process.cwd();
  if (process.platform !== 'win32') process.chdir(path.dirname(config.pidFile));
  const address = controlAddress(process.pid);
  const role = ROLE_ENTRIES.has(fs.realpathSync(config.entry));
  let session;
  let startingDetached = config.action === '--detach';
  let child;
  let transport;
  let pool;
  let bridgeIdentity;
  let ready;
  let stopping = false;
  let startedAt;
  let exitCode = 0;
  let restart = null;
  let backoffSteps = 0;
  let restarts = 0;
  let stopReply;
  const status = () => {
    const state = stopping ? '正在停止' : ready ?? '尚未监听（启动或退避中）';
    return `${state} pid=${process.pid}${child?.pid ? ` child=${child.pid}` : ''}`;
  };

  function stop(reply) {
    stopReply = reply;
    shutdown('SIGTERM');
  }

  const server = net.createServer({ allowHalfOpen: true }, (socket) => {
    socket.on('error', () => socket.destroy());
    readMessage(socket, (body) => {
      if (body === command(config, '--status')) {
        socket.end(`${ready ? 0 : 1} ${status()}`);
      } else if (body === command(config, '--stop') && !stopping) {
        stop(() => socket.end('0 已停止'));
      } else if (session && body.endsWith('\n')) {
        session.receive(socket, body, stop);
      } else {
        socket.end('1 监管请求与当前入口或状态不符');
      }
    });
  });
  const cleanUp = () => {
    stopping = true;
    session?.stopped();
    try {
      if (fs.readFileSync(config.pidFile, 'utf8').trim() === String(process.pid)) fs.unlinkSync(config.pidFile);
    } catch (err) {
      if (err.code !== 'ENOENT') log(`无法清理 pid 文件: ${err.message}`);
    }
    // PID 仍可见时保持控制通道可连接，避免并发启动者误作失效记录接管。
    server.close();
    stopReply?.();
    if (startingDetached && process.connected) {
      if (session) {
        process.send({ error: { code: session.startupError || 'ERR_STARTUP', unknown: !session.startupError } }, () => {});
      }
      process.disconnect();
    }
  };

  /** 受管 UU 先交出本地端点，客户端才知道拨向哪里。只有客户端退出时，沿用仍在运行的传输。 */
  function start() {
    restart = null;
    startedAt = performance.now();
    if (!desktop?.uu) return startWorker([]);
    session.starting();
    if (transport) return startWorker(transport.endpoint);
    transport = new UUTransport(desktop.uu, {
      onReady() { if (!stopping) startWorker(transport.endpoint); },
      onChange(previous, state) { session.transportChanged(previous, state); },
      onExit(code, error) {
        log(stopping ? 'UU 传输已停止' : `UU 传输退出（${error?.message ?? code}）`);
        transport = undefined;
        session.transportExited(code);
        // 客户端仍拨向已经失效的端点，随传输一起重新启动。
        if (child && !stopping) child.kill('SIGTERM');
        else ended();
      },
    });
    session.transport = transport;
  }

  function startWorker(endpoint) {
    const worker = spawn(process.execPath, [config.entry, ...config.proxyArgs, ...endpoint], {
      cwd,
      env: role ? {
        ...process.env, SIMPLE_TUNNEL_SUPERVISED: '1',
        SIMPLE_TUNNEL_DESKTOP: session ? '1' : undefined,
        TWINFERRY_NETWORK: pool ? '1' : undefined,
      } : process.env,
      stdio: role ? ['ignore', 'inherit', 'inherit', 'ipc'] : ['ignore', 'inherit', 'inherit'],
    });
    child = worker;
    session?.started(worker);
    if (pool) {
      worker.send({ type: 'network', profile: desktop.network, states: pool.snapshot(),
        rulesFile: path.join(path.dirname(config.pidFile), 'rules.json'),
        bridgePort: session.bridge?.bridgePort, bridgeIdentity }, () => {});
    }
    // 不回显可能包含误传凭据的 argv。
    log(`拉起 ${path.basename(config.entry)} pid=${worker.pid}`);
    const started = (text, message, metrics) => {
      if (stopping || child !== worker) return;
      if (session && startingDetached && !metrics) return shutdown('SIGTERM');
      session?.listening(message);
      ready = text;
      if (startingDetached) {
        startingDetached = false;
        if (session) {
          process.send({ data: session.snapshot(undefined, metrics) }, (err) => {
            if (err) shutdown('SIGTERM');
            if (process.connected) process.disconnect();
          });
        } else {
          process.send({ status: status() });
        }
      }
    };
    if (role) {
      worker.on('message', (message) => {
        if (message.type !== 'listening' || stopping || child !== worker) return;
        const { host, port } = message;
        const text = `运行中 监听 ${net.isIPv6(host) ? `[${host}]` : host}:${port}`;
        if (session && startingDetached) session.claim((metrics) => started(text, message, metrics));
        else started(text, message);
      });
    } else {
      worker.once('spawn', () => started('子进程已启动'));
    }
    worker.on('error', (err) => log(`子进程错误: ${err.message}`));
    // spawn 失败和运行中退出最终都经过 close，只能安排一次重启。
    worker.once('close', (code, signal) => {
      child = undefined;
      ready = undefined;
      session?.exited(code, signal);
      log(`子进程退出（code=${code} signal=${signal} 存活 ${((performance.now() - startedAt) / 1000).toFixed(1)}s）`);
      exitCode = code ?? 0;
      ended();
    });
  }

  /** 任一子进程退出后决定下一步。停止和启动失败都要等两个子进程退出才清理、应答。 */
  function ended() {
    if (startingDetached) exitCode = 1;
    if (stopping || startingDetached) {
      if ((transport || pool) && !stopping) return shutdown('SIGTERM');
      if (child || transport || pool) return;
      process.exitCode = exitCode;
      return cleanUp();
    }
    if (restart) return;
    const lifetimeMs = performance.now() - startedAt;
    backoffSteps = lifetimeMs < FAST_EXIT_MS ? Math.min(backoffSteps + 1, MAX_BACKOFF_STEPS) : 0;
    const delay = Math.min(config.restartDelayMs * 2 ** backoffSteps, config.maxDelayMs);
    log(`${delay}ms 后拉起（累计第 ${++restarts} 次重启）`);
    session?.retry(delay, restarts);
    restart = setTimeout(start, delay);
  }

  function shutdown(signal) {
    if (stopping) return;
    stopping = true;
    session?.stopping();
    ready = undefined;
    clearTimeout(restart);
    if (!child && !transport && !pool) return cleanUp();
    log(`收到 ${signal}，转发给子进程并等待退出（不会再拉起）`);
    child?.kill(signal);
    transport?.stop();
    pool?.stop().then(() => { pool = undefined; ended(); });
    setTimeout(() => {
      if (!child && !transport) return;
      log(`子进程 ${SHUTDOWN_GRACE_MS}ms 内没有退出，强制结束`);
      child?.kill('SIGKILL');
      transport?.kill();
    }, SHUTDOWN_GRACE_MS).unref();
  }

  server.on('error', (err) => {
    if (!server.listening) fail(`监管通道启动失败: ${err.message}`);
    else log(`监管通信错误: ${err.message}`);
  });
  server.listen(address, () => {
    try {
      if (process.platform !== 'win32') fs.chmodSync(address, 0o600);
      // 先监听再独占创建，PID 一旦可见就可以接受控制请求。
      fs.writeFileSync(config.pidFile, `${process.pid}\n`, { flag: 'wx' });
    } catch (err) {
      server.close();
      fail(`无法写入 pid 文件 ${config.pidFile}: ${err.message}`);
      return;
    }
    process.on('SIGINT', () => shutdown('SIGINT'));
    process.on('SIGTERM', () => shutdown('SIGTERM'));
    if (desktop) session = new DesktopSession(config, desktop);
    if (startingDetached && !process.connected) return cleanUp();
    if (desktop?.network) {
      // 线路进程与入口并列监管。线路重连或动态端口变化不再销毁本地监听及其他连接。
      const { routes, policy, capture } = desktop.network;
      // 只为需要扩展的会话生成一次本机身份。worker 换代不换证书，也不向线路助手分发它。
      if (capture.dnsProxy || ['transparent', 'tun'].includes(capture.mode)) {
        bridgeIdentity = require('./src/client/bridge-identity.js').createBridgeIdentity();
      }
      const { createTransportPool } = require('./src/control/transports.js');
      pool = createTransportPool({ routes, onChange: (states) => session.routesChanged(states) });
      session.pool = pool;
      session.network = desktop.network;
      if (desktop.network.fixed || capture.mode === 'tun' || policy.mode !== 'direct' ||
          policy.rules?.some((rule) => rule.enabled !== false && rule.action === 'proxy')) pool.start();
    }
    if (startingDetached) {
      process.once('disconnect', () => { if (startingDetached && (child || transport || pool)) shutdown('SIGTERM'); });
    }
    log(`守护启动 pid=${process.pid}，监控 ${config.entry}（pid 文件 ${config.pidFile}）`);
    start();
  });
}

async function main(argv = process.argv.slice(2), desktop) {
  const config = parseArgs(argv);
  if (config.help) return process.stdout.write(HELP);
  // 查询旧实例期间父 IPC 可能断开，不能将失去认领者的子进程误作 CLI 启动器。
  const launcher = config.action === '--detach' && !desktop && !process.channel;
  const pid = readPid(config.pidFile);
  const managing = config.action === '--status' || config.action === '--stop';
  const reply = pid === null ? null : await control(config, pid, managing ? config.action : '--status');
  if (pid !== null && !reply && config.action !== '--status') {
    await clearStale(config.pidFile, pid, () => control(config, pid, '--status'));
  }
  if (managing) {
    process.stdout.write(`${path.basename(config.entry, '.js')} ${reply?.text ?? '未运行'}\n`);
    process.exitCode = reply?.code ?? (config.action === '--status' ? 3 : 0);
    return;
  }
  if (reply) throw new Error(`已有守护进程在运行（pid=${pid}）。请先停止它`);
  if (!fs.existsSync(config.entry)) throw new Error(`找不到要守护的脚本: ${config.entry}`);
  // 后台进程保留原始参数，通过 IPC 确认启动；“--”后的 --detach 仍属于被监管脚本。
  if (launcher) return detachSelf(config, argv);
  if (config.action === '--detach' && !process.connected) throw new Error('监管启动已撤销');
  supervise(config, desktop);
}

if (require.main === module) main().catch((err) => fail(err.message));

module.exports = { main, STARTUP_TIMEOUT_MS };
