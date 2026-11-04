#!/usr/bin/env node
'use strict';

/**
 * 极简守护进程：把隧道程序（server.js 或 client.js）作为子进程运行，子进程异常退出后自动拉起。
 *
 * 和隧道程序一样零依赖。前台运行可配合 nohup；用 --detach 可以自己转入后台。
 * macOS 上若要开机自启，直接用 launchd 的 KeepAlive 更合适（见 README）。
 */

const { spawn } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');

const DEFAULT_ENTRY = path.join(__dirname, 'server.js');
// 存活短于这个时间就当作“没起来”（端口被占、参数不对），退避加倍，避免每秒刷日志
const FAST_EXIT_MS = 10_000;
const MAX_BACKOFF_STEPS = 10;
const SHUTDOWN_GRACE_MS = 5_000;

const HELP = [
  '用法: node daemon.js [守护参数] [-- 隧道程序参数]',
  '',
  '  --entry <路径>           要守护的脚本（默认同目录 server.js；客户端可传 client.js）',
  '  --restart-delay <毫秒>   退出后首次重启延迟（默认 1000）',
  '  --max-delay <毫秒>       反复快速失败时的退避上限（默认 30000）',
  '  --detach                 转入后台运行（日志与 pid 写文件）',
  '  --log <路径>             后台模式的日志文件（默认 /tmp/simple-tunnel.log）',
  '  --pid-file <路径>        pid 文件（默认 /tmp/simple-tunnel-daemon.pid）',
  '  --help                   显示本帮助',
  '',
  '示例:',
  '  node daemon.js                                     # 前台守护服务器，用默认参数',
  '  node daemon.js -- --port 57723 --token-file /path/to/token --cert-file /path/to/cert --key-file /path/to/key',
  '  node daemon.js --entry client.js -- --server proxy.example.com:57723 --token-file /path/to/token',
  '  node daemon.js --detach                            # 后台守护',
  '  kill $(cat /tmp/simple-tunnel-daemon.pid)          # 停止（子进程一并停止且不再拉起）',
  '',
].join('\n');

let logBroken = false;

// 日志管道读端先退出时只停写，不能让守护进程跟着死（与 util.js 的日志处理一致）
process.stdout.on('error', () => {
  logBroken = true;
});
process.stderr.on('error', () => {});

function log(message) {
  if (logBroken) return;
  process.stdout.write(`${new Date().toISOString()} [daemon] ${message}\n`);
}

function fail(message) {
  process.stderr.write(`${new Date().toISOString()} [daemon] 错误: ${message}\n`);
  process.exit(1);
}

function parsePositiveInt(value, name) {
  const number = Number.parseInt(value, 10);
  if (!Number.isInteger(number) || number <= 0) throw new Error(`${name}不合法: ${value}`);
  return number;
}

function parseArgs(argv) {
  const config = {
    entry: DEFAULT_ENTRY,
    proxyArgs: [],
    restartDelayMs: 1_000,
    maxDelayMs: 30_000,
    detach: false,
    logFile: '/tmp/simple-tunnel.log',
    pidFile: '/tmp/simple-tunnel-daemon.pid',
    help: false,
  };

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    // “--”之后原样交给代理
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
        config.entry = takeValue();
        break;
      case '--restart-delay':
        config.restartDelayMs = parsePositiveInt(takeValue(), '首次重启延迟');
        break;
      case '--max-delay':
        config.maxDelayMs = parsePositiveInt(takeValue(), '退避上限');
        break;
      case '--log':
        config.logFile = takeValue();
        break;
      case '--pid-file':
        config.pidFile = takeValue();
        break;
      case '--detach':
        config.detach = true;
        break;
      case '-h':
      case '--help':
        config.help = true;
        break;
      default:
        throw new Error(`未知参数 ${arg}`);
    }
  }

  if (config.maxDelayMs < config.restartDelayMs) {
    throw new Error('退避上限不能小于首次重启延迟');
  }
  return config;
}

/** 读取 pid 文件里仍存活的进程号；文件不存在、内容非法或进程已退出都返回 null。 */
function readLivePid(pidFile) {
  let text;
  try {
    text = fs.readFileSync(pidFile, 'utf8');
  } catch {
    return null;
  }
  const pid = Number.parseInt(text.trim(), 10);
  if (!Number.isInteger(pid) || pid <= 0) return null;
  try {
    process.kill(pid, 0);
    return pid;
  } catch {
    return null;
  }
}

function writePidFile(pidFile) {
  try {
    fs.writeFileSync(pidFile, `${process.pid}\n`);
  } catch (err) {
    log(`无法写入 pid 文件 ${pidFile}: ${err.message}`);
  }
}

