'use strict';

const assert = require('node:assert/strict');
const { createHash } = require('node:crypto');
const { once } = require('node:events');
const fs = require('node:fs');
const https = require('node:https');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');
const { CA, CERT, KEY, WRONG_CA } = require('../../core/test/fixtures/tls.js');
const { createPolicy, readDatabase, installDatabase, updateDatabase } = require('../../networking/policy');

const old = {
  version: '200001010000',
  geosite: { cn: ['old.test'], foreign: ['new.test'] },
  geoip: { cn: ['192.0.2.0/24'], foreign: ['203.0.113.0/24'] },
};

function storage(t) {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'twinferry-rules-'));
  t.after(() => fs.rmSync(directory, { recursive: true }));
  const file = path.join(directory, 'rules.json');
  installDatabase(file, old);
  return file;
}

// 公开发布格式的最小数据集：两字母区域按地址排序；专属服务商分组不是地理位置。
function message(tag, bytes) {
  assert.ok(bytes.length < 128);
  return Buffer.concat([Buffer.from([tag, bytes.length]), bytes]);
}

function prefix(bytes, length) {
  return message(0x12, Buffer.concat([message(0x0a, Buffer.from(bytes, 'hex')), Buffer.from([0x10, length])]));
}

function country(name, ...ranges) {
  return message(0x0a, Buffer.concat([message(0x0a, Buffer.from(name)), ...ranges]));
}

function release() {
  const files = {
    'direct-list.txt': Buffer.from('new.test\nfull:test.example\nregexp:.*\n'),
    'proxy-list.txt': Buffer.from('old.test\n'),
    'geoip.dat': Buffer.concat([
      country('FR', prefix('c0000280', 25), prefix('20010db8000200000000000000000000', 48)),
      country('CN', prefix('cb007100', 24), prefix('20010db8000100000000000000000000', 48)),
      country('US', prefix('c0000200', 25), prefix('cb007100', 28)),
      country('SERVICE', prefix('c6336400', 24)),
    ]),
  };
  const metadata = {
    tag_name: '200101010000',
    assets: Object.entries(files).map(([name, data], index) => ({
      id: index + 1, name, size: data.length, digest: 'sha256:' + createHash('sha256').update(data).digest('hex'),
    })),
  };
  return { metadata, files };
}

