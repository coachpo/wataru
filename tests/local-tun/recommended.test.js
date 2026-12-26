'use strict';

const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const { createHash } = require('node:crypto');
const { once } = require('node:events');
const fs = require('node:fs');
const http = require('node:http');
const https = require('node:https');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');
const tls = require('node:tls');
const { CA, CERT, KEY } = require('../../core/test/fixtures/tls.js');
const { query } = require('../dns/messages.js');
const { createDecider } = require('../../networking/local-tun/policy.js');
const { createGroups } = require('../../networking/local-tun/groups.js');
const { createRecommended, manage } = require('../../networking/local-tun/recommended.js');

function storage(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'wataru-recommend-'));
  t.after(() => fs.rmSync(dir, { recursive: true }));
  return path.join(dir, 'recommended.json');
}

function hash(data) {
  return createHash('sha256').update(data).digest('hex');
}

function setup(file) {
  return {
    entries: [{ id: 'one', port: 11001 }, { id: 'two', port: 11002 }],
    groups: [{ id: 'byOrder', mode: 'fallback', members: ['two', 'one'] }],
    defaultEntry: 'direct',
    recommended: { enabled: true, proxy: 'group:byOrder', stable: 'one', path: file },
    fakeIP: true, domains: ['fixture.test', 'baidu.com', 'google.com', 'doubleclick.net',
      'openai.com', 'chatgpt.com'],
    networks: ['8.8.8.8', '114.114.114.114', '192.168.11.8', '2001:4860:4860::8888'],
  };
}

function preview(t, config) {
  const engine = createDecider(config, { preview: true });
  t.after(engine.close);
  return (host) => engine.dispatch({ host, port: 443 });
}

test('首次离线从应用资源加载同源快照，状态查询不新建缓存，重置不修改其他配置', async (t) => {
  const file = storage(t);
  const local = path.join(path.dirname(file), 'rules.json');
  fs.writeFileSync(local, 'local');
  const bytes = fs.readFileSync(require.resolve('../../rules/database.json'));
  const cli = (action, name = file) => {
    const child = spawnSync(process.execPath, [require.resolve('../../networking/local-tun/recommended.js')], {
      encoding: 'utf8', input: JSON.stringify({ action, path: name }), cwd: path.dirname(file),
    });
    assert.equal(child.status, 0, child.stderr);
    return JSON.parse(child.stdout);
  };
  const initial = cli('status');
  assert.equal(initial.ok, true);
  assert.equal(initial.bundled, true);
  assert.equal(initial.version, JSON.parse(bytes).version);
  assert.equal(initial.digest, hash(bytes));
  assert.ok(initial.count > 10000);
  assert.equal(initial.source, 'Loyalsoldier/v2ray-rules-dat');
  assert.equal(initial.url, 'https://api.github.com/repos/Loyalsoldier/v2ray-rules-dat/releases/latest');
  assert.ok(initial.domains.includes('chatgpt.com'));
  assert.ok(initial.domains.includes('bilibili.com'));
  assert.equal(fs.existsSync(file), false);
  assert.equal(cli('update').ok, false);
  assert.equal(cli('restore', local).ok, false);
  assert.deepEqual(cli('restore'), initial);
  assert.equal(fs.readFileSync(local, 'utf8'), 'local');
});

test('内网目标在推荐层直连，但不能把本机特殊域名纳入 Fake-IP 分域接管', async (t) => {
  const config = setup(storage(t));
  const smart = createRecommended(config, createGroups(config));
  for (const host of ['office.test.lan', 'printer.local', '192.168.11.8', 'fd00::1']) {
    assert.equal(smart.choose({ host }).destination, 'direct', host);
  }
  assert.throws(() => createDecider({ ...config, domains: ['test.lan'] }), { reason: 'invalid' });
  const engine = createDecider(config);
  t.after(engine.close);
  const packet = query('office.test.lan', 1, 1).toString('hex');
  assert.equal((await engine.dispatch({ id: 1, type: 'dns', packet })).action, 'reject');
});

test('直接使用离线推荐范围；Google AI 与广告特例优先于服务后缀，开发服务与大陆 Apple 分开', async (t) => {
  const config = setup(storage(t));
  config.domains = (await manage({ action: 'status', path: config.recommended.path })).domains;
  config.recommended.blockAds = true;
  const decide = preview(t, config);
  for (const [category, action, entry, hosts] of [
    ['ads', 'reject', undefined, ['adservice.google.com']],
    ['stable', 'proxy', 'one', ['gemini.google.com', 'generativelanguage.googleapis.com']],
    ['development', 'proxy', 'two', ['github.com', 'ghcr.io', 'hub.docker.com', 'registry-1.docker.io']],
    ['media', 'proxy', 'two', ['www.google.com', 'www.youtube.com', 'a.googlevideo.com']],
    ['apple-cn', 'direct', 'direct', ['apple.cn', 'www.apple.com.cn', 'www.icloud.com.cn']],
    ['direct', 'direct', 'direct', ['www.taobao.com', 'www.baidu.com', 'www.bilibili.com']],
  ]) {
    for (const host of hosts) {
      const result = await decide(host);
      assert.equal(result.ruleID, 'recommended:' + category, host);
      assert.equal(result.action, action, host);
      assert.equal(result.entryID, entry, host);
    }
  }
  assert.equal((await decide('www.apple.com')).reason, 'outside');
  assert.equal((await decide('notapple.cn')).reason, 'outside');
});

