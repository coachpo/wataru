'use strict';

const assert = require('node:assert/strict');
const net = require('node:net');
const test = require('node:test');
const { createPolicy } = require('../../networking/policy');

const database = {
  version: 'test',
  geosite: { cn: ['domestic.test', 'full:mirror.test'], foreign: ['overseas.test', '例子.测试'] },
  geoip: { cn: ['203.0.113.0/24', '2001:db8:1::/48'], foreign: ['192.0.2.0/24', '2001:db8:2::/48'] },
};

function rule(id, type, value, action, options) {
  return { id, type, value, action, ...options };
}

test('随包规则库离线识别大陆非 .cn 网站、境外网站和双栈 IP；未收录目标仍为未知', () => {
  const { decide, version } = createPolicy();
  assert.match(version, /^\d{12}$/);
  for (const host of ['www.baidu.com', 'Taobao.com.', 'music.qq.com', '114.114.114.114', '2400:3200::1']) {
    assert.equal(decide({ host }).action, 'direct', host);
  }
  for (const host of ['github.com', 'www.google.com', '8.8.8.8', '2001:4860:4860::8888']) {
    assert.equal(decide({ host }).action, 'proxy', host);
  }
  for (const host of ['not-classified.invalid', '192.0.2.1', '2001:db8::1']) {
    assert.equal(decide({ host }).action, 'auto', host);
  }
});

test('域名优先于 GeoIP；不把一个共享 IP 的域名和决策传播给另一目标', () => {
  const { decide } = createPolicy({}, database);
  for (const ip of ['203.0.113.22', '2001:db8:1::22']) {
    const abroad = decide({ host: 'shop.overseas.test', ip });
    assert.equal(abroad.action, 'proxy');
    assert.match(abroad.reason, /GeoSite/);
    assert.equal(decide({ host: 'shop.domestic.test', ip }).action, 'direct');
    const unknown = decide({ host: 'unk.test', ip });
    assert.equal(unknown.action, 'direct');
    assert.match(unknown.reason, /GeoIP/);
    assert.equal(decide({ host: ip }).action, 'direct');
  }
  assert.equal(decide({ host: 'domestic.test', ip: '192.0.2.80' }).action, 'direct');
  assert.equal(decide({ host: 'overseas.test', ip: '172.22.1.2' }).action, 'direct');
  assert.equal(decide({ host: 'notdomestic.test' }).action, 'auto');
  assert.equal(decide({ host: 'mirror.test' }).action, 'direct');
  assert.equal(decide({ host: 'image.mirror.test' }).action, 'auto');
  assert.equal(decide({ host: 'xn--fsqu00a.xn--0zwm56d' }).action, 'proxy');
});

test('五种模式和两个可选默认动作不混用，组件、回环及必要系统流量始终直连', () => {
  for (const [mode, domestic, abroad, unknown] of [
    ['smart', 'direct', 'proxy', 'auto'],
    ['proxy', 'proxy', 'proxy', 'proxy'],
    ['auto', 'auto', 'auto', 'auto'],
    ['custom', 'proxy', 'proxy', 'proxy'],
    ['direct', 'direct', 'direct', 'direct'],
  ]) {
    const { decide } = createPolicy({ mode }, database);
    assert.equal(decide({ host: 'domestic.test' }).action, domestic);
    assert.equal(decide({ host: 'overseas.test' }).action, abroad);
    assert.equal(decide({ host: 'other.test' }).action, unknown);
    assert.equal(decide({ host: 'component.test', component: true }).action, 'direct');
    for (const host of ['127.1', '127.3.2.1', '::1', '[::1]', '::ffff:7f00:1', 'localhost.', 'sub.localhost',
      '0.0.0.0', '::', '255.255.255.255', 'ff02::fb', '224.0.0.251']) {
      assert.equal(decide({ host }).action, 'direct', mode + ' ' + host);
    }
  }
  const custom = createPolicy({ mode: 'custom', defaultAction: 'direct', unknownAction: 'proxy' }, database);
  assert.equal(custom.decide({ host: 'other.test' }).action, 'direct');
  const smart = createPolicy({ unknownAction: 'proxy', defaultAction: 'direct' }, database);
  assert.equal(smart.decide({ host: 'other.test' }).action, 'proxy');
  for (const host of ['nas', 'server.lan', 'printer.local.', 'srv.internal', 'a.home.arpa', '_ssh._tcp.home.arpa',
    'fe80::a%en0', 'fc00::', 'fd00::1', '192.168.3.1', '10.0.0.1', '172.31.0.0', '100.64.0.7', '169.254.1.1']) {
    assert.equal(smart.decide({ host }).action, 'direct', host);
  }
  assert.equal(smart.decide({ host: '172.32.0.0' }).action, 'proxy');
});

