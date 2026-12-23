'use strict';

const fs = require('node:fs');
const net = require('node:net');
const path = require('node:path');

function readPid(pidFile) {
  let text;
  try {
    text = fs.readFileSync(pidFile, 'utf8').trim();
  } catch (err) {
    if (err.code === 'ENOENT') return null;
    throw err;
  }
  if (!/^[1-9]\d*$/.test(text)) throw new Error(`pid 文件内容无效: ${pidFile}`);
  return Number(text);
}

function socketName(pid) {
  return `.simple-tunnel-${pid}.sock`;
}

function clearStale(pidFile, pid) {
  // 连接控制通道期间可能已有另一个启动者写入了新的 PID。
  if (readPid(pidFile) !== pid) throw new Error('监管状态已变化，请重新查询');
  if (process.platform !== 'win32') {
    const address = path.join(path.dirname(pidFile), socketName(pid));
    if (fs.lstatSync(address, { throwIfNoEntry: false })?.isSocket()) fs.unlinkSync(address);
  }
  fs.unlinkSync(pidFile);
}

/** 服务端在状态目录中监听，避免 macOS 将过长的 Unix socket 路径截断。 */
function controlAddress(pid) {
  return process.platform === 'win32' ? `\\\\.\\pipe\\simple-tunnel-${pid}` : `./${socketName(pid)}`;
}

function connectControl(pidFile, pid) {
  const cwd = process.cwd();
  const dir = path.dirname(pidFile);
  if (process.platform === 'win32' || dir === cwd) return net.connect(controlAddress(pid));
  // libuv 发起 Unix connect 时就解析相对路径；绝不能把 cwd 的恢复推迟到异步应答。
  process.chdir(dir);
  try {
    return net.connect(controlAddress(pid));
  } finally {
    process.chdir(cwd);
  }
}

module.exports = { readPid, clearStale, controlAddress, connectControl };
