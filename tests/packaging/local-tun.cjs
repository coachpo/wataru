'use strict';

// The moved bundle is the only module and executable search root in this test.
const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');
const { randomUUID, createHash } = require('node:crypto');
const { join, resolve } = require('node:path');
const { existsSync, readFileSync, writeFileSync } = require('node:fs');
const { test } = require('node:test');
const contents = resolve(process.argv[2]);
const helpers = join(contents, 'Helpers');
const scripts = join(contents, 'Resources/networking/local-tun');
const node = join(helpers, 'node');

function command(program, args, data) {
  return JSON.parse(execFileSync(program, args, {
    input: JSON.stringify(data) + '\n', timeout: 15000, encoding: 'utf8',
  }));
}

const preview = (config, host) =>
  command(node, [join(scripts, 'policy.js'), '--preview'], { config, host, port: 443 });

test('bundled rule parser, explicit mapping, local precedence and safe rejection', () => {
  const parser = join(helpers, 'rule-import');
  const source = [
    'rules:',
    '  - DOMAIN-SUFFIX,example.test,Transport',
    '  - MATCH,REJECT',
  ].join('\n');
  const args = { format: 'yaml', behavior: 'config', data: Buffer.from(source).toString('base64') };
  const compiled = command(parser, [], args);
  assert.equal(compiled.rules.length, 2);
  const subscriptionsPath = resolve('rules.json');
  const id = randomUUID();
  const entry = randomUUID();
  const sources = [{
    id, rules: compiled.rules, providers: [], allowResolve: false,
    mapping: { Transport: entry, REJECT: 'reject' },
  }];
  const config = {
    entries: [{ id: 'primary', port: 24001 }, { id: entry, port: 24002 }],
    fakeIP: true, domains: ['example.test', 'other.test'], defaultEntry: 'primary', subscriptionsPath,
    requireSubscriptions: true,
  };
  writeFileSync(subscriptionsPath, JSON.stringify({ version: 1, revision: randomUUID(), sources }));
  const mapped = preview(config, 'sub.example.test');
  assert.equal(mapped.sourceID, id);
  assert.equal(mapped.entryID, entry);
  assert.equal(preview(config, 'other.test').action, 'reject');
  config.profile = { mode: 'proxy', rules: [
    { id: 'manual', type: 'suffix', value: 'example.test', action: 'proxy', endpointID: 'primary' },
  ] };
  assert.equal(preview(config, 'sub.example.test').entryID, 'primary');
  assert.equal(preview(config, 'not-in-scope.test').action, 'reject');
  // Invalid requests must not enumerate any user processes, even in package tests.
  assert.deepEqual(command(join(helpers, 'LocalTunOwner'), [], {}), {});
});

test('first launch uses the signed offline database and generated groups without a cache', () => {
  const path = resolve('recommended.json');
  assert.equal(existsSync(path), false);
  const data = command(node, [join(scripts, 'recommended.js')], { action: 'status', path });
  const sha = createHash('sha256').update(readFileSync(join(contents, 'Resources/rules/database.json'))).digest('hex');
  assert.ok(data.ok && data.bundled && data.count > 0 && data.version && data.digest === sha);
  const entry = randomUUID();
  const config = {
    entries: [{ id: 'primary', port: 23001 }, { id: entry, port: 23002 }],
    fakeIP: true, domains: data.domains, defaultEntry: 'primary',
    groups: [{ id: 'auto', members: ['primary', entry], mode: 'auto' }],
    recommended: { enabled: true, proxy: 'group:auto', stable: entry, blockAds: false, path },
  };
  assert.equal(preview(config, 'api.openai.com').entryID, entry);
  assert.equal(preview(config, 'www.apple.com.cn').action, 'direct');
  assert.equal(preview(config, 'github.com').entryID, 'primary');
  assert.equal(existsSync(path), false);
});
