'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { X509Certificate, createPrivateKey } = require('node:crypto');
const { text } = require('node:stream/consumers');
const { createBridgeIdentity } = require('../src/client/bridge-identity.js');
const { bridgeSocket } = require('./fixtures/bridge.js');
const { temporary, desktop, profile, eventual } = require('./fixtures/routing-lab.js');

test('本机桥每次生成独立的回环服务器身份，不签发 CA 或客户端证书', () => {
  const identity = createBridgeIdentity();
  const leaf = new X509Certificate(identity.cert);
  assert.equal(leaf.raw.toString('base64'), identity.certificate);
  assert.ok(leaf.verify(leaf.publicKey));
  assert.ok(leaf.checkPrivateKey(createPrivateKey(identity.key)));
  assert.equal(leaf.ca, false);
  assert.equal(leaf.checkIP('127.0.0.1'), '127.0.0.1');
  assert.equal(leaf.checkIP('192.0.2.1'), undefined);
  assert.deepEqual(leaf.keyUsage, ['1.3.6.1.5.5.7.3.1']);
  assert.ok(leaf.validFromDate < new Date() && leaf.validToDate > new Date());
  const other = createBridgeIdentity();
  assert.ok(!leaf.checkPrivateKey(createPrivateKey(other.key)));
  assert.notEqual(identity.token, other.token);
});

async function probe(bridge) {
  const socket = await bridgeSocket(bridge);
  try {
    socket.write('{"kind":"probe"}\n');
    assert.deepEqual(JSON.parse(await text(socket)), { ok: true });
  } finally {
    socket.destroy();
  }
}

test('入口换代沿用同一监管者的本机身份，停止再启更换身份；控制快照不含私钥', { timeout: 20_000 }, async (t) => {
  const root = temporary(t);
  const control = await desktop(t, root, profile(root, 1, {
    capture: { mode: 'transparent' }, policy: { mode: 'direct' },
  }));
  const first = control.expected;
  assert.deepEqual(Object.keys(first.bridge).sort(), ['bridgePort', 'certificate', 'token']);
  await probe(first.bridge);
  process.kill(first.childPID, 'SIGKILL');
  const next = await eventual(async () => {
    const current = await control.snapshot();
    return current.state === 'listening' && current.runID !== first.runID && current;
  });
  assert.equal(next.supervisorID, first.supervisorID);
  assert.deepEqual(next.bridge, first.bridge);
  await probe(first.bridge);
  await control.send('stop', { expected: next });
  const fresh = await control.start();
  assert.notEqual(fresh.supervisorID, first.supervisorID);
  assert.notEqual(fresh.bridge.certificate, first.bridge.certificate);
  assert.notEqual(fresh.bridge.token, first.bridge.token);
  await assert.rejects(bridgeSocket({ ...fresh.bridge, token: first.bridge.token }), { code: 'ERR_BRIDGE_AUTH' });
  await probe(fresh.bridge);
  for (const snapshot of [first, next, fresh]) {
    assert.ok(!JSON.stringify(snapshot).includes('PRIVATE KEY'));
    assert.ok(!JSON.stringify(snapshot.events).includes(snapshot.bridge.token));
  }
});
