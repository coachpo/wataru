'use strict';

// 连接被上限拒绝（drop）与握手失败日志的聚合窗口。
const DROP_LOG_INTERVAL_MS = 10_000;

let logSinkBroken = false;
let logPaused = false;
let skippedLogs = 0;
let onLogsSkipped;

// 日志管道断开时只停止记录，避免 EPIPE 中断代理。
process.stdout.on('error', () => {
  logSinkBroken = true;
});
process.stderr.on('error', () => {});

function log(message) {
  if (logSinkBroken) return;
  // 管道读端暂停时不能把后续每条连接日志无限积在 Writable 中。
  if (logPaused) {
    skippedLogs += 1;
    return;
  }
  if (!process.stdout.write(`${new Date().toISOString()} ${message}\n`)) {
    logPaused = true;
    process.stdout.once('drain', () => {
      logPaused = false;
      const count = skippedLogs;
      skippedLogs = 0;
      if (count) {
        onLogsSkipped?.(count);
        log(`日志输出恢复，背压期间跳过 ${count} 条`);
      }
    });
  }
}

function fail(message) {
  process.stderr.write(`${new Date().toISOString()} 错误: ${message}\n`);
  process.exit(1);
}

/** 进程级兜底：记日志后用非 0 退出码结束，交由监督者（launchd/systemd/daemon.js）重启。 */
function installProcessGuards(logsSkipped) {
  onLogsSkipped = logsSkipped;
  process.on('uncaughtException', (err) => fail(`未捕获异常: ${err?.stack ?? err}`));
  process.on('unhandledRejection', (reason) => fail(`未处理的 Promise 拒绝: ${reason?.stack ?? reason}`));
}

module.exports = { log, fail, installProcessGuards, DROP_LOG_INTERVAL_MS };