test('应用标识、规则顺序、开关、出口和指定线路均可追溯；显式规则优先于默认与私网', () => {
  const override = rule('app', 'app', 'org.example.Product', 'proxy', { endpointID: 'exit', routeID: 'uu' });
  const reverse = rule('local', 'suffix', '.LAN', 'direct');
  const { decide } = createPolicy({ mode: 'direct', rules: [override, reverse] }, database);
  const target = { host: 'service.lan', app: override.value };
  assert.deepEqual(decide(target), {
    action: 'proxy', ruleID: 'app', reason: '用户规则 1 · app org.example.Product', endpointID: 'exit', routeID: 'uu',
  });
  assert.equal(decide({ host: 'service.lan' }).ruleID, 'local');
  assert.equal(decide({ host: 'service.lan', app: 'org.example.product' }).ruleID, 'local');
  assert.equal(createPolicy({ rules: [reverse, override] }, database).decide(target).action, 'direct');
  assert.equal(createPolicy({ rules: [{ ...override, enabled: false }] }, database).decide(target).action, 'direct');
  assert.equal(decide({ ...target, component: true }).action, 'direct');
  assert.equal(decide({ ...target, ip: '127.0.1.1' }).action, 'direct');
  assert.equal(decide({ ...target, host: '192.168.0.8' }).action, 'proxy');
});

test('精确、后缀和 GeoSite 只匹配完整标签；IPv4-mapped 和压缩 IPv6 不能绕过 IP 规则', () => {
  const { decide, conflicts } = createPolicy({ mode: 'auto', rules: [
    rule('exact', 'domain', '例子.测试', 'direct'),
    rule('suffix', 'suffix', '例子.测试.', 'proxy'),
    rule('site', 'geosite', 'foreign', 'direct'),
    rule('v6', 'ip', '2001:db8:2::8', 'direct'),
    rule('subnet', 'cidr', '2001:db8:2::f/124', 'proxy'),
    rule('address', 'ip', '192.0.2.7', 'direct'),
    rule('mapped', 'cidr', '::ffff:c000:200/125', 'proxy'),
    rule('geo', 'geoip', 'FOREIGN', 'direct'),
  ] }, database);
  assert.equal(decide({ host: 'XN--FSQU00A.xn--0zwm56d' }).ruleID, 'exact');
  assert.equal(decide({ host: 'a.例子.测试' }).ruleID, 'suffix');
  assert.equal(decide({ host: 'a.overseas.test' }).ruleID, 'site');
  assert.equal(decide({ host: '2001:0db8:2:0:0:0:0:8' }).ruleID, 'v6');
  assert.equal(decide({ host: '2001:db8:2::a' }).ruleID, 'subnet');
  assert.equal(decide({ ip: '2001:db8:2::10' }).ruleID, 'geo');
  assert.equal(decide({ host: '::ffff:192.0.2.7' }).ruleID, 'address');
  assert.equal(decide({ host: '::ffff:c000:206' }).ruleID, 'mapped');
  assert.equal(decide({ host: '192.0.2.8' }).ruleID, 'geo');
  assert.ok(conflicts.some((issue) => /1 与 2 .*冲突/.test(issue)));
  assert.ok(conflicts.some((issue) => /4 与 5 .*冲突/.test(issue)));
  assert.ok(conflicts.some((issue) => /7 与 8 .*冲突/.test(issue)));
});

test('拒绝歧义规则、未知分类和无效预览，不能悄悄落入默认策略', () => {
  for (const profile of [
    { mode: 'invalid' }, { unknownAction: 'try' }, { defaultAction: 'drop' },
    { rules: [rule('a', 'ip', '1.1.1.1', 'proxy'), rule('a', 'ip', '2.2.2.2', 'direct')] },
    { rules: [rule('a', 'domain', 'example.com', 'direct', { routeID: 'cf' })] },
    ...[['suffix', '*.example.com'], ['domain', 'https://example.com/'], ['ip', '192.0.2.1/32'],
      ['cidr', '::1'], ['cidr', '192.0.2.7/33'], ['cidr', '2001:db8::/129'], ['geoip', 'other'],
      ['geosite', 'undefined'], ['app', '']].map(([type, value]) => ({ rules: [rule('r', type, value, 'proxy')] })),
  ]) {
    assert.throws(() => createPolicy(profile, database), { code: 'ERR_POLICY' });
  }
  const { decide } = createPolicy({}, database);
  for (const target of [{}, { host: 'a..b' }, { host: 'user:pw@example.com' }, { host: 'a', ip: 'not-ip' }]) {
    assert.throws(() => decide(target), { code: 'ERR_POLICY_TARGET' });
  }
});