// 仅替换实际拨号地点和本次测试的信任根。所有请求仍经过 TLS、HTTP 响应解析和流式读取。
async function serve(t, { metadata, files }, intercept = () => {}, ca = CA) {
  const server = https.createServer({ key: KEY, cert: CERT }, async (request, response) => {
    const url = new URL(request.url, 'https://' + request.headers.host);
    assert.equal(request.headers['user-agent'], 'TwinFerry');
    if (url.href === 'https://api.github.com/repos/Loyalsoldier/v2ray-rules-dat/releases/latest') {
      return response.end(JSON.stringify(metadata));
    }
    const id = Number(url.pathname.split('/').at(-1));
    const { name } = metadata.assets.find((asset) => asset.id === id);
    if (url.hostname === 'release-assets.githubusercontent.com') {
      assert.equal(url.href, 'https://release-assets.githubusercontent.com/fixture/' + id);
    } else {
      assert.equal(url.href, 'https://api.github.com/repos/Loyalsoldier/v2ray-rules-dat/releases/assets/' + id);
    }
    assert.equal(request.headers.accept, 'application/octet-stream');
    assert.ok(Object.hasOwn(files, name));
    await intercept(name, request, response);
    if (!response.destroyed && !response.headersSent) response.end(files[name]);
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => {
    server.closeAllConnections();
    server.close();
  });
  const get = https.get;
  return t.mock.method(https, 'get', (url, options, receive) => {
    const remote = new URL(url);
    assert.equal(remote.protocol, 'https:');
    return get({
      ...options, ca, host: '127.0.0.1', port: server.address().port, servername: 'localhost',
      path: remote.pathname + remote.search, headers: { ...options.headers, Host: remote.host }, agent: false,
    }, receive);
  });
}

test('完整校验 GeoSite 和双栈 GeoIP 后一次替换；原快照、新快照与重开后的磁盘结果一致', async (t) => {
  const file = storage(t);
  const first = createPolicy({}, readDatabase(file));
  const oldInode = fs.statSync(file).ino;
  const data = release();
  const get = await serve(t, data);
  const updated = await updateDatabase(file);
  assert.equal(get.mock.callCount(), 4);
  assert.equal(updated.version, data.metadata.tag_name);
  assert.notEqual(fs.statSync(file).ino, oldInode);
  assert.equal(first.decide({ host: 'new.test' }).action, 'proxy');
  const copy = file + '.copy';
  fs.copyFileSync(file, copy);
  for (const handle of [updated, readDatabase(copy), readDatabase(file)]) {
    const { decide, version } = createPolicy({}, handle);
    assert.equal(version, data.metadata.tag_name);
    for (const host of ['new.test', 'a.new.test', 'test.example', '203.0.113.2', '2001:db8:1::1']) {
      assert.equal(decide({ host }).action, 'direct', host);
    }
    for (const host of ['old.test', '192.0.2.0', '192.0.2.255', '2001:db8:2::1']) {
      assert.equal(decide({ host }).action, 'proxy', host);
    }
    for (const host of ['sub.test.example', '198.51.100.1', 'unlisted.test']) {
      assert.equal(decide({ host }).action, 'auto', host);
    }
  }
  assert.equal((await updateDatabase(file)).version, updated.version);
  assert.equal(get.mock.callCount(), 5, '版本相同只取发行元数据');
});

test('分块响应错位时保留旧库，公开发行件中断后只补取失败块并按原顺序校验', async (t) => {
  const file = storage(t);
  const data = release();
  const name = 'direct-list.txt';
  const bytes = Buffer.from('new.test\n' + 'regexp:.*\n'.repeat(130_000) + 'last.test\n');
  data.files[name] = bytes;
  Object.assign(data.metadata.assets.find((entry) => entry.name === name), {
    size: bytes.length, digest: 'sha256:' + createHash('sha256').update(bytes).digest('hex'),
  });
  const ranges = new Map();
  let first = true;
  let disconnected = false;
  let redirects = 0;
  await serve(t, data, (asset, request, response) => {
    if (asset !== name) return;
    const [, from, to] = request.headers.range.match(/^bytes=(\d+)-(\d+)$/);
    const start = Number(from);
    const end = Number(to);
    if (request.headers.host === 'api.github.com') {
      redirects++;
      return response.writeHead(302, { Location: 'https://release-assets.githubusercontent.com/fixture/1' }).end();
    }
    ranges.set(start, (ranges.get(start) ?? 0) + 1);
    if (start > 0 && !disconnected) {
      disconnected = true;
      return response.destroy();
    }
    response.writeHead(206, {
      'Content-Range': 'bytes ' + (first ? start + 1 : start) + '-' + end + '/' + bytes.length,
    }).end(bytes.subarray(start, end + 1));
  });
  await assert.rejects(updateDatabase(file), /分块/);
  assert.equal(readDatabase(file).version, old.version);
  first = false;
  ranges.clear();
  const next = await updateDatabase(file);
  assert.equal(createPolicy({}, next).decide({ host: 'last.test' }).action, 'direct');
  assert.equal(disconnected, true);
  assert.equal(redirects, 2, '两次更新各一次重定向，后续分块复用临时 HTTPS 地址');
  assert.equal(ranges.get(0), 1);
  assert.equal([...ranges.values()].filter((count) => count === 2).length, 1);
});

test('错误摘要、HTTP 失败、无效版本与截断的数据都不能替换上次有效规则', async (t) => {
  const file = storage(t);
  const before = fs.readFileSync(file);
  const original = readDatabase(file);
  const data = release();
  let forbidden = false;
  await serve(t, data, (name, _request, response) => {
    if (name === 'proxy-list.txt' && forbidden) response.writeHead(403).end();
  });
  data.files['direct-list.txt'][0] ^= 1;
  await assert.rejects(updateDatabase(file), /完整性校验失败/);
  data.files['direct-list.txt'][0] ^= 1;
  forbidden = true;
  await assert.rejects(updateDatabase(file), /HTTP 403/);
  forbidden = false;
  const bytes = data.files['geoip.dat'].subarray(0, -1);
  data.files['geoip.dat'] = bytes;
  Object.assign(data.metadata.assets.find((entry) => entry.name === 'geoip.dat'), {
    size: bytes.length, digest: 'sha256:' + createHash('sha256').update(bytes).digest('hex'),
  });
  await assert.rejects(updateDatabase(file), /GeoIP/);
  data.metadata.tag_name = 'unversioned';
  await assert.rejects(updateDatabase(file), /版本/);
  for (const content of ['{', { ...old, version: '' }, { ...old, geosite: { cn: ['bad..test'], foreign: [] } },
    { ...old, geoip: { ...old.geoip, foreign: ['::/129'] } }, { ...old, format: 'twinferry.geo/1' }]) {
    assert.throws(() => installDatabase(file, content), { code: 'ERR_POLICY_DATABASE' });
  }
  assert.deepEqual(fs.readFileSync(file), before);
  assert.deepEqual(fs.readdirSync(path.dirname(file)), ['rules.json']);
  assert.equal(createPolicy({}, readDatabase(file)).version, original.version);
  assert.equal(createPolicy({}, readDatabase(file)).decide({ host: 'new.test' }).action, 'proxy');
});

test('取消下载不生效；迟到的旧版本不能回滚更晚完成的更新', async (t) => {
  const file = storage(t);
  const controller = new AbortController();
  const ready = Promise.withResolvers();
  const gate = Promise.withResolvers();
  let first = true;
  await serve(t, release(), async (name) => {
    if (name !== 'geoip.dat') return;
    if (first) {
      first = false;
      controller.abort();
      return;
    }
    ready.resolve();
    await gate.promise;
  });
  await assert.rejects(updateDatabase(file, { signal: controller.signal }), { name: 'AbortError' });
  assert.equal(readDatabase(file).version, old.version);
  const pending = updateDatabase(file);
  await ready.promise;
  const latest = { ...old, version: '200201010000' };
  installDatabase(file, latest);
  gate.resolve();
  assert.equal((await pending).version, latest.version);
  assert.equal(readDatabase(file).version, latest.version);
  assert.equal(createPolicy({}, readDatabase(file)).decide({ host: 'old.test' }).action, 'direct');
});

test('规则库更新禁止非 HTTPS 重定向和无限重定向', async (t) => {
  const file = storage(t);
  let location = 'http://release-assets.githubusercontent.com/fixture/1';
  await serve(t, release(), (name, _request, response) => {
    if (name === 'direct-list.txt') response.writeHead(302, { Location: location }).end();
  });
  await assert.rejects(updateDatabase(file), /重定向无效/);
  location = 'https://release-assets.githubusercontent.com/fixture/1';
  await assert.rejects(updateDatabase(file), /重定向无效/);
  assert.equal(readDatabase(file).version, old.version);
});

test('规则库更新不能绕过证书校验，证书错误不按连接中断重试', async (t) => {
  const file = storage(t);
  const get = await serve(t, release(), undefined, WRONG_CA);
  await assert.rejects(updateDatabase(file), (error) => error.cause?.code === 'UNABLE_TO_VERIFY_LEAF_SIGNATURE');
  assert.equal(get.mock.callCount(), 1);
  assert.equal(readDatabase(file).version, old.version);
});

test('收到响应头后取消也关闭在途 HTTPS 正文，不安装部分数据', { timeout: 5000 }, async (t) => {
  const file = storage(t);
  const controller = new AbortController();
  const started = Promise.withResolvers();
  const closed = Promise.withResolvers();
  await serve(t, release(), (name, _request, response) => {
    if (name !== 'proxy-list.txt') return;
    response.once('close', closed.resolve);
    response.write('o', started.resolve);
  });
  const pending = updateDatabase(file, { signal: controller.signal });
  await started.promise;
  controller.abort();
  await assert.rejects(pending, { name: 'AbortError' });
  await closed.promise;
  assert.equal(readDatabase(file).version, old.version);
});
