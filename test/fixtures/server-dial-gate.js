'use strict';

// 父进程通过 IPC 控制测试域名的 DNS 和拨号结果交付时机。
const dns = require('node:dns');
const net = require('node:net');
const tls = require('node:tls');
const mode = process.env.TUNNEL_TEST_DIAL_GATE;
const send = (type, extra = {}) => process.send?.({ type, ...extra });
const targetHost = 'cancel-target.test';
let releaseLookup;
let releaseConnect;

process.on('message', ({ type }) => {
  if (type === 'release-lookup') releaseLookup?.();
  if (type === 'release-connect') releaseConnect?.();
});

const originalLookup = dns.lookup;
dns.lookup = function lookup(hostname, options, callback) {
  if (hostname !== targetHost) return originalLookup.apply(this, arguments);
  const respond = () => {
    if (options.all) callback(null, [{ address: '127.0.0.1', family: 4 }]);
    else callback(null, '127.0.0.1', 4);
    send('lookup-released');
  };
  if (mode === 'dns') {
    releaseLookup = respond;
    send('lookup-held');
  } else {
    process.nextTick(respond);
  }
};

const originalCreateServer = tls.createServer;
tls.createServer = function createServer(...args) {
  const server = originalCreateServer.apply(this, args);
  // 只观察 TLSSocket，避免原始 TCP 和 TLS 包装层重复发送关闭通知。
  server.on('secureConnection', (socket) => socket.once('close', () => send('ingress-close')));
  return server;
};

const originalConnect = net.connect;
net.connect = function connect(options, ...args) {
  const socket = originalConnect.call(this, options, ...args);
  if (options.host === targetHost) socket.once('close', () => send('upstream-close'));
  return socket;
};

const dialModule = require('../../src/server/dial.js');
const originalDial = dialModule.dial;
dialModule.dial = async function dial(options) {
  if (options.host !== targetHost) return originalDial(options);
  try {
    const socket = await originalDial(options);
    if (mode === 'connect') {
      await new Promise((resolve) => { releaseConnect = resolve; send('connect-held'); });
    }
    return socket;
  } catch (err) {
    send('dial-rejected', { code: err.code });
    throw err;
  }
};
