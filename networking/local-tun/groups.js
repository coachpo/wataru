'use strict';

const { readFileSync } = require('node:fs');

const REFRESH_MS = 30_000;
const TRIAL_MS = 5_000;

function memberID(id) {
  return typeof id === 'string' && id.trim() && id !== 'direct' && id !== 'reject' && !id.startsWith('group:');
}

// 连续失败与恢复由真正发起 URL 测试的一侧按轮次判定。业务可能长时间静默，
// 不能按读取次数累加，也不能在探测结果缺失时退回到仅凭端口推断可用性。
function probedEntries(path, health, wallClock, maxAge) {
  const ready = new Set();
  let samples;
  try { samples = JSON.parse(readFileSync(path, 'utf8')); }
  catch { return ready; }
  if (!Array.isArray(samples)) return ready;
  const time = wallClock();
  for (const sample of samples) {
    const state = health.get(sample?.id);
    if (!state) continue;
    const { seq, checkedAtMs, available, ok, latencyMs } = sample;
    if (!Number.isSafeInteger(seq) || seq < 1 || !Number.isSafeInteger(checkedAtMs) ||
        checkedAtMs > time || time - checkedAtMs > maxAge ||
        typeof available !== 'boolean' || typeof ok !== 'boolean' ||
        (ok && !(Number.isFinite(latencyMs) && latencyMs >= 0))) continue;
    if (state.probe && (seq < state.probe.seq || checkedAtMs < state.probe.checkedAtMs)) continue;
    if (!state.probe || seq > state.probe.seq) {
      state.probe = { seq, checkedAtMs, available };
      if (ok) {
        state.delay = latencyMs;
        if (state.refusedAt !== undefined && checkedAtMs > state.refusedAt) {
          state.retryAt = state.failures = 0;
          state.refusedAt = undefined;
        }
      } else if (!available) state.delay = Infinity;
    }
    if (state.probe.available && time - state.probe.checkedAtMs <= maxAge) ready.add(state.id);
  }
  return ready;
}

function prefer(group, member, time) {
  if (group.preferred !== member.id) {
    group.preferred = member.id;
    group.since = time;
  }
}

function automatic(group, available, time, preview, probes) {
  const ranked = available.toSorted((a, b) => a.delay - b.delay);
  const fastest = ranked[0];
  const incumbent = ranked.find((member) => member.id === group.preferred);
  const tolerance = probes ? probes.toleranceMs : Math.max(5, fastest.delay * 0.1);
  const holding = probes && incumbent && time - group.since < probes.holdSeconds * 1000;
  const best = incumbent && (holding || incumbent.delay <= fastest.delay + tolerance) ? incumbent : fastest;
  if (!preview) prefer(group, best, time);
  if (probes) return [best, ...ranked.filter((entry) => entry !== best)];
  // 未启用主动探测时仅借新连接补采样，不额外拨号；慢目标的离群值由近期中位数过滤。
  const trial = available.reduce((oldest, member) => member.probeAt < oldest.probeAt ? member : oldest);
  const first = trial.probeAt <= time ? trial : best;
  if (!preview && first.probeAt <= time) first.probeAt = time + TRIAL_MS;
  return [...new Set([first, best, ...ranked])];
}

