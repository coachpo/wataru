'use strict';

// 公开、仅供测试的 CA / 私钥与凭据；不得用于真实部署。
const fs = require('node:fs');
const path = require('node:path');
const tls = require('node:tls');
const { once } = require('node:events');
const { ALPN_PROTOCOL } = require('../../src/tunnel/protocol.js');

const CA_FILE = path.join(__dirname, 'tls-ca.pem');
const CERT_FILE = path.join(__dirname, 'tls-server.pem');
const KEY_FILE = path.join(__dirname, 'tls-server-key.pem');
const EXPIRED_CERT_FILE = path.join(__dirname, 'tls-expired-server.pem');
const CA = fs.readFileSync(CA_FILE);
const CERT = fs.readFileSync(CERT_FILE);
const KEY = fs.readFileSync(KEY_FILE);
const WRONG_CA = fs.readFileSync(path.join(__dirname, 'tls-wrong-ca.pem'));
const EXPIRED_CERT = fs.readFileSync(EXPIRED_CERT_FILE);
const TOKEN = Buffer.from('fe3825be83c0b967daf649eba1c97577c50b793b4348de2edb90a68509c20335', 'hex');
const WRONG_TOKEN = Buffer.from('bc0c2421f18b3c4e66fa032aabbfbd59f80c1424ce185b49748a921897e23728', 'hex');
const TOKEN_TEXT = TOKEN.toString('base64url');

function serverOptions(extra = {}) {
  return {
    key: KEY, cert: CERT, minVersion: 'TLSv1.3', ALPNProtocols: [ALPN_PROTOCOL],
    allowHalfOpen: true, handshakeTimeout: 5000, ...extra,
  };
}

function clientOptions(port, extra = {}) {
  return {
    host: '127.0.0.1', port, ca: CA, servername: 'localhost', rejectUnauthorized: true,
    minVersion: 'TLSv1.3', ALPNProtocols: [ALPN_PROTOCOL], allowHalfOpen: true, ...extra,
  };
}

async function connectTls(port, extra = {}) {
  const socket = tls.connect(clientOptions(port, extra));
  socket.on('error', () => {});
  try {
    await once(socket, 'secureConnect');
    return socket;
  } catch (err) {
    socket.destroy();
    throw err;
  }
}

function clientConfig(port, connectTimeoutMs = 5000, extra = {}) {
  return { server: { host: '127.0.0.1', port }, ca: CA, servername: 'localhost', token: TOKEN, connectTimeoutMs, ...extra };
}

function childEnv(extra = {}) {
  const env = Object.fromEntries(Object.entries(process.env).filter(([name]) => !name.startsWith('TUNNEL_')));
  return { ...env, PATH: `${path.dirname(process.execPath)}${path.delimiter}${process.env.PATH ?? ''}`, TUNNEL_TOKEN: TOKEN_TEXT, ...extra };
}

function serverArgs(port, extra = []) {
  return ['server.js', '--host', '127.0.0.1', '--port', String(port), '--cert-file', CERT_FILE, '--key-file', KEY_FILE, ...extra];
}

function clientArgs(serverPort, port, extra = []) {
  return ['client.js', '--server', `127.0.0.1:${serverPort}`, '--port', String(port), '--ca-file', CA_FILE, '--server-name', 'localhost', ...extra];
}

module.exports = {
  CA, CERT, KEY, WRONG_CA, EXPIRED_CERT, CA_FILE, CERT_FILE, KEY_FILE, EXPIRED_CERT_FILE,
  TOKEN, WRONG_TOKEN, TOKEN_TEXT, serverOptions, clientOptions, connectTls,
  clientConfig, childEnv, serverArgs, clientArgs,
};
