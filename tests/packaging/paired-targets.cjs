'use strict';

// 只在隔离 Linux 的回环地址提供目标；允许 Mac 从管道拿到预期值，不向宿主发布端口。
const assert = require('node:assert/strict');
const { randomBytes } = require('node:crypto');
const { once } = require('node:events');
const { readdirSync } = require('node:fs');
const { createServer } = require('node:net');
const { query, response, address } = require('../dns/messages.js');

async function main() {
  assert.deepEqual(readdirSync('/sys/class/net'), ['lo']);
  const tag = randomBytes(16);
  const seen = [];
  const questions = [4, 6].map((version) => {
    const packet = query('pair.test', version === 4 ? 1 : 28, version);
    return [packet, response(packet, [address(version)])];
  });

  const echo = createServer({ allowHalfOpen: true }, (socket) => {
    // 等对端的 FIN，再从仍然打开的写半边返回本次实验的随机标记和全部正文。
    const chunks = [];
    socket.on('data', (data) => chunks.push(data));
    socket.on('end', () => {
      const body = Buffer.concat(chunks);
      seen.push(body.toString());
      socket.end(Buffer.concat([tag, body]));
    });
  });
  const dns = createServer((socket) => {
    let bytes = Buffer.alloc(0);
    socket.on('data', (data) => {
      bytes = Buffer.concat([bytes, data]);
      if (bytes.length < 2 || bytes.length < bytes.readUInt16BE() + 2) return;
      assert.equal(bytes.length, bytes.readUInt16BE() + 2);
      const [packet, answer] = questions.find(([q]) => q.equals(bytes.subarray(2)));
      seen.push(packet.readUInt16BE());
      const size = Buffer.alloc(2);
      size.writeUInt16BE(answer.length);
      socket.end(Buffer.concat([size, answer]));
    });
  });
  await Promise.all([[echo, 8080], [dns, 53]].map(([server, port]) => {
    server.listen(port, '127.0.0.1');
    return once(server, 'listening');
  }));
  console.log(JSON.stringify({ tag: tag.toString('base64'),
    questions: questions.map((pair) => pair.map((bytes) => bytes.toString('base64'))) }));
  process.stdin.resume();
  await once(process.stdin, 'end');
  await Promise.all([echo, dns].map((server) => new Promise((resolve) => server.close(resolve))));
  assert.deepEqual(seen, ['fixed', 'transparent', 4, 6]);
}

main().catch((error) => { console.error(error); process.exit(1); });
