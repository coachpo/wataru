'use strict';

const { localHost } = require('../shared/listener.js');
const { fail } = require('../shared/log.js');
const { runProbe } = require('./probe.js');
const { createProbeRegistry } = require('./client-probes.js');
const { createMetrics, targetError } = require('./metrics.js');

function probeEvent(data) {
  const { outcome, probeID, caseID, protocol, stage, code, resultByte, elapsedMs, httpStatus } = data;
  const event = { source: 'probe', probeID, caseID, protocol, stage, code, resultByte, elapsedMs, httpStatus };
  if (!outcome) return { ...event, level: 'INFO', kind: 'probe.stage', message: '正在检查链路' };
  if (outcome === 'failed') {
    return { ...event, level: 'ERROR', kind: 'probe.failed', message: resultByte ? targetError(resultByte) : '检查失败' };
  }
  return {
    ...event, level: 'INFO', kind: `probe.${outcome}`,
    message: outcome === 'succeeded' ? '检查通过' : '检查已取消',
  };
}

// 汇总不属于任何分项。中途取消仍以计划的分项数作分母，不能只统计已完成的项目。
function probeSummary({ probeID, mode, cases }, results, cancelled) {
  const totalCount = cases.length;
  const passedCount = results.filter((item) => item.outcome === 'succeeded').length;
  const title = mode === 'fixed' ? '固定目标建链检查' : mode === 'full' ? '完整检查' : '快速检查';
  const outcome = cancelled ? 'cancelled' : passedCount === totalCount ? 'succeeded' : 'failed';
  const { level, label } = {
    cancelled: { level: 'WARN', label: '已取消' },
    succeeded: { level: 'INFO', label: '通过' },
    failed: { level: 'ERROR', label: '未通过' },
  }[outcome];
  return {
    source: 'probe', kind: 'probe.summary', probeID, passedCount, totalCount, level, outcome,
    message: `${title}${label} · ${passedCount}/${totalCount}`,
  };
}

/** IPC 背压只影响事件可见性，不暂停代理或排队堆积日志；请求应答走独立发送路径。 */
function eventPublisher() {
  let blocked = false;
  let skipped = 0;
  function publish(event) {
    if (!process.connected) return;
    if (blocked) {
      skipped++;
      return;
    }
    const ready = process.send({ type: 'event', event }, (error) => {
      if (ready || error) return;
      blocked = false;
      if (!skipped) return;
      const count = skipped;
      skipped = 0;
      publish({ source: 'client', level: 'WARN', kind: 'event.gap', message: '部分事件记录缺失', count });
    });
    blocked = !ready;
  }
  return publish;
}

function createDesktopClient() {
  const publish = eventPublisher();
  const probes = createProbeRegistry();
  const metrics = createMetrics(publish, probes);
  const active = new Map();
  const send = (packet) => {
    if (process.connected) process.send(packet, () => {});
  };

  function listening({ address, port }, target, network) {
    const host = localHost(address);
    process.on('message', async ({ type, id, probe, networkID }) => {
      if (type === 'sample') return send({ type: 'metrics', id, metrics: { ...metrics.sample(), ...network?.sample() } });
      if (network && ['networkChanged', 'clearLearning', 'reloadRules'].includes(type)) {
        try {
          network[type](networkID);
          return send({ type: 'updated', id, data: {} });
        } catch (error) {
          return send({ type: 'updated', id, error: { code: error.code ?? 'ERR_POLICY', message: error.message } });
        }
      }
      if (type === 'cancelProbe') return active.get(id)?.abort();
      if (type !== 'probe') return;
      const controller = new AbortController();
      active.set(id, controller);
      const onProgress = (data) => {
        // 确定性分项进度随应答通道交付，监管者按同一份外层状态归因进度与日志。
        send({ type: 'probeProgress', id, data, event: probeEvent(data) });
      };
      try {
        const data = await runProbe({
          probe, host, port, fixed: !!target, signal: controller.signal, onProgress, register: probes.register,
        });
        // 终态与检查应答一起交付，不因普通事件背压而丢掉整次检查的结论。
        send({ type: 'event', event: probeSummary(probe, data.results, controller.signal.aborted) });
        send({ type: 'probeResult', id, data });
      } catch (err) {
        const error = { code: err.code ?? 'ERR_PROBE', message: '无法执行链路检查' };
        send({ type: 'probeResult', id, error });
      } finally {
        active.delete(id);
      }
    });
  }

  return {
    metrics,
    listening,
    accept: probes.accept,
    dropped(count) {
      publish({ source: 'client', level: 'WARN', kind: 'client.dropped', stage: 'LOCAL', message: '连接数已达上限', count });
    },
    logsSkipped(count) {
      publish({ source: 'client', level: 'WARN', kind: 'log.gap', message: '日志背压期间部分输出被跳过', count });
    },
    startupError(message, code = 'ERR_CONFIG') {
      if (!process.connected) return fail(message);
      process.send({ type: 'startupError', code }, () => fail(message));
    },
  };
}

module.exports = { createDesktopClient };
