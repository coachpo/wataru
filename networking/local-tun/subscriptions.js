'use strict';

const fs = require('node:fs');
const { isAbsolute } = require('node:path');
const { provider, condition, indexed, match } = require('./subscriptions-match.js');

// 此处只读取 Wataru 编译的单文件快照，不执行来源中的 URL、路径、策略组定义或程序。
const MAX_BYTES = 48 * 1024 * 1024;
const UUID = /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/i;

class InvalidSubscription extends Error {
  constructor(message, sourceID, line) {
    super(message);
    this.reason = 'subscription_invalid';
    this.sourceID = sourceID;
    this.line = line;
  }
}

function object(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function fields(data, keys) {
  return object(data) && Object.keys(data).every((key) => keys.includes(key));
}

function identifier(value) {
  return typeof value === 'string' && UUID.test(value);
}

function text(value, length) {
  return typeof value === 'string' && !!value && !/[\x00-\x1f\x7f]/.test(value) &&
    Buffer.byteLength(value) <= length;
}

function sourceRules(source, validateTarget, budget) {
  const { id, rules, providers, mapping, allowResolve } = source;
  function error(message, line) {
    throw new InvalidSubscription(message, id, line);
  }
  if (!fields(source, ['id', 'allowResolve', 'rules', 'providers', 'mapping']) ||
      !object(mapping) || typeof allowResolve !== 'boolean' || !Array.isArray(providers) || providers.length > 32) {
    error('订阅快照中的来源字段无效');
  }
  function checkRules(items, main) {
    if (!Array.isArray(items) || !items.length || items.length > 100_000) error('规则数量超出支持范围');
    budget.count -= items.length;
    if (budget.count < 0) error('订阅的总规则数超过限制');
    const keys = ['type', 'value', 'noResolve', 'line'];
    if (main) keys.push('policy');
    for (const rule of items) {
      if (!Number.isSafeInteger(rule?.line) || rule.line < 1) error('规则行号无效');
      if (!fields(rule, keys) || typeof rule.noResolve !== 'boolean' || !text(rule.type, 32) ||
          !(main && rule.type === 'MATCH' && rule.value === '' || text(rule.value, 512)) ||
          (main && !text(rule.policy, 128))) error('规则字段无效', rule.line);
      // 展开为逐标签索引、端口区间或字符匹配时，原始字节数不能代表内存与单次匹配的成本。
      if (rule.type === 'DOMAIN-SET' && rule.value.includes('*')) budget.labels -= rule.value.split('.').length;
      if (rule.type === 'DST-PORT' || rule.type === 'SRC-PORT') budget.ports -= rule.value.split('/').length;
      if (rule.type.endsWith('-WILDCARD')) budget.globs -= rule.value.length;
      if (budget.labels < 0 || budget.ports < 0 || budget.globs < 0) error('通配符或端口区间总量超限', rule.line);
    }
  }
  checkRules(rules, true);
  const sets = new Map();
  for (const entry of providers) {
    if (!fields(entry, ['name', 'behavior', 'rules']) || !text(entry.name, 128) || sets.has(entry.name)) {
      error('规则集字段无效或名称重复');
    }
    checkRules(entry.rules, false);
    sets.set(entry.name, provider(entry, error));
  }

  const used = new Set();
  const compiled = rules.map((rule) => {
    const { policy, line } = rule;
    const target = Object.hasOwn(mapping, policy) && mapping[policy];
    if (!text(target, 128) || (policy === 'DIRECT' && target !== 'direct') ||
        (policy === 'REJECT' && target !== 'reject')) error('缺少策略映射或内置动作被替换', line);
    if (!used.has(policy)) {
      try {
        if (validateTarget(target) !== true) error('策略映射不可用', line);
      } catch { error('请重新关联本机入口或启用的策略组', line); }
      used.add(policy);
    }
    const item = condition(rule, sets, error);
    if (!allowResolve && (item.resolve || item.set?.requiresDNS && !item.noResolve)) {
      error('此地址规则可能触发物理 DNS 查询。请确认允许解析或改用 no-resolve。', line);
    }
    return { ...item, decision: { sourceID: id, ruleID: String(line), target } };
  });
  if (Object.keys(mapping).length !== used.size) error('策略映射含多余的目标');
  return indexed(compiled);
}

function compile(snapshot, validateTarget) {
  if (!fields(snapshot, ['version', 'revision', 'sources']) || snapshot.version !== 1 ||
      !identifier(snapshot.revision) || !Array.isArray(snapshot.sources) || snapshot.sources.length > 50) {
    throw new InvalidSubscription('订阅快照格式、版本或来源数量无效');
  }
  const ids = new Set();
  const compiled = [];
  const budget = { count: 500_000, labels: 500_000, ports: 500_000, globs: 131_072 };
  for (const source of snapshot.sources) {
    if (!identifier(source?.id) || ids.has(source.id)) throw new InvalidSubscription('订阅标识无效或重复');
    ids.add(source.id);
    for (const rule of sourceRules(source, validateTarget, budget)) compiled.push(rule);
  }
  return compiled;
}

function fingerprint(stat) {
  return [stat.dev, stat.ino, stat.mtimeNs, stat.ctimeNs, stat.size].join(':');
}

function readSnapshot(file, expected) {
  const { O_RDONLY, O_NOFOLLOW, O_NONBLOCK } = fs.constants;
  const fd = fs.openSync(file, O_RDONLY | O_NOFOLLOW | O_NONBLOCK);
  try {
    const stat = fs.fstatSync(fd, { bigint: true });
    if (!stat.isFile() || stat.size > MAX_BYTES || fingerprint(stat) !== expected) {
      throw new InvalidSubscription('订阅快照不可用或过大');
    }
    const data = fs.readFileSync(fd);
    if (BigInt(data.length) !== stat.size || fingerprint(fs.fstatSync(fd, { bigint: true })) !== expected) {
      throw new InvalidSubscription('读取期间订阅已改变');
    }
    return JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(data));
  } finally { fs.closeSync(fd); }
}

