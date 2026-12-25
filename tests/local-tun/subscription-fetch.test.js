'use strict';

const { test } = require('node:test');
const assert = require('node:assert/strict');
const http = require('node:http');
const https = require('node:https');
const net = require('node:net');
const tls = require('node:tls');
const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const { spawnSync } = require('node:child_process');
const { once } = require('node:events');
const { download } = require('../../networking/local-tun/subscription-fetch.js');

const fixture = (name) => readFileSync(join(__dirname, '../../core/test/fixtures', name));
const cert = fixture('tls-server.pem');
const key = fixture('tls-server-key.pem');
const ca = fixture('tls-ca.pem');
const source = 'https://feed.example/list?auth=hidden';
const answer = (address = '1.1.1.1') => [{ address, family: 4 }];

// 只在回环地址上搭建 TLS 对端；实际接入 HTTPS 之前必须调用被测的 DNS 过滤器。
async function mock(t, respond, trust = ca) {
  const server = https.createServer({ cert, key }, respond);
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => { server.closeAllConnections(); server.close(); });
  return (url, opts, callback) => {
    assert.equal(url.hostname, 'feed.example');
    return https.get(url, {
      ...opts, port: server.address().port, ca: trust, servername: 'localhost',
      autoSelectFamily: false,
      lookup(host, options, report) {
        opts.lookup(host, options, (err, address) => {
          if (err) return report(err);
          assert.equal(address, '1.1.1.1');
          report(null, '127.0.0.1', 4);
        });
      },
    }, callback);
  };
}

test('rejects unsafe URLs before dial and never logs the subscription address', async () => {
  let calls = 0;
  for (const url of [
    'http://feed.example/', 'https://u:pass@feed.example/', 'file:///etc/hidden',
    'https://feed.example:8443/', 'https://localhost/', 'https://gateway.local/',
    'https://127.1/', 'https://0177.1/', 'https://[::1]/', 'https://[::ffff:7f00:1]/',
    'https://10.2.3.4/', 'https://169.254.169.254/', 'https://198.18.1.2/',
    'https://[fd00::1]/', 'https://[fe80::2]/', 'https://[64:ff9b::a00:1]/',
    'https://[2002:0a02:0304::]/', 'https://feed.example/#secret',
  ]) await assert.rejects(download(url, { get() { calls++; throw Error('unexpected'); } }));
  assert.equal(calls, 0);
  const run = spawnSync(process.execPath, [require.resolve('../../networking/local-tun/subscription-fetch.js')], {
    input: JSON.stringify({ url: 'https://u:pass@feed.example/?secret=hidden' }), encoding: 'utf8',
  });
  assert.equal(run.status, 0);
  assert.equal(run.stderr, '');
  assert.ok(JSON.parse(run.stdout).error);
  assert.doesNotMatch(run.stdout, /hidden|pass|feed\.example/);
});

test('allows same-origin hops only, never resends credentials or cookies, pins each resolved target', async (t) => {
  const seen = [];
  const get = await mock(t, (req, res) => {
    seen.push(req.url);
    assert.equal(req.headers.cookie, undefined);
    assert.equal(req.headers.authorization, undefined);
    if (req.url.startsWith('/list')) res.writeHead(302, { Location: '/next', 'Set-Cookie': 'token=spoof' }).end();
    else res.end('payload: []');
  });
  let calls = 0;
  const { data } = await download(source, { get, lookup: async () => { calls++; return answer(); } });
  assert.equal(data.toString(), 'payload: []');
  assert.equal(calls, 2);
  assert.deepEqual(seen, ['/list?auth=hidden', '/next']);
  calls = 0;
  await assert.rejects(download(source, {
    get, lookup: async () => ++calls === 1 ? answer() : [...answer(), ...answer('10.0.0.2')],
  }), /公网/);
  assert.equal(calls, 2);
  assert.equal(seen.length, 3);
});

test('rejects unapproved redirect, cycles, wrong certificates and incomplete responses', async (t) => {
  const lookup = async () => answer();
  for (const destination of ['https://other.example/secret', 'file:///tmp/x', 'http://feed.example/']) {
    let calls = 0;
    const get = await mock(t, (_, res) => { calls++; res.writeHead(301, { Location: destination }).end(); });
    await assert.rejects(download(source, { get, lookup }), /重定向/);
    assert.equal(calls, 1);
  }
  let calls = 0;
  const loop = await mock(t, (_, res) => { calls++; res.writeHead(307, { Location: '/again' }).end(); });
  await assert.rejects(download(source, { get: loop, lookup }), /重定向/);
  assert.equal(calls, 3);
  const untrusted = await mock(t, () => assert.fail('unknown CA was accepted'), fixture('tls-wrong-ca.pem'));
  await assert.rejects(download(source, { get: untrusted, lookup }), /证书/);
  const partial = await mock(t, (_, res) => res.writeHead(206).end('only part'));
  await assert.rejects(download(source, { get: partial, lookup }), /完整文件/);
});

test('limits declared and streamed bytes, compressed responses and request lifetime', async (t) => {
  const lookup = async () => answer();
  const max = 8 * 1024 * 1024;
  for (const respond of [
    (_, res) => res.writeHead(200, { 'Content-Length': max + 1 }).end('a'),
    (_, res) => { res.write(Buffer.alloc(max)); res.end('a'); },
  ]) await assert.rejects(download(source, { get: await mock(t, respond), lookup }), /8 MiB/);
  const encoded = await mock(t, (_, res) => res.writeHead(200, { 'Content-Encoding': 'gzip' }).end('ignored'));
  await assert.rejects(download(source, { get: encoded, lookup }), /原始/);
  const never = await mock(t, () => {});
  await assert.rejects(download(source, { get: never, lookup, signal: AbortSignal.timeout(100) }), /超时/);
});

