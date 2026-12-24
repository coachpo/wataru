'use strict';

const { spawn } = require('node:child_process');
const { PacketFrames, watchDrain } = require('./frames.js');
const { failure } = require('./protocol.js');

/** helper 独占非持久 TUN。未收到就绪帧时绝不向客户端报告成功。 */
async function openTun(mtu, config, signal) {
  const child = spawn(config.tunHelper, ['--mtu', String(mtu)], {
    env: {}, stdio: ['pipe', 'pipe', 'inherit'], signal,
  });
  const { stdin, stdout } = child;
  const ready = Promise.withResolvers();
  let active;
  const fail = (error) => {
    if (active) active.destroy(error);
    else ready.reject(error);
  };
  child.on('error', fail);
  stdin.on('error', fail);
  stdout.on('error', fail);
  stdout.once('end', () => {
    if (!active?.readableEnded) fail(failure('ERR_TUN_DEVICE', 'TUN 组件意外退出'));
  });
  const inspect = () => {
    const header = stdout.read(2);
    if (header === null) return;
    stdout.off('readable', inspect);
    if (header.length !== 2 || header.readUInt16BE() !== 0) fail(failure('ERR_TUN_DEVICE', 'TUN 就绪标志错误'));
    else ready.resolve();
  };
  stdout.on('readable', inspect);
  await ready.promise;
  if (stdout.destroyed || stdout.readableEnded || child.exitCode !== null) {
    throw failure('ERR_TUN_DEVICE', 'TUN 接口在交接前退出');
  }

  return (tunnel) => {
    active = tunnel;
    const toDevice = new PacketFrames('ip', mtu);
    const fromDevice = new PacketFrames('ip', mtu);
    toDevice.on('error', fail);
    fromDevice.on('error', fail);
    for (const source of [stdout, fromDevice, tunnel, toDevice]) {
      watchDrain(source, tunnel, config.stallTimeoutMs);
    }
    tunnel.once('close', () => {
      toDevice.destroy();
      fromDevice.destroy();
      stdin.destroy();
      stdout.destroy();
    });
    // stdout EOF 也可能由写入 TUN 失败导致。收到完整流、排空两侧且组件正常退出后才能回 END。
    let exited = false;
    const finish = () => {
      if (exited && fromDevice.readableEnded && !tunnel.destroyed) tunnel.end();
    };
    child.once('close', (code) => {
      if (tunnel.destroyed) return;
      if (code !== 0 || !stdin.writableFinished || !tunnel.readableEnded) {
        fail(failure('ERR_TUN_DEVICE', 'TUN 组件未正常完成转发'));
        return;
      }
      exited = true;
      finish();
    });
    fromDevice.once('end', finish);
    tunnel.pipe(toDevice).pipe(stdin);
    stdout.pipe(fromDevice).pipe(tunnel, { end: false });
  };
}

module.exports = { openTun };
