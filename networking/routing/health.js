'use strict';

const { openPacket } = require('../../core/src/packet/client.js');

async function check(selection, entry, timeoutMs) {
  const started = performance.now();
  const controller = new AbortController();
  const { signal } = controller;
  const { generation } = entry;
  entry.pending = controller;
  const timer = setTimeout(() => controller.abort(Object.assign(new Error('出口检测超时'), { code: 'ETIMEDOUT' })), timeoutMs);
  try {
    const { capabilities } = await openPacket(selection.connection(entry), { kind: 'probe', signal });
    selection.record(entry, generation, started, { stage: 'AUTH', capabilities });
  } catch (error) {
    const failure = signal.aborted ? signal.reason : error;
    if (failure.code === 'ERR_TUNNEL_CAPABILITY' && generation === entry.generation) {
      // v6 没有健康操作。协商确认版本后不再周期性向旧端提交残缺的 AUTH/OPEN，
      // 也不把仅成功的 TLS 当作已通过认证。根据显式目标检查和真实业务更新结果。
      entry.legacy = true;
      entry.health = { udp: false, ip: false, checkedAt: new Date().toISOString(), stage: 'TCP/TLS' };
    } else if (failure.name !== 'AbortError') {
      selection.record(entry, generation, started, {
        stage: failure.code === 'ERR_TUNNEL_AUTH' ? 'AUTH' : 'TCP/TLS', error: failure,
      });
    }
  } finally {
    clearTimeout(timer);
    if (entry.pending === controller) entry.pending = undefined;
  }
}

/** 同一出口的主动检查串行，不挤占等待中的业务；不同出口独立检查。 */
function createHealth(selection, config, enabled) {
  if (!enabled) return () => {};
  const inspect = async (entry) => {
    const { slot } = entry;
    while (slot.check) await slot.check;
    if (slot.opening || entry.legacy || entry.pending || !selection.online(entry.state) ||
        !selection.allowed(entry.id)) return;
    slot.check = check(selection, entry, config.connectTimeoutMs).finally(() => { slot.check = undefined; });
    await slot.check;
  };
  const run = (entries = selection.entries.values()) => {
    for (const entry of entries) {
      if (entry.scheduled || !selection.allowed(entry.id) || !selection.online(entry.state)) continue;
      entry.scheduled = true;
      inspect(entry).finally(() => { entry.scheduled = false; });
    }
  };
  setInterval(run, Math.max(1000, Math.min(config.connectTimeoutMs, config.heartbeatTimeoutMs))).unref();
  return run;
}

module.exports = { createHealth };
