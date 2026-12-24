'use strict';

// 仅预载到测试创建的监管者。fd 4 通知父进程，避免依赖日志和调度时序。
const fs = require('node:fs');
const net = require('node:net');
const pidFile = process.env.TUNNEL_TEST_PID_FILE;

if (pidFile) {
  const unlink = fs.unlinkSync;
  fs.unlinkSync = function (file) {
    if (file === pidFile) {
      fs.writeSync(4, 'paused');
      fs.readFileSync(0);
    }
    return unlink(file);
  };
} else {
  // 只延迟第一次失效查询。此后必须能通过真实控制通道复核被复用的 PID。
  const connect = net.connect;
  net.connect = function () {
    net.connect = connect;
    const socket = new net.Socket();
    const release = () => {
      process.off('message', release);
      process.off('disconnect', release);
      socket.destroy(Object.assign(new Error('失效控制通道'), { code: 'ENOENT' }));
    };
    process.once('message', release);
    process.once('disconnect', release);
    fs.writeSync(4, 'paused');
    return socket;
  };
}