test('双入口推荐优先级：自定义覆盖、显式拦截、AI 稳定入口、内网大陆直连，境外及未分类保持代理', async (t) => {
  const config = setup(storage(t));
  const decide = preview(t, config);
  for (const host of ['www.baidu.com', '114.114.114.114', '192.168.11.8']) {
    assert.equal((await decide(host)).action, 'direct', host);
  }
  for (const host of ['www.google.com', '8.8.8.8', '2001:4860:4860::8888', 'new.fixture.test']) {
    const result = await decide(host);
    assert.equal(result.entryID, 'two', host);
    assert.equal(result.sourceID, 'recommended');
  }
  for (const host of ['API.OpenAI.com.', 'chatgpt.com']) assert.equal((await decide(host)).entryID, 'one');
  assert.notEqual((await decide('doubleclick.net')).action, 'reject');
  config.recommended.blockAds = true;
  config.profile = { rules: [{ id: 'local', type: 'domain', value: 'allow.doubleclick.net', action: 'direct' }] };
  const blocking = preview(t, config);
  assert.equal((await blocking('ads.doubleclick.net')).action, 'reject');
  assert.equal((await blocking('allow.doubleclick.net')).ruleID, 'local');
  assert.equal((await blocking('localhost')).action, 'reject');
});

test('未启用不改变默认策略；单入口可用；零入口与失效绑定不得转为直连', async (t) => {
  const config = setup(storage(t));
  config.recommended.enabled = false;
  assert.equal((await preview(t, config)('new.fixture.test')).action, 'direct');
  config.recommended.enabled = true;
  config.entries.pop();
  assert.equal((await preview(t, config)('new.fixture.test')).entryID, 'one');
  assert.throws(() => createDecider({ ...config, entries: [] }));
  for (const invalid of ['direct', 'reject', 'not-an-entry']) {
    assert.throws(() => createDecider({ ...config, recommended: { ...config.recommended, proxy: invalid } }));
  }
  config.activePath = path.join(path.dirname(config.recommended.path), 'active.json');
  fs.writeFileSync(config.activePath, '[]');
  assert.equal((await preview(t, config)('new.fixture.test')).action, 'reject');
});

function fixture(tag) {
  const files = {
    // 地域表中的冲突不能覆盖上层已有明确动作的服务。
    'direct-list.txt': Buffer.from('new.fixture.test\nfull:exact.fixture.test\ngithub.com\ngoogle.com\n'),
    'proxy-list.txt': Buffer.from('else.fixture.test\napple.com.cn\n'),
    // GeoIPList 两段有序的合成 IPv4 CIDR。
    'geoip.dat': Buffer.from('0a0e0a02434e12080a04c000020010180a0e0a02465212080a04cb0071001018', 'hex'),
  };
  const metadata = { tag_name: tag, assets: Object.entries(files).map(([name, data], index) => ({
    name, id: index + 1, size: data.length, digest: 'sha256:' + hash(data),
  })) };
  return { files, metadata };
}

async function serve(t, data) {
  const destinations = [];
  const server = https.createServer({ key: KEY, cert: CERT }, (req, res) => {
    if (req.url.endsWith('/latest')) {
      const publish = () => res.end(JSON.stringify(data.metadata));
      if (data.hold) return data.hold.resolve(publish);
      return publish();
    }
    const key = Number(req.url.split('/').at(-1));
    if (data.redirect && req.headers.host === 'api.github.com') {
      res.writeHead(302, { Location: data.redirect + '/' + key }).end();
    } else {
      const file = data.metadata.assets.find((entry) => entry.id === key);
      res.end(data.files[file.name]);
    }
  });
  const proxy = http.createServer();
  const sockets = new Set();
  for (const listener of [server, proxy]) {
    listener.on('connection', (socket) => {
      sockets.add(socket);
      socket.once('close', () => sockets.delete(socket));
      socket.on('error', () => {});
    });
    listener.listen(0, '127.0.0.1');
    await once(listener, 'listening');
  }
  t.after(() => {
    for (const socket of sockets) socket.destroy();
    proxy.close();
    server.close();
  });
  proxy.on('connect', (req, socket, head) => {
    destinations.push(req.url);
    assert.equal(head.length, 0);
    if (data.deny) return socket.end('HTTP/1.1 403 Forbidden\r\n\r\n');
    const remote = net.connect(server.address().port, '127.0.0.1', () => {
      socket.write('HTTP/1.1 200 Connection established\r\n\r\n');
      remote.pipe(socket).pipe(remote);
    });
    remote.on('error', () => socket.destroy());
    socket.on('close', () => remote.destroy());
  });
  // 代理实际收到 CONNECT。只为回环夹具替换信任根和证书中的服务名。
  const connect = tls.connect;
  t.mock.method(tls, 'connect', (options) => {
    assert.equal(options.rejectUnauthorized, true);
    assert.ok(destinations.includes(options.servername + ':443'));
    return connect({ ...options, ca: CA, servername: data.wrongName ? options.servername : 'localhost' });
  });
  return { port: proxy.address().port, destinations };
}

