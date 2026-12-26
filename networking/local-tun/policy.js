'use strict';

const { createInterface } = require('node:readline');
const { readFileSync } = require('node:fs');
const { isIP } = require('node:net');
const { createGroups } = require('./groups.js');
const { createRules, validID } = require('./rules.js');
const { createNames, fail } = require('./names.js');
const { startOwner } = require('./owner.js');
const { dnsCommands } = require('./dns-cache.js');

function validPort(port) {
  return Number.isInteger(port) && port > 0 && port <= 65535;
}

// 仅为当次控制台的连接列表生成，不能复用诊断日志或透传进程查询原文。
function origin({ id, port, ip, srcIP, srcPort }, host, group, owner, dnsMethod, resolvedIP) {
  const data = { event: 'origin', id, host, port, ip, dnsMethod };
  if (isIP(srcIP) && !srcIP.includes('%') && validPort(srcPort)) {
    data.sourceIP = srcIP;
    data.sourcePort = srcPort;
  }
  if (isIP(resolvedIP)) data.resolvedIP = resolvedIP;
  if (typeof group === 'string' && /^group:[A-Za-z0-9_-]{1,128}$/.test(group)) data.groupID = group;
  if (['socket', 'unknown', 'forwarder'].includes(owner?.originStatus)) {
    data.originStatus = owner.originStatus;
    if (owner.originStatus !== 'socket') return data;
  }
  const name = owner?.process;
  if (typeof name === 'string' && name.trim() && Buffer.byteLength(name) <= 255 && !/[/\\\p{Cc}]/u.test(name)) {
    data.process = name;
  }
  for (const field of ['bundle', 'signingID', 'parentBundle']) {
    if (typeof owner?.[field] === 'string' && /^[A-Za-z0-9._-]{1,255}$/.test(owner[field])) data[field] = owner[field];
  }
  if (Number.isInteger(owner?.pid) && owner.pid > 0) data.pid = owner.pid;
  if (typeof owner?.processPath === 'string' && owner.processPath.startsWith('/') &&
      !/\p{Cc}/u.test(owner.processPath) && Buffer.byteLength(owner.processPath) <= 1024) data.processPath = owner.processPath;
  if (typeof owner?.appName === 'string' && !/[/\\\p{Cc}]/u.test(owner.appName) &&
      Buffer.byteLength(owner.appName) <= 255) data.appName = owner.appName;
  return data;
}

// 运行时清单只撤回或恢复本代已审核的同一对入口和端口，不允许添加代理或改投新地址。
function activeEntries(path, entries) {
  if (!path) return new Set(entries.keys());
  try {
    const active = new Set();
    for (const { id, port } of JSON.parse(readFileSync(path, 'utf8'))) {
      if (entries.has(id) && entries.get(id) === port) active.add(id);
    }
    return active;
  } catch { fail('no_entry'); }
}

// 监听归属由 GUI 在本代启动前确认。运行时只可撤回，不可把旧入口关联到新 PID。
function workerProofs(config, entries) {
  if (!Array.isArray(config.workerProof)) fail('invalid');
  const proofs = new Map();
  for (const { id, pid, openedAtMs } of config.workerProof) {
    if (!entries.has(id) || proofs.has(id) || !Number.isInteger(pid) || pid < 1 || pid > 2147483647 ||
        !Number.isSafeInteger(openedAtMs) || openedAtMs < 1) fail('invalid');
    proofs.set(id, { verifyPID: pid, openedAtMs });
  }
  if (proofs.size !== entries.size) fail('invalid');
  return proofs;
}