/** 单次本地接管内共用入口健康；组的偏好和轮转位置彼此独立。 */
function createGroups({ entries, groups = [], healthPath, health: settings = {} },
  { now = () => performance.now(), wallClock = Date.now } = {}) {
  const probes = healthPath && {
    toleranceMs: settings.toleranceMs ?? 100, holdSeconds: settings.holdSeconds ?? 60,
    // 快成员的完成时间可能比整轮发布早一个超时；下一轮也需等待最慢成员。
    maxAge: 1000 * ((settings.intervalSeconds ?? 60) + 2 * (settings.timeoutSeconds ?? 10) + 3),
  };
  const health = new Map();
  for (const { id } of entries) {
    if (!memberID(id) || health.has(id)) throw new Error('本地入口标识无效或重复');
    health.set(id, { id, samples: [], delay: Infinity, probeAt: 0, retryAt: 0, failures: 0, lastReport: -1 });
  }

  const policies = new Map();
  for (const { id, mode, enabled = true, members } of groups) {
    const key = 'group:' + id;
    if (!memberID(id) || policies.has(key) || !['auto', 'fallback', 'balance', 'stable'].includes(mode) ||
        typeof enabled !== 'boolean') throw new Error('策略组标识、模式或启用状态无效');
    if (!Array.isArray(members) || !members.length || !members.every(memberID) ||
        new Set(members).size !== members.length) {
      throw new Error('策略组只能包含不重复的代理入口');
    }
    // GUI 只发布本次实际引用的入口。未使用组没有运行成员不能阻止其他规则生效。
    const available = members.map((member) => health.get(member)).filter(Boolean);
    const sticky = mode === 'stable' || (mode === 'fallback' && settings.preferPrimary === false);
    policies.set(key, { mode, enabled, members: available, cursor: 0, sticky });
  }

  function validate(target) {
    const group = policies.get(target);
    if (target === 'direct' || target === 'reject' || health.has(target) || (group?.enabled && group.members.length)) return true;
    throw new Error('规则指定的入口或策略组不可用');
  }

  // 返回有序候选，不替调用方提交请求。只有连接本地入口本身失败才可尝试下一项。
  function candidates(target, { id, preview = false, active } = {}) {
    if (target === 'direct') return [target];
    const online = (id) => !active || active.has(id);
    if (health.has(target)) return online(target) ? [target] : [];
    const group = policies.get(target);
    if (!group?.enabled) return [];
    const time = now();
    const ready = probes && probedEntries(healthPath, health, wallClock, probes.maxAge);
    const { members, mode, cursor } = group;
    const order = mode === 'balance' ? members.slice(cursor).concat(members.slice(0, cursor)) : members;
    let available = order.filter((member) => online(member.id) && member.retryAt <= time && (!ready || ready.has(member.id)));
    if (!available.length) return [];
    if (mode === 'auto') available = automatic(group, available, time, preview, probes);
    if (group.sticky) {
      const current = available.findIndex((entry) => entry.id === group.preferred);
      if (current > 0) available.unshift(...available.splice(current, 1));
      if (!preview) prefer(group, available[0], time);
    }
    if (!preview) {
      group.request = id;
      if (mode === 'balance') group.cursor = (members.indexOf(available[0]) + 1) % members.length;
    }
    return available.map(({ id }) => id);
  }

  function report(entryID, { id, ok, latencyMs, target }) {
    const state = health.get(entryID);
    if (!state) return;
    // 请求号在一次接管内递增；慢连接的迟到结果不能推翻更新的可用性证据。
    if (id !== undefined) {
      if (id <= state.lastReport) return;
      state.lastReport = id;
    }
    const time = now();
    // 首选入口监听失效后，实际交接的可能是同组备用入口。避免下一次业务到来时
    // 冷却已经结束而稳定组没有记住这次成功的落点。
    const group = policies.get(target);
    if (ok && group && id === group.request && (group.sticky || (probes && group.mode === 'auto'))) {
      prefer(group, state, time);
    }
    if (ok === false) {
      // 同一轮并发失败只占一个退避窗口。
      if (state.retryAt > time) return;
      state.samples.length = 0;
      if (probes) state.refusedAt = wallClock();
      else state.delay = Infinity;
      state.retryAt = time + Math.min(30_000, 1_000 * 2 ** state.failures);
      state.failures++;
      state.probeAt = state.retryAt;
    } else if (ok === true && Number.isFinite(latencyMs) && latencyMs >= 0) {
      state.retryAt = state.failures = 0;
      if (probes) return;
      state.probeAt = time + REFRESH_MS;
      state.samples.push(latencyMs);
      if (state.samples.length > 5) state.samples.shift();
      const sorted = state.samples.toSorted((a, b) => a - b);
      state.delay = (sorted[(sorted.length - 1) >> 1] + sorted[sorted.length >> 1]) / 2;
    }
  }

  return { candidates, report, validate };
}

module.exports = { createGroups };