test('ETag and date are conditional only for their exact origin resource', async (t) => {
  const date = 'Thu, 01 Jan 2026 10:11:12 GMT';
  const lookup = async () => answer();
  const sent = [];
  const get = await mock(t, (req, res) => {
    sent.push([req.headers['if-none-match'], req.headers['if-modified-since']]);
    if (sent.length === 2) return res.writeHead(304).end();
    if (sent.length === 3) return res.writeHead(302, { Location: '/next' }).end();
    res.writeHead(200, { ETag: 'W/"abc"', 'Last-Modified': date }).end('ok');
  });
  const { cache } = await download(source, { get, lookup });
  assert.deepEqual(cache, { etag: 'W/"abc"', lastModified: date });
  assert.deepEqual(await download(source, { get, lookup, cache }), { cache, notModified: true });
  assert.deepEqual((await download(source, { get, lookup, cache })).cache, {});
  assert.deepEqual(sent, [[undefined, undefined], ['W/"abc"', date], ['W/"abc"', date], [undefined, undefined]]);
  const bad = await mock(t, (_, res) => res.writeHead(304).end());
  await assert.rejects(download(source, { get: bad, lookup, cache: { etag: '"ok"\r\nCookie: bad' } }), /完整文件/);
});

async function localRoute(t, name, { refuse = false, privateRecord = false } = {}) {
  const requests = [];
  const queries = [];
  const service = https.createServer({ cert, key }, (req, res) => {
    if (req.headers.host === 'cloudflare-dns.com') {
      const url = new URL(req.url, 'https://cloudflare-dns.com/');
      assert.equal(req.headers.accept, 'application/dns-json');
      assert.equal(url.pathname, '/dns-query');
      assert.equal(url.searchParams.get('name'), 'feed.example');
      assert.doesNotMatch(req.url, /hidden|auth|list/);
      assert.equal(req.headers['if-none-match'], undefined);
      const type = url.searchParams.get('type') === 'A' ? 1 : 28;
      queries.push(type);
      const data = type === 1 ? '8.8.8.8' : (privateRecord ? 'fd00::12' : '2606:4700:4700::1111');
      res.end(JSON.stringify({ Status: 0, TC: false, Question: [{ name: 'feed.example.', type }], Answer: [{ type, data }] }));
    } else {
      assert.equal(req.headers.host, 'feed.example');
      assert.equal(req.url, '/list?auth=hidden');
      assert.equal(req.headers['if-none-match'], '"previous"');
      res.end(name);
    }
  });
  const proxy = http.createServer();
  proxy.on('connect', (req, client, head) => {
    assert.equal(head.length, 0);
    assert.doesNotMatch(JSON.stringify(req.headers), /hidden|auth|previous/);
    requests.push(req.url);
    if (refuse) return client.end('HTTP/1.1 403 Forbidden\r\n\r\n');
    const upstream = net.connect(service.address().port, '127.0.0.1', () => {
      client.write('HTTP/1.1 200 Connection Established\r\n\r\n');
      client.pipe(upstream).pipe(client);
    });
    client.on('error', () => upstream.destroy());
    upstream.on('error', () => client.destroy());
  });
  for (const server of [service, proxy]) {
    server.listen(0, '127.0.0.1');
    await once(server, 'listening');
    t.after(() => { server.closeAllConnections(); server.close(); });
  }
  return {
    queries, requests,
    options: {
      port: proxy.address().port, resolver: 'cloudflare', cache: { etag: '"previous"' },
      secure(opts) {
        assert.ok(['cloudflare-dns.com', 'feed.example'].includes(opts.servername));
        assert.equal(opts.rejectUnauthorized, true);
        assert.ok(opts.checkServerIdentity('', { subjectaltname: 'DNS:unrelated.example' }));
        return tls.connect({ ...opts, ca, servername: 'localhost', checkServerIdentity: tls.checkServerIdentity });
      },
      lookup: () => assert.fail('local lookup'),
      get: () => assert.fail('unselected direct connection'),
    },
  };
}

test('two explicitly selected CONNECT listeners carry both DoH and the pinned TLS download', async (t) => {
  const first = await localRoute(t, 'A');
  const second = await localRoute(t, 'B');
  for (const [server, expected] of [[first, 'A'], [second, 'B']]) {
    const { data } = await download(source, server.options);
    assert.equal(data.toString(), expected);
    assert.deepEqual(server.queries, [1, 28]);
    assert.deepEqual(server.requests, ['1.1.1.1:443', '1.1.1.1:443', '8.8.8.8:443']);
  }
});

test('refusing CONNECT, private DoH result, or missing approval cannot cause direct retries', async (t) => {
  const denied = await localRoute(t, 'denied', { refuse: true });
  await assert.rejects(download(source, denied.options), /未改为直连/);
  assert.deepEqual(denied.requests, ['1.1.1.1:443']);
  const unsafe = await localRoute(t, 'private', { privateRecord: true });
  await assert.rejects(download(source, unsafe.options), /公网/);
  assert.deepEqual(unsafe.requests, ['1.1.1.1:443', '1.1.1.1:443']);
  await assert.rejects(download(source, { ...unsafe.options, resolver: undefined }), /确认/);
  await assert.rejects(download('https://[::ffff:7f00:1]/', unsafe.options), /公网/);
  assert.equal(unsafe.requests.length, 2);
});