function createDecider(config, { preview = false, event = () => {}, identify, ...options } = {}) {
  const entries = new Map();
  const ids = new Map();
  for (const { id, port, host = '127.0.0.1' } of config.entries) {
    if (!validID(id) || id === 'reject' || id === 'direct' || id.startsWith('group:') || !validPort(port) ||
        host !== '127.0.0.1' || entries.has(id) || ids.has(port)) fail('invalid');
    entries.set(id, port);
    ids.set(port, id);
  }
  const groups = createGroups(config, options);
  const protect = !preview && (config.protectForwarders === true || config.workerProof !== undefined);
  const proofs = protect ? workerProofs(config, entries) : undefined;
  const ourPIDs = new Set(proofs && Array.from(proofs.values(), (worker) => worker.verifyPID));
  const rulesFor = createRules(config, groups, { preview, event });
  const names = createNames(config, options);
  const subs = config.subscriptionsPath && require('./subscriptions.js').subscriptions(config, {
    validateTarget: (target) => target === 'reject' || groups.validate(target),
  });
  const recommended = config.recommended?.enabled && require('./recommended.js').createRecommended(config, groups);
  let helper;
  const inflight = new Map();
  const origins = new Set();
  const stopDNS = !preview && config.activity === true && config.dnsControlPath
    ? dnsCommands(config.dnsControlPath, names, event) : undefined;

  // SOCKS 问候只证明协议相符。交付真实目标之前，按服务端方向检查已经接受的连接，
  // 防止监听退出、同一端口被另一进程重用时误交目标。核对不到或核对期间撤回都拒绝。
  async function verify({ id, port, peerPort }) {
    const denied = { id, action: 'reject' };
    const entry = ids.get(port);
    const proof = proofs?.get(entry);
    if (!proof || !validPort(peerPort) || peerPort === port) return denied;
    const permitted = () => activeEntries(config.activePath, entries).has(entry);
    try {
      if (!permitted()) return denied;
      helper ??= startOwner(config.ownerHelper);
      const verified = await helper.verify({
        ...proof, srcIP: '127.0.0.1', srcPort: port, ip: '127.0.0.1', port: peerPort,
      });
      if (verified && permitted()) return { id, action: 'verified' };
    } catch { /* 错误或未知仍按拒绝处理。 */ }
    return denied;
  }

  function report({ id, port, success, latencyMs, unavailable }) {
    const current = inflight.get(id);
    if (!current || current.ports[0] !== port || typeof success !== 'boolean' ||
        !Number.isFinite(latencyMs) || latencyMs < 0) return;
    const entryID = ids.get(port) ?? 'direct';
    if (success || unavailable === true) groups.report(entryID, { id, ok: success, latencyMs, target: current.destination });
    // 仅本地 SOCKS 监听不可达时 Rust 才能尝试下一个候选；目标错误不能改变入口健康状态。
    current.ports.shift();
    if (success || !unavailable || !current.ports.length) {
      inflight.delete(id);
      clearTimeout(current.timer);
    }
    event({ event: 'result', id, entryID, success, latencyMs });
  }

  async function tcp(request) {
    const { id, port } = request;
    const openedAtMs = Date.now();
    const decision = {};
    let attribution;
    let host;
    let group;
    function finish(action, fields = {}) {
      if (preview) return { action, ...decision };
      event({ event: 'decision', id, action, ...decision });
      if (attribution) {
        const dnsMethod = action === 'reject' ? 'none' : isIP(host) ? 'ip' :
          action === 'proxy' ? 'proxy' : names.mode(host);
        const resolvedIP = action === 'direct' ? fields.target : undefined;
        const job = attribution.then((owner) => event(origin(request, host, group, owner, dnsMethod, resolvedIP)));
        origins.add(job);
        job.finally(() => origins.delete(job));
      }
      return { id, action, ...fields };
    }
    try {
      if (!validPort(port)) fail('invalid');
      const rules = rulesFor(id);
      let ownerRequest;
      async function getOwner() {
        if (preview) return { process: request.process, bundle: request.bundle };
        if (!identify) helper ??= startOwner(config.ownerHelper);
        ownerRequest ??= (identify ?? helper.identify)({ ...request, openedAtMs });
        const owner = await ownerRequest;
        // 即使命令名看起来像普通 Node，也不能把本代已登记的代理内核当作用户程序。
        return ourPIDs.has(owner?.pid) ? { originStatus: 'forwarder' } : owner;
      }
      if (!preview && config.activity === true && isIP(request.ip) && !request.ip.includes('%')) {
        host = request.ip;
        // 防回环和来源规则需要等候；单纯展示时，迟到结果按原请求号归属。
        attribution = getOwner().catch(() => ({}));
      }
      const target = preview ? names.preview(request.host) : names.identify(request.ip);
      host = target.host;
      if (protect) {
        const owner = await getOwner();
        if (owner?.originStatus === 'forwarder') fail('loop');
        if (owner?.originStatus !== 'socket' || !Number.isInteger(owner.pid) || owner.pid <= 0 ||
            owner.pid > 2147483647 || !owner.process) fail('owner_unknown');
      }
      // 按 IP 规则判定时查过的域名，若选中直连，继续使用同一次解析，避免重查改变落点。
      let resolved;
      function resolve(host, family) {
        if (preview) fail('resolution_required');
        if (host !== target.host || family !== target.family) fail('invalid');
        return resolved ??= names.physical(host, family).then(([ip]) => ip);
      }
      const context = { ...target, port, srcPort: request.srcPort, owner: {}, preview, getOwner, resolve };
      let { destination, ruleID, reason } = await rules.choose(context);
      if (subs && !ruleID) {
        const match = await subs.match(context);
        if (match) {
          if (!validID(match.sourceID) || !validID(match.ruleID)) fail('invalid');
          decision.sourceID = match.sourceID;
          ruleID = match.ruleID;
          destination = match.target;
          reason = 'rule';
        }
      }
      if (recommended && !ruleID) {
        const match = recommended.choose(context);
        if (match) {
          if (!validID(match.sourceID) || !validID(match.ruleID)) fail('invalid');
          decision.sourceID = match.sourceID;
          ({ ruleID, destination, reason } = match);
        }
      }
      decision.reason = reason;
      if (destination.startsWith('group:')) group = destination;
      if (ruleID) decision.ruleID = ruleID;
      if (destination === 'reject') return finish('reject');
      let details;
      let ports;
      if (destination === 'direct') {
        decision.entryID = 'direct';
        if (preview) return finish('direct');
        const index = target.family === 4 ? config.physical4 : config.physical6;
        if (!Number.isInteger(index) || index <= 0) fail('loop');
        details = { target: isIP(target.host) ? target.host : await resolve(target.host, target.family) };
        ports = [0];
      } else {
        const active = activeEntries(config.activePath, entries);
        const choices = groups.candidates(destination, { id, preview, active });
        if (!choices.length || choices.some((entry) => !active.has(entry))) fail('no_entry');
        decision.entryID = choices[0];
        if (preview) return finish('proxy');
        ports = choices.map((entry) => entries.get(entry));
        details = { port: ports[0], alternatives: ports.slice(1), target: target.host };
      }
      const timer = setTimeout(() => inflight.delete(id), 120000).unref();
      inflight.set(id, { ports, timer, destination });
      return finish(destination === 'direct' ? 'direct' : 'proxy', details);
    } catch (error) {
      decision.reason = error.reason ?? 'invalid';
      return finish('reject');
    }
  }

  async function dispatch(request) {
    if (preview) return tcp(request);
    const { id, type, packet } = request;
    if (!Number.isSafeInteger(id) || id < 0) fail('invalid');
    if (type === 'result') {
      report(request);
      return;
    }
    if (type === 'verify') return verify(request);
    if (type === 'tcp') return tcp(request);
    if (type === 'dns' && typeof packet === 'string' && packet.length <= 131070 && /^(?:[a-f0-9]{2})+$/i.test(packet)) {
      try {
        const reply = await names.query(Buffer.from(packet, 'hex'), () => rulesFor(id));
        return { id, action: 'dns', packet: reply.toString('hex') };
      } catch { /* malformed or not a split-DNS name */ }
    }
    return { id, action: 'reject' };
  }

  function close() {
    stopDNS?.();
    names.clear();
    if (helper) helper.close();
    for (const { timer } of inflight.values()) clearTimeout(timer);
    inflight.clear();
  }
  return { dispatch, close, drain: () => Promise.all(origins) };
}

