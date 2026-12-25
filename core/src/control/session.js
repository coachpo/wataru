'use strict';

const { randomUUID } = require('node:crypto');
const path = require('node:path');
const { Journal } = require('./journal.js');
const { transportEvent } = require('./uu.js');

function reply(socket, data) {
  socket.end(JSON.stringify(data) + '\n');
}

function absent(journal, cursor) {
  return { state: 'absent', seq: 0, restartCount: 0, ...journal.read(cursor) };
}

// 仅随桌面监管者存在。所有进程及事件归属都由监管者填写，而非调用方猜测。
class DesktopSession {
  constructor({ pidFile, entry }, { requestID, routeID, configRevision }) {
    this.pidFile = pidFile;
    this.entry = entry;
    this.owner = { requestID, routeID, configRevision, supervisorID: randomUUID() };
    this.journal = new Journal(path.dirname(pidFile));
    this.pending = new Map();
    this.explained = new Map();
    this.eventSeq = 0;
    this.seq = 0;
    this.restartCount = 0;
  }

  record(event) {
    this.journal.append({
      at: new Date().toISOString(), level: 'INFO', source: 'daemon', ...event,
      supervisorID: this.owner.supervisorID,
      routeID: this.network && event.source === 'client' ? event.routeID : event.routeID ?? this.owner.routeID,
      runID: this.runID, seq: ++this.eventSeq,
    });
  }

  snapshot(cursor, metrics) {
    if (this.state === 'absent') return absent(this.journal, cursor);
    return {
      ...this.owner, state: this.state, runID: this.runID, seq: ++this.seq, pid: process.pid,
      childPID: this.worker?.pid, restartCount: this.restartCount, retryAt: this.retryAt,
      // 当前外层拨号和引导端点只经私有控制通道交给 GUI，用于排除本地 TUN 回环。
      // 不包含受管组件的命令行、登录文件或被控设备一侧的映射目标。
      outside: this.state === 'listening' && this.pool
        ? [...new Set(this.pool.snapshot().flatMap((route) => route.outside ?? []))] : undefined,
      lastExit: this.lastExit, ...this.bound, metrics, transport: this.transport?.snapshot() ?? this.selectedUU,
      bridge: this.state === 'listening' ? this.bridge : undefined,
      ...this.journal.read(cursor),
    };
  }

  starting() {
    this.runID = randomUUID();
    this.retryAt = undefined;
    this.state = 'starting';
    this.record({ kind: 'service.starting', message: '正在启动客户端' });
  }

  started(worker) {
    // 受管 UU 先于客户端启动，那时已经开始这一代。
    if (this.state !== 'starting' || this.worker) this.starting();
    this.worker = worker;
    let handled = Promise.resolve();
    worker.on('message', (message) => {
      if (!this.transport && !this.pool) return this.receiveWorker(worker, message);
      // 连接失败要先问过外层会话才能归因，同一客户端的消息仍按原有顺序处理。
      handled = handled.then(async () => this.receiveWorker(worker, await this.explain(message)));
    });
  }

  receiveWorker(worker, message) {
    if (worker !== this.worker) return;
    if (message.type === 'bridge') this.bridge = message.bridge;
    else if (message.type === 'refreshOutside') {
      this.pool.refreshOutside().then((states) => {
        if (worker === this.worker && worker.connected) worker.send({ type: 'outside', states }, () => {});
      }, () => {
        if (worker === this.worker && worker.connected) worker.send({ type: 'outside' }, () => {});
      });
    }
    else if (message.type === 'connected') this.pool?.connected(message.routeID, message.dialPort);
    else if (message.type === 'event') this.record(message.event);
    else if (message.type === 'startupError') {
      this.startupError = message.code;
      this.record({ kind: 'service.failed', level: 'ERROR', code: message.code, message: '本地监听启动失败' });
    } else {
      if (message.type === 'probeProgress') {
        const { stage, code } = message.data;
        this.record({ ...message.event, stage, code });
      }
      this.pending.get(message.id)?.(message);
    }
  }

