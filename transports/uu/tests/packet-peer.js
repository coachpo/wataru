'use strict';

// The parent supplies raw length-prefixed packets and independently verifies
// the response. TCP FIN at the end of the fixture is not a UDP half-close.
const assert = require('node:assert/strict');
const path = require('node:path');
const { finished, pipeline } = require('node:stream/promises');
const { loadToken, loadClientTrust } = require(path.resolve('src/shared/config.js'));
const { openPacket } = require(path.resolve('src/packet/client.js'));

async function main() {
  const [port, caFile, tokenFile, specification] = process.argv.slice(2);
  const { cancel, ...request } = JSON.parse(specification);
  const config = {
    server: { host: '127.0.0.1', port: Number(port) },
    ...loadClientTrust({ caFile, servername: 'localhost' }),
    token: loadToken({ tokenFile }),
    heartbeatTimeoutMs: 6000,
  };
  const { capabilities } = await openPacket(config, { kind: 'probe' });
  assert.equal(capabilities[request.kind], true);
  const controller = new AbortController();
  const { stream, mtu } = await openPacket(config, { ...request, signal: controller.signal });
  if (request.kind === 'ip') assert.equal(mtu, request.mtu);
  if (cancel) {
    const closed = new Promise((resolve) => stream.once('close', resolve));
    const outcome = finished(stream, { cleanup: true });
    if (cancel === 'abort') {
      controller.abort();
      await assert.rejects(outcome, { code: 'ABORT_ERR' });
    } else {
      stream.destroy();
      await assert.rejects(outcome, { code: 'ERR_STREAM_PREMATURE_CLOSE' });
    }
    return closed;
  }
  await pipeline(process.stdin, stream, process.stdout);
}

main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