function removeOwnPidFile(pidFile) {
  try {
    if (fs.readFileSync(pidFile, 'utf8').trim() === String(process.pid)) fs.unlinkSync(pidFile);
  } catch {
    // 文件不存在或不可读时忽略
  }
}

/** 以脱离终端的方式重新启动自己（不带 --detach），父进程随即退出。 */
function detachSelf(config, argv) {
  const args = argv.filter((arg) => arg !== '--detach');
  let out;
  try {
    out = fs.openSync(config.logFile, 'a');
  } catch (err) {
    fail(`无法打开日志文件 ${config.logFile}: ${err.message}`);
    return;
  }

  const child = spawn(process.execPath, [__filename, ...args], {
    detached: true,
    stdio: ['ignore', out, out],
  });
  child.unref();

  process.stdout.write(
    `已转入后台: pid=${child.pid}\n日志: ${config.logFile}\n停止: kill ${child.pid}（或 kill $(cat ${config.pidFile})）\n`,
  );
}

function supervise(config) {
  let child = null;
  let stopping = false;
  let backoffSteps = 0;
  let restarts = 0;

  const scheduleRestart = (lifetimeMs) => {
    // 起不来的情况退避加倍，正常跑过一阵子再挂则恢复最小延迟
    backoffSteps = lifetimeMs < FAST_EXIT_MS ? Math.min(backoffSteps + 1, MAX_BACKOFF_STEPS) : 0;
    const delay = Math.min(config.restartDelayMs * 2 ** backoffSteps, config.maxDelayMs);
    restarts += 1;
    log(`${delay}ms 后拉起（累计第 ${restarts} 次重启）`);
    setTimeout(start, delay);
  };

  function start() {
    const startedAt = Date.now();
    child = spawn(process.execPath, [config.entry, ...config.proxyArgs], {
      stdio: ['ignore', 'inherit', 'inherit'],
    });
    // 子进程选项可能包含误传的凭据；监听配置由角色本身日志给出，不回显 argv。
    log(`拉起 ${path.basename(config.entry)} pid=${child.pid}`);

    child.on('error', (err) => {
      // spawn 本身失败（入口文件不存在、无执行权限等）
      child = null;
      log(`无法启动 ${path.basename(config.entry)}: ${err.message}`);
      if (!stopping) scheduleRestart(0);
    });

    child.on('exit', (code, signal) => {
      child = null;
      const lifetimeMs = Date.now() - startedAt;
      log(`子进程退出（code=${code} signal=${signal} 存活 ${(lifetimeMs / 1000).toFixed(1)}s）`);
      if (stopping) {
        removeOwnPidFile(config.pidFile);
        process.exit(code ?? 0);
      }
      scheduleRestart(lifetimeMs);
    });
  }

  const shutdown = (signal) => {
    if (stopping) return;
    stopping = true;

    if (child === null) {
      log(`收到 ${signal}，子进程已不在运行，守护进程退出`);
      removeOwnPidFile(config.pidFile);
      process.exit(0);
    }

    log(`收到 ${signal}，转发给子进程并等待退出（不会再拉起）`);
    child.kill(signal);

    const timer = setTimeout(() => {
      log(`子进程 ${SHUTDOWN_GRACE_MS}ms 内没有退出，强制结束`);
      child?.kill('SIGKILL');
      setTimeout(() => {
        removeOwnPidFile(config.pidFile);
        process.exit(1);
      }, 1_000);
    }, SHUTDOWN_GRACE_MS);
    timer.unref();
  };

  process.on('SIGINT', () => shutdown('SIGINT'));
  process.on('SIGTERM', () => shutdown('SIGTERM'));

  start();
}

function main() {
  let config;
  try {
    config = parseArgs(process.argv.slice(2));
  } catch (err) {
    fail(err.message);
    return;
  }

  if (config.help) {
    process.stdout.write(HELP);
    return;
  }

  // 入口不存在时重启没有意义，直接失败退出
  if (!fs.existsSync(config.entry)) {
    fail(`找不到要守护的脚本: ${config.entry}`);
    return;
  }

  const livePid = readLivePid(config.pidFile);
  if (livePid !== null) {
    fail(`已有守护进程在运行（pid=${livePid}）。先停止它，或删除 pid 文件 ${config.pidFile} 后再启动`);
    return;
  }

  if (config.detach) {
    detachSelf(config, process.argv.slice(2));
    return;
  }

  writePidFile(config.pidFile);
  log(`守护启动 pid=${process.pid}，监控 ${config.entry}（pid 文件 ${config.pidFile}）`);  supervise(config);
}

if (require.main === module) main();