  routesChanged(states) {
    const selected = states.find((s) => s.id === this.owner.routeID);
    if (selected?.kind === 'uu' && selected.session) {
      const { outside, ...status } = selected;
      this.selectedUU = status;
    } else this.selectedUU = undefined;
    if (this.worker?.connected) this.worker.send({ type: 'routes', states }, () => {});
    for (const route of states) {
      const old = this.routes?.find((s) => s.id === route.id);
      if (old?.state === route.state && old?.code === route.code && old?.session === route.session &&
          old?.path === route.path && old?.generation === route.generation) continue;
      this.record({ source: route.kind, routeID: route.id, kind: 'route.state', code: route.code,
        level: route.code ? 'WARN' : 'INFO', message: [route.kind, route.state, route.session, route.path, route.code]
          .filter(Boolean).join(' · ') });
    }
    this.routes = states;
  }

  async explain(message) {
    const { transport, pool } = this;
    if (!transport && !pool) return message;
    const { type, event, data } = message;
    if (type === 'event') {
      const report = pool ? await pool.explain(event.routeID, event) : await transport.explain(event);
      return { ...message, event: report };
    }
    if (type === 'probeResult') {
      // 分项只在结束时归因一次。会话此后的变化不能改写它的原因。
      const results = this.explained.get(message.id) ?? [];
      this.explained.delete(message.id);
      return data ? { ...message, data: { ...data, results } } : message;
    }
    if (type !== 'probeProgress') return message;
    // 会话建立之前，这一步仍在等待 UU，不能显示为正在连接出口。
    if (!data.outcome && data.stage === 'TCP/TLS' && transport?.problem()) {
      return { ...message, data: { ...data, stage: 'UU' } };
    }
    const report = pool ? await pool.explain(this.owner.routeID, data) : await transport.explain(data);
    if (report.outcome) {
      this.explained.set(message.id, [...this.explained.get(message.id) ?? [], report]);
    }
    return { ...message, data: report };
  }

  transportChanged(previous, state) {
    const event = transportEvent(previous, state);
    if (event) this.record({ source: 'uu', ...event });
  }

  transportExited(code) {
    this.transport = undefined;
    if (this.state === 'stopping') return;
    this.startupError = code;
    this.record({ source: 'uu', kind: 'uu.exited', level: 'ERROR', code, message: '内置 UU 组件意外退出' });
  }

  /** 认领前仍是 starting。收到认领后再向同代客户端取首个样本，不能把先前监听消息当作现在仍存活的证明。 */
  claim(publish) {
    const { requestID, supervisorID } = this.owner;
    const { worker, runID } = this;
    const current = () => this.state === 'starting' && this.worker === worker && this.runID === runID &&
      process.connected && worker.connected && worker.exitCode === null && worker.signalCode === null;
    if (!current()) return publish();
    process.once('message', ({ accept }) => {
      if (!current() || accept?.requestID !== requestID ||
          accept.supervisorID !== supervisorID || accept.runID !== runID) return publish();
      const id = randomUUID();
      const complete = ({ metrics }) => {
        if (this.pending.delete(id)) publish(current() ? metrics : undefined);
      };
      this.pending.set(id, complete);
      worker.send({ type: 'sample', id }, (err) => { if (err) complete({}); });
    });
    process.send({ offer: { requestID, supervisorID, runID } }, (err) => { if (err) publish(); });
  }

  listening({ boundAddress, boundFamily, port }) {
    this.state = 'listening';
    this.bound = { boundAddress, boundFamily, boundPort: port, listeningSince: new Date().toISOString() };
    this.record({ kind: 'service.listening', message: '本地监听已启动' });
  }

  stopping() {
    this.state = 'stopping';
    this.bound = undefined;
    this.retryAt = undefined;
    this.record({ kind: 'service.stopping', message: '正在停止本地监听' });
  }

  exited(code, signal) {
    this.lastExit = { code, signal, at: new Date().toISOString() };
    if (this.state !== 'stopping') {
      this.record({ kind: 'service.exited', level: 'ERROR', message: '客户端异常退出' });
    }
    this.bound = undefined;
    this.worker = undefined;
    this.explained.clear();
    // 退避时保留刚退出的一代。两次退避的状态相同，但不能接受上一代的停止请求。
  }