function send(message) {
  if (message) process.stdout.write(JSON.stringify(message) + '\n');
}

async function main() {
  const lines = createInterface({ input: process.stdin });
  if (process.argv[2] === '--preview' || process.argv[2] === '--validate') {
    for await (const line of lines) {
      const { config, ...request } = JSON.parse(line);
      const decider = createDecider(config, { preview: true });
      send(process.argv[2] === '--validate' ? { action: 'valid' } : await decider.dispatch(request));
      decider.close();
      return;
    }
    return;
  }
  const config = JSON.parse(readFileSync(process.env.WATARU_LOCAL_TUN_CONFIG_PATH, 'utf8'));
  const engine = createDecider(config, { event: send });
  send({ ready: true });
  const running = new Set();
  try {
    for await (const line of lines) {
      const job = engine.dispatch(JSON.parse(line)).then(send);
      running.add(job);
      job.then(() => running.delete(job), () => process.exit(1));
      if (running.size >= 256) await Promise.race(running);
      if (process.stdout.writableNeedDrain) await new Promise((resolve) => process.stdout.once('drain', resolve));
    }
    await Promise.all(running);
    await engine.drain();
  } finally { engine.close(); }
}

if (require.main === module) main().catch(() => {
  if (process.argv[2] === '--preview') send({ action: 'reject', reason: 'invalid' });
  else send({ ready: false });
  process.exitCode = 1;
});

module.exports = { createDecider };
