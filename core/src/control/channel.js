'use strict';

const fs = require('node:fs');
const net = require('node:net');
const path = require('node:path');
const { once } = require('node:events');

function readPid(pidFile, source = pidFile) {
  let text;
  try {
    text = fs.readFileSync(source, 'utf8').trim();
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

// Node 未导出 O_EXLOCK。仅在这些系统上按 sys/fcntl.h 的值传给 open(2)。
const BSD_O_EXLOCK = 0x20;
const lockOnOpen = ['darwin', 'freebsd', 'openbsd', 'netbsd'].includes(process.platform);

function lockAddress(dev, ino) {
  // 只占用内核名字，不创建锁文件。目录别名、cwd 和临时目录均不参与归属判断。
  const name = `simple-tunnel-clean-${dev}-${ino}`;
  if (process.platform === 'linux' || process.platform === 'android') return `\0${name}`;
  if (process.platform === 'win32') return `\\\\.\\pipe\\${name}`;
  throw new Error(`当前平台不支持互斥清理失效的监管记录: ${process.platform}`);
}

async function clearStale(pidFile, pid, query) {
  const files = [];
  const locks = [];
  const acquire = async (file) => {
    // 持有旧文件使 inode 不可复用；文件锁或独占 IPC 名称均由内核在进程退出时释放。
    const flags = lockOnOpen ? fs.constants.O_RDONLY | fs.constants.O_NONBLOCK | BSD_O_EXLOCK : 'r';
    const fd = fs.openSync(file, flags);
    files.push(fd);
    const { dev, ino } = fs.fstatSync(fd, { bigint: true });
    if (!lockOnOpen) {
      const lock = net.createServer();
      locks.push(lock);
      lock.maxConnections = 0; // 仅用于互斥，不接收请求。
      lock.listen({ path: lockAddress(dev, ino), exclusive: true });
      await once(lock, 'listening');
    }
    return { dev, ino, fd };
  };
  try {
    const { dev, ino, fd } = await acquire(pidFile);
    // 同目录的不同角色可能留下同一 PID。只有复核前已存在的旧 socket 才能删除，
    // 并且多个清理者必须共享互斥，不能在另一清理者释放名字后误删新通道。
    const directory = path.dirname(pidFile);
    const address = path.join(directory, socketName(pid));
    const socketInfo = () => fs.lstatSync(address, { bigint: true, throwIfNoEntry: false });
    const stale = process.platform === 'win32' ? undefined : socketInfo();
    if (stale?.isSocket()) await acquire(directory);

    // 复用旧 PID 的新监管者可能已经在监听，只重查状态，不重发停止。
    if (await query()) throw new Error('监管状态已变化，请重新查询');
    const current = fs.statSync(pidFile, { bigint: true, throwIfNoEntry: false });
    if (current?.dev !== dev || current.ino !== ino || readPid(pidFile, fd) !== pid) {
      throw new Error('监管状态已变化，请重新查询');
    }
    if (stale?.isSocket()) {
      const socket = socketInfo();
      if (socket?.dev === stale.dev && socket.ino === stale.ino) fs.unlinkSync(address);
    }
    fs.unlinkSync(pidFile);
  } catch (err) {
    if (['EADDRINUSE', 'EAGAIN', 'EWOULDBLOCK'].includes(err.code)) {
      throw new Error('监管状态正在清理，请重新查询');
    }
    throw err;
  } finally {
    for (const lock of locks) lock.close();
    for (const fd of files) fs.closeSync(fd);
  }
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