  finishRequests() {
    for (const complete of this.pending.values()) {
      complete({ error: { code: 'ERR_WORKER_EXIT', message: '客户端已退出' } });
    }
  }

  retry(delay, restartCount) {
    this.state = 'backoff';
    this.retryAt = new Date(Date.now() + delay).toISOString();
    this.restartCount = restartCount;
    this.record({ kind: 'service.restarting', count: restartCount, message: '已安排自动重启' });
    this.finishRequests();
  }

  stopped() {
    this.state = 'absent';
    this.record({ kind: 'service.stopped', message: '本地监听已停止' });
    this.journal.flush();
    this.finishRequests();
  }

  receive(socket, text, stop) {
    let request;
    try {
      request = JSON.parse(text);
    } catch {
      return reply(socket, { error: { code: 'ERR_CONTROL', message: '监管请求无法识别', unknown: true } });
    }
    if (request?.entry !== this.entry || request.pidFile !== this.pidFile) {
      return reply(socket, { error: { code: 'ERR_OWNER', message: '监管入口不匹配', unknown: true } });
    }
    const { action, expected, probe, cursor } = request;
    if (action === 'snapshot') {
      if (this.state !== 'listening') return reply(socket, { data: this.snapshot(cursor) });
      return this.forward(socket, { type: 'sample' }, cursor);
    }

    // 比较状态和执行动作之间不能让出事件循环。例如旧的「停止重试」不能停掉已恢复的实例。
    const retrying = this.state === 'backoff' || (this.state === 'starting' && this.restartCount > 0);
    if (!expected || expected.supervisorID !== this.owner.supervisorID ||
        expected.routeID !== this.owner.routeID || expected.configRevision !== this.owner.configRevision ||
        (expected.runID ?? undefined) !== this.runID || expected.state !== this.state ||
        (this.state !== 'listening' && !(action === 'stop' && retrying))) {
      return reply(socket, { error: { code: 'ERR_CONFLICT', message: '监听状态已变化，请刷新后再试' } });
    }
    if (action === 'stop') return stop(() => reply(socket, { data: absent(this.journal, cursor) }));
    if (action === 'probe') {
      this.pool?.start();
      return this.forward(socket, { type: 'probe', probe });
    }
    if (this.network && ['networkChanged', 'clearLearning', 'reloadRules'].includes(action)) {
      if (action === 'networkChanged') {
        this.network.networkID = request.networkID;
        this.pool.networkChanged();
      }
      return this.forward(socket, { type: action, networkID: request.networkID });
    }
    reply(socket, { error: { code: 'ERR_ACTION', message: '未知监管操作' } });
  }

  // 一次调用独占一条控制连接。对端断开时只撤销对应诊断，不能停止代理或取消别的调用。
  forward(socket, request, cursor) {
    const id = randomUUID();
    const worker = this.worker;
    const sample = request.type === 'sample';
    const complete = ({ type, metrics, data, error }) => {
      if (type === 'probeProgress') {
        socket.write(JSON.stringify({ progress: data }) + '\n');
        return;
      }
      if (!this.pending.delete(id)) return;
      clearTimeout(timer);
      socket.off('end', cancel);
      socket.off('close', cancel);
      // 采样与退出并发时，监管快照仍然有效，不回传旧进程的计数。
      if (sample) reply(socket, { data: this.snapshot(cursor, this.state === 'listening' ? metrics : undefined) });
      else if (error) reply(socket, { error });
      else reply(socket, { data });
    };
    const cancel = () => {
      if (!this.pending.delete(id)) return;
      clearTimeout(timer);
      if (!sample && worker.connected) worker.send({ type: 'cancelProbe', id }, () => {});
      socket.destroy();
    };
    const timer = setTimeout(() => {
      if (sample) complete({}); // 无采样不等于计数为零，也不改变已核实的监听状态。
      else cancel();
    }, sample ? 3000 : 240_000);
    this.pending.set(id, complete);
    socket.once('end', cancel);
    socket.once('close', cancel);
    worker.send({ ...request, id }, (err) => {
      if (err && !sample) complete({ error: { code: 'ERR_WORKER_IPC', message: '无法联系客户端', unknown: true } });
    });
  }
}

module.exports = { DesktopSession, absent };