/** GUI 通过原子替换发布。每条新流只取一个完整版本；在途的解析和已交接连接不迁移。 */
function subscriptions({ subscriptionsPath: file, requireSubscriptions = false }, { validateTarget }) {
  if (!isAbsolute(file)) throw new InvalidSubscription('订阅快照路径无效');
  let active;
  let observed;
  let lastError;
  function load() {
    try {
      const stat = fs.lstatSync(file, { bigint: true, throwIfNoEntry: false });
      if (!stat && observed === undefined && !requireSubscriptions) return;
      if (!stat) throw new InvalidSubscription('订阅快照缺失');
      const next = fingerprint(stat);
      if (next === observed) return;
      observed = next;
      const current = compile(readSnapshot(file, next), validateTarget);
      if (!active && requireSubscriptions && !current.length) throw new InvalidSubscription('缺少启用的订阅');
      active = current;
      lastError = undefined;
    } catch (error) {
      lastError = error instanceof InvalidSubscription ? error : new InvalidSubscription('无法读取订阅快照');
      if (!active) throw lastError;
    }
  }
  load();
  return {
    get lastError() { return lastError; },
    async match(input) {
      load();
      if (active?.length) return match(active, input);
      if (!active && lastError) throw lastError;
    },
  };
}

async function validateInput() {
  const chunks = [];
  let size = 0;
  for await (const chunk of process.stdin) {
    size += chunk.length;
    if (size > MAX_BYTES + 65536) throw new InvalidSubscription('候选订阅快照过大');
    chunks.push(chunk);
  }
  const { snapshot, targets } = JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(Buffer.concat(chunks)));
  if (!Array.isArray(targets) || !targets.every((target) => text(target, 128))) {
    throw new InvalidSubscription('本机目标列表无效');
  }
  const choices = new Set(['direct', 'reject', ...targets]);
  compile(snapshot, (target) => choices.has(target));
}

if (require.main === module && process.argv[2] === '--validate') {
  validateInput().then(() => process.stdout.write('{"valid":true}\n'), (err) => {
    const detail = err instanceof InvalidSubscription ? err : new InvalidSubscription('候选订阅数据无效');
    process.stdout.write(JSON.stringify({
      valid: false, error: detail.message, sourceID: detail.sourceID, line: detail.line,
    }) + '\n');
    process.exitCode = 1;
  });
}

module.exports = { subscriptions };