test('GeoSite 两组包含共同子域时报告用户规则冲突；默认仍以大陆分类优先', () => {
  const shared = { ...database, geosite: { cn: ['full:cdn.overseas.test'], foreign: ['overseas.test'] } };
  const target = { host: 'cdn.overseas.test' };
  assert.equal(createPolicy({}, shared).decide(target).action, 'direct');
  const custom = createPolicy({ rules: [
    rule('abroad', 'geosite', 'foreign', 'proxy'),
    rule('local', 'geosite', 'cn', 'direct'),
    rule('protected', 'suffix', 'dev.localhost', 'proxy'),
  ] }, shared);
  assert.ok(custom.conflicts.some((issue) => /1 与 2 .*冲突/.test(issue)));
  assert.ok(custom.conflicts.some((issue) => /3 涉及系统保留/.test(issue)));
  assert.equal(custom.decide(target).ruleID, 'abroad');
});

// 使用系统地址库解释最终交付给 Packet Tunnel 的 CIDR，避免复用策略引擎的比较代码。
function inRoutes(list) {
  const lookups = { 4: new net.BlockList(), 6: new net.BlockList() };
  for (const prefix of list) {
    const [base, mask] = prefix.split('/');
    const family = net.isIP(base);
    lookups[family].addSubnet(base, Number(mask), 'ipv' + family);
  }
  return (ip) => lookups[net.isIP(ip)].check(ip, 'ipv' + net.isIP(ip));
}

function capture(plan) {
  const included = inRoutes(plan.included);
  const excluded = inRoutes(plan.excluded);
  return (ip) => included(ip) && !excluded(ip);
}

test('接管前投影保留双栈优先级，涵盖区域、私网、例外孔洞和端点防环', () => {
  const rules = [
    rule('outer4', 'ip', '203.0.113.14', 'direct'),
    rule('outer6', 'cidr', '2001:db8:1::30/125', 'direct'),
    rule('special', 'ip', '203.0.113.17', 'direct'),
    rule('v4', 'cidr', '203.0.113.0/25', 'proxy'),
    rule('v6', 'cidr', '2001:db8:1::/121', 'proxy'),
    rule('override', 'ip', 'fd00::11', 'proxy'),
    rule('abroad', 'geoip', 'foreign', 'direct'),
  ];
  for (const profile of [{}, { mode: 'proxy' }, { mode: 'auto' }, { mode: 'direct' }, { mode: 'custom' },
    { unknownAction: 'direct' }]) {
    const { routes, decide } = createPolicy({ ...profile, rules }, database);
    const bypass = ['203.0.113.14', '2001:db8:1::30/125'];
    const plan = routes({ bypass });
    assert.deepEqual(plan.unsupported, []);
    const claimed = capture(plan);
    const outer = inRoutes(['203.0.113.14/32', '2001:db8:1::30/125']);
    const ips = ['127.0.0.1', '::1', '192.0.2.2', '2001:db8:2::ab', 'fd00::11', 'fd00::12', '198.51.100.1'];
    for (let i = 0; i < 256; i++) ips.push('203.0.113.' + i, '2001:db8:1::' + i.toString(16));
    for (const ip of ips) {
      assert.equal(claimed(ip), !outer(ip) && decide({ host: ip }).action !== 'direct', JSON.stringify(profile) + ip);
    }
  }
});

test('有效的强制代理规则与防环排除交叠时拒绝 TUN，包含两个地址族和 GeoIP 集合', () => {
  for (const [type, value, address] of [
    ['ip', '192.0.2.7', '::ffff:192.0.2.7'],
    ['ip', '2001:db8:2::7', '2001:db8:2::/64'],
    ['cidr', '203.0.113.0/25', '203.0.113.14'],
    ['cidr', '2001:db8:1::/121', '2001:db8:1::30/125'],
    ['geoip', 'foreign', '192.0.2.200'],
    ['geoip', 'cn', '2001:db8:1::7'],
  ]) {
    const force = rule('force', type, value, 'proxy');
    const bypass = [address];
    const allowed = rule('exception', address.includes('/') ? 'cidr' : 'ip', address, 'direct');
    const conflict = createPolicy({ rules: [force, allowed] }, database);
    assert.throws(() => conflict.routes({ bypass }), {
      code: 'ERR_POLICY_BYPASS_ROUTE', field: 'policy', message: /用户规则 1 .*防循环排除/,
    });
    const resolved = createPolicy({ rules: [allowed, force] }, database);
    assert.doesNotThrow(() => resolved.routes({ bypass }));
    assert.doesNotThrow(() => createPolicy({ rules: [{ ...force, enabled: false }] }, database).routes({ bypass }));
  }
  const { routes } = createPolicy({ rules: [
    rule('allowed', 'ip', '192.0.2.7', 'direct'),
    rule('rest', 'cidr', '192.0.2.0/24', 'proxy'),
  ] }, database);
  assert.throws(() => routes({ bypass: ['192.0.2.0/28'] }), {
    code: 'ERR_POLICY_BYPASS_ROUTE', message: /用户规则 2 /,
  });
  assert.equal(capture(routes({ bypass: ['127.0.0.1', '192.0.2.7'] }))('192.0.2.8'), true);
});