test('经指定入口更新、真实复用 TLS 与重定向，下一条连接热加载，恢复内置快照保留用户数据', async (t) => {
  const file = storage(t);
  const config = setup(file);
  config.physical4 = 6;
  config.physicalDNS = ['192.0.2.53'];
  const { dispatch, close } = createDecider(config, { resolve: async () => ['192.0.2.22'] });
  t.after(close);
  const response = await dispatch({ type: 'dns', packet: query('new.fixture.test', 1, 1).toString('hex'), id: 1 });
  const ip = Buffer.from(response.packet, 'hex').subarray(-4).join('.');
  const tcp = (id) => dispatch({ type: 'tcp', ip, id, port: 443 });
  const previous = await tcp(2);
  assert.equal(previous.port, config.entries[1].port);
  assert.equal(previous.target, 'new.fixture.test');
  const release = fixture('209901010000');
  release.redirect = 'https://release-assets.githubusercontent.com/fixture';
  const { port, destinations } = await serve(t, release);
  const result = await manage({ path: file, action: 'update', port });
  assert.equal(result.bundled, false);
  assert.equal(result.version, release.metadata.tag_name);
  assert.equal(result.digest, hash(fs.readFileSync(file)));
  assert.equal(result.count, 8);
  assert.ok(destinations.includes('api.github.com:443'));
  assert.ok(destinations.includes('release-assets.githubusercontent.com:443'));
  assert.equal((await tcp(3)).action, 'direct');
  assert.equal(previous.action, 'proxy');
  const fresh = preview(t, config);
  assert.equal((await fresh('new.fixture.test')).action, 'direct');
  assert.equal((await fresh('sub.exact.fixture.test')).action, 'proxy');
  const services = preview(t, { ...config, domains: result.domains });
  assert.equal((await services('www.apple.com.cn')).action, 'direct');
  assert.equal((await services('github.com')).entryID, 'two');
  assert.equal((await services('www.google.com')).entryID, 'two');
  assert.equal((await services('gemini.google.com')).entryID, 'one');
  const restored = await manage({ path: file, action: 'restore' });
  assert.equal(restored.bundled, true);
  assert.deepEqual(restored.domains, result.domains);
  assert.equal((await tcp(4)).action, 'proxy');
});

test('拒绝降级、伪造证书、越界重定向、错误清单和摘要，失败不替换上次有效表', async (t) => {
  const file = storage(t);
  const release = fixture('209901010000');
  const { port, destinations } = await serve(t, release);
  const update = () => manage({ path: file, action: 'update', port });
  await update();
  const saved = fs.readFileSync(file);
  release.metadata.tag_name = '209902010000';
  release.deny = true;
  await assert.rejects(update(), /代理建链失败/);
  release.deny = false;
  release.wrongName = true;
  await assert.rejects(update(), /ERR_TLS_CERT_ALTNAME_INVALID/);
  release.wrongName = false;
  release.redirect = 'https://127.0.0.1/private';
  await assert.rejects(update(), /下载地址/);
  assert.ok(destinations.every((target) => target === 'api.github.com:443'));
  release.redirect = null;
  release.files['proxy-list.txt'][0] ^= 1;
  await assert.rejects(update(), /完整性/);
  release.metadata.assets[0].size = 80 * 1024 * 1024;
  await assert.rejects(update(), /清单无效/);
  assert.deepEqual(fs.readFileSync(file), saved);
  const reader = preview(t, setup(file));
  assert.equal((await reader('new.fixture.test')).action, 'direct');
  const damaged = JSON.parse(saved);
  damaged.version = '209912312359';
  fs.writeFileSync(file, JSON.stringify(damaged));
  await assert.rejects(manage({ path: file, action: 'status' }), /摘要/);
  assert.equal((await reader('new.fixture.test')).action, 'direct');
  fs.writeFileSync(file, '{');
  await assert.rejects(manage({ path: file, action: 'status' }));
  assert.equal((await reader('new.fixture.test')).action, 'direct');
  assert.equal((await manage({ path: file, action: 'restore' })).bundled, true);
  assert.equal((await reader('new.fixture.test')).action, 'proxy');
});

test('下载期间恢复默认，迟到的结果不能覆盖用户刚恢复的规则', { timeout: 5000 }, async (t) => {
  const file = storage(t);
  const release = fixture('209901010000');
  const { port } = await serve(t, release);
  release.hold = Promise.withResolvers();
  const pending = manage({ path: file, action: 'update', port });
  const publish = await release.hold.promise;
  const restored = await manage({ path: file, action: 'restore' });
  publish();
  await assert.rejects(pending, /已更改/);
  assert.deepEqual(await manage({ path: file, action: 'status' }), restored);
});