test('隧道 DNS 不得覆盖强制直连；高优先级 DNS 代理例外生效，默认分类不产生误报', () => {
  for (const [type, value, address] of [
    ['ip', '10.0.0.53', '10.0.0.53'],
    ['ip', 'fd00::53', 'fd00::53'],
    ['cidr', '10.0.0.0/8', '10.0.0.53'],
    ['cidr', 'fd00::/8', 'fd00::53'],
    ['geoip', 'cn', '203.0.113.5'],
    ['geoip', 'foreign', '2001:db8:2::53'],
  ]) {
    const direct = rule('local', type, value, 'direct');
    const allow = rule('dns', 'ip', address, 'proxy');
    const tunnelDNS = [address];
    const conflict = createPolicy({ rules: [direct, allow] }, database);
    assert.throws(() => conflict.routes({ tunnelDNS }), {
      code: 'ERR_POLICY_DNS_ROUTE', field: 'dnsServers', message: /用户规则 1 .*强制直连/,
    });
    const resolved = createPolicy({ rules: [allow, direct] }, database);
    assert.equal(capture(resolved.routes({ tunnelDNS }))(address), true);
    assert.equal(capture(createPolicy({}, database).routes({ tunnelDNS }))(address), true);
  }
});

test('隧道指定 DNS 优先于私网和大陆直连，回环、保留或与防环排除冲突时拒绝配置', () => {
  const tunnelDNS = ['10.0.0.53', 'fd00::53', '203.0.113.53', '2001:db8:1::53'];
  for (const mode of ['smart', 'direct']) {
    const { routes } = createPolicy({ mode }, database);
    const claimed = capture(routes({ tunnelDNS }));
    for (const ip of tunnelDNS) {
      assert.equal(claimed(ip), true, ip);
      assert.equal(claimed(ip.replace(/53$/, '54')), false, ip);
    }
    for (const ip of ['127.0.8.1', '::ffff:7f00:1', 'ff02::fb', '::1', '0.0.0.0', 'fd00::53', '10.0.0.53', 'dns.local']) {
      assert.throws(() => routes({ tunnelDNS: [ip], bypass: ['fd00::/8', '10.0.0.53'] }),
        { code: 'ERR_POLICY_DNS_ROUTE', field: 'dnsServers' });
    }
  }
});

test('地址式 TUN 不能声称应用、域名或指定出口生效，未启用规则不影响接管', () => {
  const { routes } = createPolicy({ mode: 'direct', rules: [
    rule('app', 'app', 'org.example.app', 'direct'),
    rule('domain', 'domain', 'example.test', 'proxy'),
    rule('site', 'geosite', 'foreign', 'direct'),
    rule('line', 'ip', '192.0.2.1', 'proxy', { routeID: 'uu' }),
    rule('endpoint', 'cidr', '2001:db8::/48', 'proxy', { endpointID: 'exit' }),
    rule('disabled', 'suffix', 'local', 'proxy', { enabled: false }),
  ] }, database);
  assert.deepEqual(routes().unsupported, ['app', 'domain', 'site', 'line', 'endpoint']);
  const direct = createPolicy({ mode: 'direct' }, database);
  assert.deepEqual(direct.routes(), { included: [], excluded: [], unsupported: [] });
});

test('全地址族直连不留下相互抵消的默认路由；仍可指定更高优先级的例外', () => {
  const rules = [rule('v4', 'cidr', '0.0.0.0/0', 'direct'), rule('v6', 'cidr', '::/0', 'direct')];
  const { routes } = createPolicy({ mode: 'proxy', rules }, database);
  assert.deepEqual(routes(), { included: [], excluded: [], unsupported: [] });
  const plan = createPolicy({ mode: 'proxy', rules: [rule('force', 'ip', '8.8.8.8', 'proxy'), ...rules] }, database).routes();
  const claimed = capture(plan);
  assert.equal(claimed('8.8.8.8'), true);
  assert.equal(claimed('8.8.8.7'), false);
  assert.equal(claimed('8.8.8.9'), false);
  assert.equal(claimed('2001:4860:4860::8888'), false);
});
